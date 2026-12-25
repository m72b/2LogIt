//! Access tokens at rest: Windows DPAPI (`CryptProtectData`), bound to the
//! current Windows user, with an app-specific entropy so another program of
//! the same user cannot decrypt the blob by just calling `CryptUnprotectData`
//! without knowing it (defence in depth, not a secret against that user).
//!
//! Plain tokens live only in [`SecretString`]s (zeroed on drop) and only
//! while a connection or request needs them; DPAPI's output buffers are
//! zeroed before they are freed.

use twologit_core::secret::{SecretString, zero_bytes};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

/// Bound into every blob (changing it makes stored tokens unreadable).
const ENTROPY: &[u8] = b"2LogIt/media-server-token/v1";

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// Take DPAPI's output: copy, zero, free.
///
/// # Safety
/// `out` must be a blob returned by a successful DPAPI call.
unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if out.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: DPAPI returned `cbData` bytes at `pbData`, owned by us.
    let slice = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
    let copy = slice.to_vec();
    zero_bytes(slice);
    // SAFETY: allocated by DPAPI with LocalAlloc.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
    }
    copy
}

/// Encrypt a token for the current Windows user.
pub fn protect(token: &SecretString) -> Result<Vec<u8>, String> {
    let input = blob(token.expose().as_bytes());
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: valid input blobs that outlive the call; `out` receives a
    // LocalAlloc'd buffer that `take` frees.
    unsafe {
        CryptProtectData(
            &input,
            windows::core::w!("2LogIt media server token"),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|e| format!("could not encrypt the token: {e}"))?;
        Ok(take(out))
    }
}

/// Decrypt a stored token (fails for another Windows user, another
/// machine's profile or a damaged blob).
pub fn unprotect(protected: &[u8]) -> Result<SecretString, String> {
    let input = blob(protected);
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`.
    let mut bytes = unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|_| "the stored token could not be decrypted; sign in again".to_owned())?;
        take(out)
    };
    let text = String::from_utf8(bytes.clone());
    zero_bytes(&mut bytes);
    match text {
        Ok(t) => Ok(SecretString::new(t)),
        Err(e) => {
            let mut raw = e.into_bytes();
            zero_bytes(&mut raw);
            Err("the stored token is damaged; sign in again".into())
        }
    }
}

/// `n` random bytes from the system CSPRNG (`BCryptGenRandom`); an error
/// instead of any fallback (used for PKCE verifiers and OAuth `state`).
pub fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    // SAFETY: a valid, writable buffer.
    let status = unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_err() {
        return Err("the system random number generator failed".into());
    }
    Ok(buf)
}

/// `n` random bytes as lowercase hex (system RNG).
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    // SAFETY: a valid, writable buffer.
    let status = unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_err() {
        // Fall back to time and address entropy; only used for client ids.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()) as u64
            ^ (buf.as_ptr() as u64);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (seed.rotate_left(i as u32 * 7) >> 8) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_round_trip_and_tamper() {
        let token = SecretString::new("abcdEFGH1234-token".into());
        let blob = protect(&token).unwrap();
        assert!(blob.len() >= 16);
        assert!(
            !blob.windows(8).any(|w| w == b"abcdEFGH"),
            "the plain token is not in the blob"
        );
        assert_eq!(unprotect(&blob).unwrap().expose(), "abcdEFGH1234-token");
        let mut damaged = blob.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 0xff;
        assert!(unprotect(&damaged).is_err());
        assert!(unprotect(b"not a dpapi blob at all").is_err());
    }

    #[test]
    fn random_ids_differ() {
        let a = random_hex(16);
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_hex(16));
    }
}
