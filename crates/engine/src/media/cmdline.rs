//! The file a local player was started with, from its command line.
//!
//! * The process is opened with `PROCESS_QUERY_LIMITED_INFORMATION` only
//!   (same user, no `PROCESS_VM_READ`); its creation time must match the
//!   process the application tracker reported (pids are reused).
//! * The command line comes from `NtQueryInformationProcess(
//!   ProcessCommandLineInformation)` (Windows 8.1+), which needs no more
//!   than that access right.
//! * Only the first argument that is not an option or a URL and has a video
//!   extension is used; it is split into the file name and up to two parent
//!   folder names **in memory**. The command line and the path are dropped
//!   right here: never stored, never logged.

use std::ffi::c_void;

use twologit_core::media_name;
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::Win32::Foundation::{CloseHandle, HANDLE, UNICODE_STRING};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::classify::{OpenedFile, opened_file_from_path};
use crate::apps::ProcId;
use crate::apps::os_win::filetime_ms;

/// Longest command line read (bytes).
const MAX_COMMAND_LINE_BYTES: u32 = 64 * 1024;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own this handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The video file `proc` was started with, if any.
pub fn player_file(proc: ProcId) -> Option<OpenedFile> {
    // SAFETY: plain call; the handle is owned by the guard.
    let handle = OwnedHandle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, proc.pid) }.ok()?,
    );
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: valid handle and out pointers.
    unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    if filetime_ms(created) != proc.created_ms {
        return None; // pid reused
    }
    let line = command_line(handle.0)?;
    file_from_command_line(&line)
}

fn command_line(process: HANDLE) -> Option<String> {
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer; only `needed` is written.
    let _ = unsafe {
        NtQueryInformationProcess(
            process,
            ProcessCommandLineInformation,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if needed == 0 || needed > MAX_COMMAND_LINE_BYTES {
        return None;
    }
    // u64 words keep the UNICODE_STRING header aligned.
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    let len = (buf.len() * 8) as u32;
    // SAFETY: the buffer is `len` bytes long and suitably aligned.
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast::<c_void>(),
            len,
            &mut needed,
        )
    };
    if status.is_err() {
        return None;
    }
    // SAFETY: the call filled a UNICODE_STRING at the start of the buffer
    // whose `Buffer` points into the same allocation.
    unsafe {
        let header = &*(buf.as_ptr().cast::<UNICODE_STRING>());
        let start = buf.as_ptr() as usize;
        let end = start + buf.len() * 8;
        let text = header.Buffer.0 as usize;
        let chars = usize::from(header.Length) / 2;
        if header.Buffer.is_null() || text < start || text + chars * 2 > end {
            return None;
        }
        let wide = std::slice::from_raw_parts(header.Buffer.0, chars);
        Some(String::from_utf16_lossy(wide))
    }
}

/// Split a command line like `CommandLineToArgvW`: whitespace separates
/// arguments outside quotes; `2n` backslashes before a quote are `n`
/// backslashes and the quote toggles quoting, `2n+1` are `n` backslashes and
/// a literal quote; `""` inside quotes is a literal quote.
pub fn split_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            return args;
        }
        let mut arg = String::new();
        let mut quoted = false;
        let mut backslashes = 0usize;
        while let Some(&c) = chars.peek() {
            match c {
                '\\' => {
                    backslashes += 1;
                    chars.next();
                }
                '"' => {
                    chars.next();
                    arg.extend(std::iter::repeat_n('\\', backslashes / 2));
                    if backslashes % 2 == 1 {
                        arg.push('"');
                    } else if quoted && chars.peek() == Some(&'"') {
                        chars.next();
                        arg.push('"');
                    } else {
                        quoted = !quoted;
                    }
                    backslashes = 0;
                }
                c if c.is_whitespace() && !quoted => break,
                c => {
                    arg.extend(std::iter::repeat_n('\\', backslashes));
                    backslashes = 0;
                    arg.push(c);
                    chars.next();
                }
            }
        }
        arg.extend(std::iter::repeat_n('\\', backslashes));
        args.push(arg);
    }
}

/// The first video file argument (not the program, not an option, not a
/// URL), as file name + parent folder names.
pub fn file_from_command_line(line: &str) -> Option<OpenedFile> {
    split_args(line)
        .into_iter()
        .skip(1)
        .filter(|a| !a.starts_with('-') && !a.starts_with('/') && !a.contains("://"))
        .find(|a| media_name::is_video_file(a))
        .and_then(|path| opened_file_from_path(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_split_like_windows() {
        assert_eq!(
            split_args(r#""C:\Program Files\VLC\vlc.exe" --started-from-file "D:\TV\A b.mkv""#),
            [
                r"C:\Program Files\VLC\vlc.exe",
                "--started-from-file",
                r"D:\TV\A b.mkv"
            ]
        );
        assert_eq!(split_args(r#"a\\"b c" d"#), [r"a\b c", "d"]);
        assert_eq!(split_args(r#"a\"b"#), [r#"a"b"#]);
        assert_eq!(split_args(r#""a""b""#), [r#"a"b"#]);
        assert_eq!(split_args("  x   y  "), ["x", "y"]);
        assert!(split_args("").is_empty());
    }

    #[test]
    fn the_video_argument_is_found() {
        let f = file_from_command_line(
            r#""C:\Program Files\MPC-HC\mpc-hc64.exe" /play "D:\TV\Show\Season 2\Show.S02E03.mkv""#,
        )
        .unwrap();
        assert_eq!(f.file_name, "Show.S02E03.mkv");
        assert_eq!(f.parents, ["Season 2", "Show"]);
        // Options, URLs, subtitles and the program itself are skipped.
        assert!(
            file_from_command_line(r#"mpv.exe --sub-file=C:\x.srt https://x.y/v.mp4"#).is_none()
        );
        assert!(
            file_from_command_line(r"C:\Videos\player.mp4").is_none(),
            "argv[0]"
        );
        assert!(file_from_command_line(r"vlc.exe C:\Music\song.mp3").is_none());
        let f = file_from_command_line(r"mpv.exe --fs Movie.2010.mkv").unwrap();
        assert_eq!(
            (f.file_name.as_str(), f.parents.len()),
            ("Movie.2010.mkv", 0)
        );
    }

    #[test]
    fn own_process_command_line_is_readable() {
        // The test binary's own command line has no video file.
        let pid = std::process::id();
        // SAFETY: plain call; the handle is owned by the guard.
        let handle = OwnedHandle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.unwrap(),
        );
        let line = command_line(handle.0).expect("own command line");
        assert!(!line.is_empty());
        assert!(file_from_command_line(&line).is_none());
        // A wrong creation time is refused (pid reuse guard).
        assert!(player_file(ProcId { pid, created_ms: 1 }).is_none());
    }
}
