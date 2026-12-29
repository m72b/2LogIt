//! A small, read-only ZIP reader for the import files (ADR 0007).
//!
//! Why not the `zip` crate: it is a full read/write/extract library (9.x:
//! encryption, symlinks, parallel writing, ...) and reads the whole central
//! directory into memory before a caller can apply any limit (an archive
//! claiming millions of entries allocates them all). We need far less:
//!
//! * the end-of-central-directory record (also ZIP64) is located strictly
//!   (its comment must end exactly at the end of the file);
//! * the central directory is **streamed**: entries are read one by one,
//!   only names matching the caller's selector are kept (at most
//!   [`Limits::max_selected`]); at most [`Limits::max_entries`] are scanned;
//! * nothing is ever extracted to disk; names are only compared, never used
//!   as paths, so `../` or absolute names are harmless;
//! * only "stored" and "deflate" entries, never encrypted ones; each
//!   selected entry is inflated through a reader that stops with an error
//!   beyond the size the directory declares (and beyond
//!   [`Limits::max_entry`]), checks the CRC-32 at the end, and the sum of the
//!   selected entries is capped ([`Limits::max_total`]): a zip bomb fails
//!   after at most that much work, without using memory.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

/// Caps for one archive.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Central-directory entries scanned at most.
    pub max_entries: u64,
    /// Selected entries at most.
    pub max_selected: usize,
    /// Decompressed size of one selected entry.
    pub max_entry: u64,
    /// Decompressed size of all selected entries together.
    pub max_total: u64,
    /// Leave out entries beyond the limits instead of refusing the archive
    /// (for names that only may be a history).
    pub skip_excess: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 1_000_000,
            max_selected: 64,
            max_entry: 1 << 30,
            max_total: 2 << 30,
            skip_excess: false,
        }
    }
}

/// Why an archive was refused (messages never contain names or paths).
#[derive(Debug, thiserror::Error)]
pub enum ZipError {
    #[error("not a ZIP file (or a damaged one)")]
    NotZip,
    #[error("ZIP files split over several parts are not supported")]
    MultiDisk,
    #[error("the ZIP file has too many entries")]
    TooManyEntries,
    #[error("the ZIP file contains too many matching history files")]
    TooManySelected,
    #[error("a history file in the ZIP is larger than allowed when unpacked")]
    EntryTooLarge,
    #[error("the history files in the ZIP are larger than allowed when unpacked")]
    TotalTooLarge,
    #[error("a history file in the ZIP is encrypted")]
    Encrypted,
    #[error("a history file in the ZIP uses an unsupported compression method")]
    Unsupported,
    #[error("a history file in the ZIP is damaged")]
    Corrupt,
    #[error("could not read the file: {0}")]
    Io(#[from] io::Error),
}

/// One selected entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The stored name (only compared, never used as a path).
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub size: u64,
    pub local_header_offset: u64,
}

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[i..i + 8]);
    u64::from_le_bytes(a)
}

fn read_at(file: &mut File, pos: u64, buf: &mut [u8]) -> Result<(), ZipError> {
    file.seek(SeekFrom::Start(pos))?;
    file.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ZipError::NotZip
        } else {
            ZipError::Io(e)
        }
    })
}

/// (central directory offset, size, entry count).
fn locate_directory(file: &mut File, len: u64) -> Result<(u64, u64, u64), ZipError> {
    if len < 22 {
        return Err(ZipError::NotZip);
    }
    let tail_len = len.min(22 + 65_535);
    let mut tail = vec![0u8; tail_len as usize];
    read_at(file, len - tail_len, &mut tail)?;
    // The last record whose comment ends exactly at the end of the file.
    let mut found = None;
    for i in (0..=tail.len() - 22).rev() {
        if u32_at(&tail, i) == EOCD_SIG {
            let comment = u16_at(&tail, i + 20) as usize;
            if i + 22 + comment == tail.len() {
                found = Some(i);
                break;
            }
        }
    }
    let i = found.ok_or(ZipError::NotZip)?;
    let eocd_pos = len - tail_len + i as u64;
    let r = &tail[i..i + 22];
    let (disk, cd_disk) = (u16_at(r, 4), u16_at(r, 6));
    let (on_disk, total) = (u16_at(r, 8), u16_at(r, 10));
    let (mut cd_size, mut cd_offset) = (u64::from(u32_at(r, 12)), u64::from(u32_at(r, 16)));
    let mut entries = u64::from(total);
    let zip64 =
        on_disk == 0xFFFF || total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF;
    let mut end_of_cd = eocd_pos;
    if zip64 {
        if eocd_pos < 20 {
            return Err(ZipError::NotZip);
        }
        let mut loc = [0u8; 20];
        read_at(file, eocd_pos - 20, &mut loc)?;
        if u32_at(&loc, 0) != ZIP64_LOCATOR_SIG {
            return Err(ZipError::NotZip);
        }
        if u32_at(&loc, 16) > 1 {
            return Err(ZipError::MultiDisk);
        }
        let rec_pos = u64_at(&loc, 8);
        if rec_pos.checked_add(56).is_none_or(|e| e > eocd_pos - 20) {
            return Err(ZipError::NotZip);
        }
        let mut rec = [0u8; 56];
        read_at(file, rec_pos, &mut rec)?;
        if u32_at(&rec, 0) != ZIP64_EOCD_SIG {
            return Err(ZipError::NotZip);
        }
        if u32_at(&rec, 16) != 0 || u32_at(&rec, 20) != 0 {
            return Err(ZipError::MultiDisk);
        }
        entries = u64_at(&rec, 32);
        cd_size = u64_at(&rec, 40);
        cd_offset = u64_at(&rec, 48);
        end_of_cd = rec_pos;
    } else if disk != 0 || cd_disk != 0 || on_disk != total {
        return Err(ZipError::MultiDisk);
    }
    if cd_offset.checked_add(cd_size).is_none_or(|e| e > end_of_cd) {
        return Err(ZipError::NotZip);
    }
    Ok((cd_offset, cd_size, entries))
}

/// Read the central directory and return the entries whose name `select`
/// accepts (in directory order).
pub fn list_entries(
    file: &mut File,
    limits: &Limits,
    mut select: impl FnMut(&str) -> bool,
) -> Result<Vec<Entry>, ZipError> {
    let len = file.metadata()?.len();
    let (cd_offset, cd_size, count) = locate_directory(file, len)?;
    if count > limits.max_entries {
        return Err(ZipError::TooManyEntries);
    }
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = BufReader::with_capacity(64 * 1024, (&*file).take(cd_size));
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut fixed = [0u8; 46];
    let mut name = Vec::new();
    let mut extra = Vec::new();
    for _ in 0..count {
        cd.read_exact(&mut fixed).map_err(|_| ZipError::NotZip)?;
        if u32_at(&fixed, 0) != CENTRAL_SIG {
            return Err(ZipError::NotZip);
        }
        let flags = u16_at(&fixed, 8);
        let method = u16_at(&fixed, 10);
        let crc32 = u32_at(&fixed, 16);
        let mut compressed_size = u64::from(u32_at(&fixed, 20));
        let mut size = u64::from(u32_at(&fixed, 24));
        let name_len = usize::from(u16_at(&fixed, 28));
        let extra_len = usize::from(u16_at(&fixed, 30));
        let comment_len = u64::from(u16_at(&fixed, 32));
        let mut local_header_offset = u64::from(u32_at(&fixed, 42));
        name.resize(name_len, 0);
        cd.read_exact(&mut name).map_err(|_| ZipError::NotZip)?;
        extra.resize(extra_len, 0);
        cd.read_exact(&mut extra).map_err(|_| ZipError::NotZip)?;
        io::copy(&mut (&mut cd).take(comment_len), &mut io::sink())?;
        // Names are compared only; invalid UTF-8 (old code pages) never
        // matches the ASCII patterns anyway.
        let name = String::from_utf8_lossy(&name);
        if !select(&name) {
            continue;
        }
        // ZIP64 extra field: the 0xFFFFFFFF fields, in this order.
        let mut i = 0;
        while i + 4 <= extra.len() {
            let id = u16_at(&extra, i);
            let n = usize::from(u16_at(&extra, i + 2));
            let body = extra.get(i + 4..i + 4 + n).ok_or(ZipError::NotZip)?;
            if id == 0x0001 {
                let mut j = 0;
                let mut next = |field: &mut u64| -> Result<(), ZipError> {
                    if *field == 0xFFFF_FFFF {
                        *field = body
                            .get(j..j + 8)
                            .map(|b| u64_at(b, 0))
                            .ok_or(ZipError::NotZip)?;
                        j += 8;
                    }
                    Ok(())
                };
                next(&mut size)?;
                next(&mut compressed_size)?;
                next(&mut local_header_offset)?;
            }
            i += 4 + n;
        }
        if limits.skip_excess
            && (out.len() >= limits.max_selected
                || size > limits.max_entry
                || total.saturating_add(size) > limits.max_total)
        {
            continue;
        }
        if out.len() >= limits.max_selected {
            return Err(ZipError::TooManySelected);
        }
        if size > limits.max_entry {
            return Err(ZipError::EntryTooLarge);
        }
        total = total.saturating_add(size);
        if total > limits.max_total {
            return Err(ZipError::TotalTooLarge);
        }
        if local_header_offset >= cd_offset
            || local_header_offset
                .checked_add(30)
                .and_then(|e| e.checked_add(compressed_size))
                .is_none_or(|e| e > cd_offset)
        {
            return Err(ZipError::Corrupt);
        }
        out.push(Entry {
            name: name.into_owned(),
            method,
            flags,
            crc32,
            compressed_size,
            size,
            local_header_offset,
        });
    }
    Ok(out)
}

/// A reader over one entry's data: inflated, capped at the declared size,
/// CRC-checked at the end.
pub struct EntryReader<'a> {
    inner: Box<dyn Read + 'a>,
    remaining: u64,
    crc: crc32fast::Hasher,
    expected_crc: u32,
    done: bool,
}

impl Read for EntryReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        // Ask for one byte more than may come, so overlong data is noticed.
        let want = buf
            .len()
            .min(usize::try_from(self.remaining + 1).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n as u64 > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "an entry is larger than its declared size",
            ));
        }
        self.remaining -= n as u64;
        self.crc.update(&buf[..n]);
        if n == 0 {
            self.done = true;
            if self.remaining != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "an entry is shorter than its declared size",
                ));
            }
            if self.crc.clone().finalize() != self.expected_crc {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "an entry failed its checksum",
                ));
            }
        }
        Ok(n)
    }
}

/// Open `entry` for reading (never written anywhere).
pub fn open_entry<'a>(file: &'a mut File, entry: &Entry) -> Result<EntryReader<'a>, ZipError> {
    if entry.flags & 0x0001 != 0 {
        return Err(ZipError::Encrypted);
    }
    if !matches!(entry.method, 0 | 8) {
        return Err(ZipError::Unsupported);
    }
    let mut local = [0u8; 30];
    read_at(file, entry.local_header_offset, &mut local)?;
    if u32_at(&local, 0) != LOCAL_SIG {
        return Err(ZipError::Corrupt);
    }
    let skip = u64::from(u16_at(&local, 26)) + u64::from(u16_at(&local, 28));
    let data = entry.local_header_offset + 30 + skip;
    file.seek(SeekFrom::Start(data))?;
    let raw = BufReader::with_capacity(64 * 1024, (&*file).take(entry.compressed_size));
    let inner: Box<dyn Read + 'a> = match entry.method {
        0 => {
            if entry.compressed_size != entry.size {
                return Err(ZipError::Corrupt);
            }
            Box::new(raw)
        }
        _ => Box::new(flate2::bufread::DeflateDecoder::new(raw)),
    };
    Ok(EntryReader {
        inner,
        remaining: entry.size,
        crc: crc32fast::Hasher::new(),
        expected_crc: entry.crc32,
        done: false,
    })
}

#[cfg(test)]
pub(crate) mod testzip {
    //! Builds small ZIP files for tests (stored or deflated entries,
    //! optional lies in the directory).

    use std::io::Write;

    pub struct TestEntry<'a> {
        pub name: &'a str,
        pub data: &'a [u8],
        pub deflate: bool,
        /// Override the declared uncompressed size (bomb / lie tests).
        pub declared_size: Option<u32>,
        pub encrypted: bool,
    }

    impl<'a> TestEntry<'a> {
        pub fn new(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                data,
                deflate: true,
                declared_size: None,
                encrypted: false,
            }
        }
    }

    pub fn build(entries: &[TestEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for e in entries {
            let offset = out.len() as u32;
            let body = if e.deflate {
                let mut enc =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(e.data).unwrap();
                enc.finish().unwrap()
            } else {
                e.data.to_vec()
            };
            let crc = crc32fast::hash(e.data);
            let size = e.declared_size.unwrap_or(e.data.len() as u32);
            let method: u16 = if e.deflate { 8 } else { 0 };
            let flags: u16 = if e.encrypted { 1 } else { 0 } | 0x0800;
            let mut local = Vec::new();
            local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            local.extend_from_slice(&20u16.to_le_bytes());
            local.extend_from_slice(&flags.to_le_bytes());
            local.extend_from_slice(&method.to_le_bytes());
            local.extend_from_slice(&[0; 4]);
            local.extend_from_slice(&crc.to_le_bytes());
            local.extend_from_slice(&(body.len() as u32).to_le_bytes());
            local.extend_from_slice(&size.to_le_bytes());
            local.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&local);
            out.extend_from_slice(&body);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&flags.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(body.len() as u32).to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(e.name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        let n = entries.len() as u16;
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testzip::{TestEntry, build};
    use super::*;

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, File) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.zip");
        std::fs::write(&path, bytes).unwrap();
        let f = File::open(&path).unwrap();
        (dir, f)
    }

    fn read_all(file: &mut File, e: &Entry) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        open_entry(file, e)
            .map_err(|e| io::Error::other(e.to_string()))?
            .read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn selected_entries_are_read_and_others_ignored() {
        let zip = build(&[
            TestEntry::new("Spotify/Streaming_History_Audio_2020.json", b"[1,2,3]"),
            TestEntry {
                deflate: false,
                ..TestEntry::new("other/photo.jpg", b"xx")
            },
            TestEntry {
                deflate: false,
                ..TestEntry::new("../../evil/StreamingHistory_music_0.json", b"[]")
            },
        ]);
        let (_d, mut f) = file_with(&zip);
        let mut seen = Vec::new();
        let entries = list_entries(&mut f, &Limits::default(), |n| {
            seen.push(n.to_owned());
            n.ends_with(".json")
        })
        .unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(entries.len(), 2);
        assert_eq!(read_all(&mut f, &entries[0]).unwrap(), b"[1,2,3]");
        // A traversal name is just a name: read in memory, nothing written.
        assert_eq!(read_all(&mut f, &entries[1]).unwrap(), b"[]");
    }

    #[test]
    fn bombs_and_lies_are_refused() {
        // Declared small, inflates larger: stops at the declared size.
        let big = vec![b'a'; 1 << 20];
        let zip = build(&[TestEntry {
            declared_size: Some(1000),
            ..TestEntry::new("a.json", &big)
        }]);
        let (_d, mut f) = file_with(&zip);
        let entries = list_entries(&mut f, &Limits::default(), |_| true).unwrap();
        assert!(read_all(&mut f, &entries[0]).is_err());
        // Declared larger than the per-entry cap: refused before reading.
        let limits = Limits {
            max_entry: 1000,
            ..Limits::default()
        };
        let zip = build(&[TestEntry::new("a.json", &big)]);
        let (_d, mut f) = file_with(&zip);
        assert!(matches!(
            list_entries(&mut f, &limits, |_| true),
            Err(ZipError::EntryTooLarge)
        ));
        // Total cap over several entries.
        let limits = Limits {
            max_total: (1 << 20) + 10,
            ..Limits::default()
        };
        let zip = build(&[
            TestEntry::new("a.json", &big),
            TestEntry::new("b.json", &big),
        ]);
        let (_d, mut f) = file_with(&zip);
        assert!(matches!(
            list_entries(&mut f, &limits, |_| true),
            Err(ZipError::TotalTooLarge)
        ));
        // Too many matching entries.
        let many: Vec<TestEntry> = (0..5).map(|_| TestEntry::new("x.json", b"[]")).collect();
        let zip = build(&many);
        let (_d, mut f) = file_with(&zip);
        let limits = Limits {
            max_selected: 4,
            ..Limits::default()
        };
        assert!(matches!(
            list_entries(&mut f, &limits, |_| true),
            Err(ZipError::TooManySelected)
        ));
        let limits = Limits {
            max_entries: 4,
            ..Limits::default()
        };
        assert!(matches!(
            list_entries(&mut f, &limits, |_| false),
            Err(ZipError::TooManyEntries)
        ));
        // A wrong checksum.
        let mut zip = build(&[TestEntry {
            deflate: false,
            ..TestEntry::new("a.json", b"[1]")
        }]);
        let at = 30 + "a.json".len();
        zip[at] = b'X';
        let (_d, mut f) = file_with(&zip);
        let entries = list_entries(&mut f, &Limits::default(), |_| true).unwrap();
        assert!(read_all(&mut f, &entries[0]).is_err());
        // Encrypted entries.
        let zip = build(&[TestEntry {
            encrypted: true,
            ..TestEntry::new("a.json", b"[1]")
        }]);
        let (_d, mut f) = file_with(&zip);
        let entries = list_entries(&mut f, &Limits::default(), |_| true).unwrap();
        assert!(matches!(
            open_entry(&mut f, &entries[0]),
            Err(ZipError::Encrypted)
        ));
    }

    #[test]
    fn garbage_is_not_a_zip() {
        for bytes in [
            &b""[..],
            b"PK",
            b"[{\"ts\":1}]",
            &[
                0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 1, 0, 1, 0, 0xFF, 0xFF, 0xFF, 0x7F, 0, 0, 0, 0,
                0, 0,
            ],
        ] {
            let (_d, mut f) = file_with(bytes);
            assert!(list_entries(&mut f, &Limits::default(), |_| true).is_err());
        }
        // A directory claiming entries beyond its size.
        let mut zip = build(&[TestEntry::new("a.json", b"[]")]);
        let n = zip.len();
        zip[n - 12] = 0xFF; // entries on disk (low byte)
        zip[n - 14] = 0xFF;
        let (_d, mut f) = file_with(&zip);
        assert!(list_entries(&mut f, &Limits::default(), |_| true).is_err());
    }
}
