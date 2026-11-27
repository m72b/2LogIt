//! A string that holds a secret (a password typed once, a pasted token).
//!
//! * `Debug` never shows the value (`SecretString(<redacted>)`), so a secret
//!   cannot reach a log through a derived `Debug` of a request.
//! * The bytes are overwritten with zeros when the value is dropped
//!   (volatile writes, so the compiler cannot skip them). Copies made by
//!   other code (a JSON frame buffer, an HTTP request body) must be zeroed by
//!   that code; see the IPC framing and the engine's HTTP client.
//! * Serialisation is plain (the dashboard has to send it once); never put a
//!   `SecretString` into a response.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Longest accepted secret (bytes).
pub const MAX_SECRET_LEN: usize = 1024;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// The secret itself; keep the borrow short.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Overwrite a byte buffer with zeros (volatile, not optimised away).
pub fn zero_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: a valid, aligned, exclusive reference to a byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Overwrite a string's bytes with zeros and empty it.
pub fn zero_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8; the string is cleared right after.
    zero_bytes(unsafe { s.as_mut_vec() });
    s.clear();
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zero_string(&mut self.0);
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut s = String::deserialize(d)?;
        if s.len() > MAX_SECRET_LEN {
            zero_string(&mut s);
            return Err(serde::de::Error::custom("secret is too long"));
        }
        Ok(Self(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_value_and_json_roundtrips() {
        let s = SecretString::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "SecretString(<redacted>)");
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, "\"hunter2\"");
        let back: SecretString = serde_json::from_str(&json).unwrap();
        assert_eq!(back.expose(), "hunter2");
        assert!(
            serde_json::from_str::<SecretString>(&format!("\"{}\"", "x".repeat(2000))).is_err()
        );
    }

    #[test]
    fn zeroing_clears_the_bytes() {
        let mut v = b"secret".to_vec();
        zero_bytes(&mut v);
        assert_eq!(v, [0; 6]);
        let mut s = String::from("abc");
        zero_string(&mut s);
        assert!(s.is_empty());
    }
}
