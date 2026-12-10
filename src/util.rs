//! Small cross-module helpers.

use std::path::PathBuf;

/// Lowercase hex for stable SHA-256 fingerprints and existing disk formats.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

#[cfg(test)]
mod digest_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn hex_and_streaming_sha256_match_reference() {
        assert_eq!(hex_lower(&[0, 15, 16, 255]), "000f10ff");
        for len in [0, 1, 55, 56, 63, 64, 65, 4096, 1024 * 1024] {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 31 + i / 7) as u8).collect();
            let expected = format!("{:x}", Sha256::digest(&bytes));
            assert_eq!(sha256_hex(&bytes), expected);
            let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
            for part in bytes.chunks(97) {
                ctx.update(part);
            }
            assert_eq!(hex_lower(ctx.finish().as_ref()), expected);
        }
    }
}

/// The user's home directory, or `None` when the environment names none.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}
