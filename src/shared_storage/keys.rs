//! Validated content-addressed hash types for `storage/v2`.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Stack-allocated 64-character lowercase hex encoding of a [`ContentHash`].
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct HexDigest([u8; 64]);

impl HexDigest {
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: `HexDigest` is only constructed from ASCII lowercase hex digits.
        std::str::from_utf8(&self.0).expect("valid ASCII hex")
    }
}

impl Deref for HexDigest {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for HexDigest {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for HexDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated 32-byte BLAKE3 content digest, serialized as 64 lowercase hex
/// characters.
///
/// Wrapping the decoded bytes guarantees by construction that every
/// [`ContentHash`] has a valid 64-character hex representation, eliminating
/// ad-hoc length checks and preventing panics when partitioning paths by their
/// two-character hex prefix.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct ContentHash([u8; 32]);

/// Error returned when parsing a [`ContentHash`] from an invalid hex string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InvalidContentHash;

impl fmt::Display for InvalidContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected 64 lowercase hexadecimal characters")
    }
}

impl std::error::Error for InvalidContentHash {}

impl ContentHash {
    /// Converts a [`blake3::Hash`] directly into a [`ContentHash`].
    pub(crate) fn from_blake3(hash: blake3::Hash) -> Self {
        Self(*hash.as_bytes())
    }

    /// Computes the BLAKE3 [`ContentHash`] of `bytes`.
    pub(crate) fn of_bytes(bytes: &[u8]) -> Self {
        Self::from_blake3(blake3::hash(bytes))
    }

    /// Parses a 64-character lowercase hexadecimal digest.
    pub(crate) fn from_hex(hex: &str) -> Result<Self, InvalidContentHash> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return Err(InvalidContentHash);
        }
        let mut out = [0u8; 32];
        for (i, chunk) in bytes.chunks_exact(2).enumerate() {
            let hi = decode_lower_hex_nibble(chunk[0]).ok_or(InvalidContentHash)?;
            let lo = decode_lower_hex_nibble(chunk[1]).ok_or(InvalidContentHash)?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// Encodes the digest as a stack-allocated 64-character lowercase hex string.
    pub(crate) fn to_hex(self) -> HexDigest {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 64];
        for (i, &byte) in self.0.iter().enumerate() {
            out[i * 2] = HEX[(byte >> 4) as usize];
            out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
        }
        HexDigest(out)
    }

    /// Joins `<prefix>/<suffix>` onto `dir` where `<prefix>` is the first two
    /// hex characters and `<suffix>` is the remaining 62.
    pub(crate) fn partitioned_path(self, dir: &Path) -> PathBuf {
        let hex = self.to_hex();
        let s = hex.as_str();
        dir.join(&s[..2]).join(&s[2..])
    }
}

fn decode_lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

impl From<blake3::Hash> for ContentHash {
    fn from(hash: blake3::Hash) -> Self {
        Self::from_blake3(hash)
    }
}

impl FromStr for ContentHash {
    type Err = InvalidContentHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.to_hex().as_str())
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({})", self.to_hex().as_str())
    }
}

impl Serialize for ContentHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.to_hex().as_str())
    }
}

impl<'de> Deserialize<'de> for ContentHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_hex_and_rejects_invalid_inputs() {
        let hash = ContentHash::of_bytes(b"hello world");
        let hex = hash.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(ContentHash::from_hex(&hex).unwrap(), hash);

        let json = serde_json::to_string(&hash).unwrap();
        assert_eq!(serde_json::from_str::<ContentHash>(&json).unwrap(), hash);

        assert!(ContentHash::from_hex("").is_err());
        assert!(ContentHash::from_hex("abcd").is_err());
        assert!(ContentHash::from_hex(&hex.to_uppercase()).is_err());
        assert!(ContentHash::from_hex(&format!("{}z", &hex[..63])).is_err());
    }
}
