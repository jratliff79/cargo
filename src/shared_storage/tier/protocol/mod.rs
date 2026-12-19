//! Unary Connect RPCs for the local storage service.
//!
//! Regenerate `wire.rs` from `protocol/storage.proto` with prost-build.
//! The checked-in messages keep protoc out of Cargo's build.

mod wire;

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, ensure, format_err};
use prost::Message;
use wire::{Access, Capabilities, Offer, Status, Transfer, TransferResult};

use super::{MAX_INDEX, MAX_MANIFEST, MAX_OBJECT};
use crate::CargoResult;

pub(super) const SERVICE: &str = "cargo.storage.v1.StorageService";
pub(super) const MAX_FRAME: usize = 65536;
const MAX_TOKEN: usize = 1024;
pub(super) const FILE: &str = "data";

#[derive(Debug)]
pub(super) struct Session {
    pub(super) frame: usize,
    pub(super) repository: String,
    access: Access,
    token: usize,
}

#[derive(Debug)]
pub(super) enum Key {
    Object(String),
    Manifest(String),
    Index(String),
}

impl Key {
    fn wire(&self) -> CargoResult<String> {
        let (kind, hash) = match self {
            Self::Object(hash) => ("object", hash),
            Self::Manifest(hash) => ("manifest", hash),
            Self::Index(hash) => ("index", hash),
        };
        ensure!(
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid storage key"
        );
        Ok(format!("{kind}/{hash}"))
    }

    fn limit(&self) -> u64 {
        match self {
            Self::Object(_) => MAX_OBJECT,
            Self::Manifest(_) => MAX_MANIFEST,
            Self::Index(_) => MAX_INDEX,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Operation<'a> {
    Get,
    Put,
    PutIf(Option<&'a str>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Missing,
    Present { size: u64, token: Option<String> },
    Stored,
    Conflict,
}

pub(super) struct Call {
    pub(super) method: &'static str,
    pub(super) body: Vec<u8>,
}

pub(super) fn initialize() -> Call {
    Call {
        method: "GetCapabilities",
        body: Offer {
            max_message_bytes: MAX_FRAME as u32,
            max_token_bytes: MAX_TOKEN as u32,
        }
        .encode_to_vec(),
    }
}

fn opaque(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

pub(super) fn negotiated(frame: &[u8]) -> CargoResult<Session> {
    ensure!(frame.len() <= MAX_FRAME, "oversized storage response");
    let agreement = Capabilities::decode(frame)?;
    let access = agreement.access();
    ensure!(
        agreement.service == SERVICE && access != Access::Unspecified,
        "incompatible storage service"
    );
    let frame = agreement.max_message_bytes as usize;
    let token = agreement.max_token_bytes as usize;
    ensure!(
        (256..=MAX_FRAME).contains(&frame) && (1..=MAX_TOKEN).contains(&token),
        "invalid storage limits"
    );
    ensure!(
        opaque(&agreement.repository, 256),
        "invalid storage repository ID"
    );
    Ok(Session {
        frame,
        repository: agreement.repository,
        access,
        token,
    })
}

impl Session {
    pub(super) fn writable(&self) -> bool {
        self.access == Access::ReadWrite
    }

    pub(super) fn request(
        &self,
        key: &Key,
        op: Operation<'_>,
        staging: &Path,
    ) -> CargoResult<Call> {
        let method = match op {
            Operation::Get => "Get",
            Operation::Put if self.writable() && !matches!(key, Key::Index(_)) => "Put",
            Operation::PutIf(expected) if self.writable() && matches!(key, Key::Index(_)) => {
                ensure!(
                    expected.is_none_or(|token| opaque(token, self.token)),
                    "invalid storage precondition"
                );
                "PutIf"
            }
            _ => bail!("unsupported storage operation"),
        };
        let path = staging
            .to_str()
            .ok_or_else(|| format_err!("storage staging path must be UTF-8"))?;
        ensure!(
            staging.is_absolute()
                && staging.file_name().is_some()
                && path.len() <= 4096
                && !path.contains('\0')
                && !staging
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                && staging.components().collect::<PathBuf>().as_os_str() == staging.as_os_str(),
            "invalid storage staging path"
        );
        let body = Transfer {
            repository: self.repository.clone(),
            key: key.wire()?,
            staging: path.to_owned(),
            expected_token: match op {
                Operation::PutIf(token) => token.map(str::to_owned),
                _ => None,
            },
        }
        .encode_to_vec();
        ensure!(body.len() <= self.frame, "oversized storage request");
        Ok(Call { method, body })
    }

    pub(super) fn reply(&self, key: &Key, op: Operation<'_>, frame: &[u8]) -> CargoResult<Reply> {
        ensure!(frame.len() <= self.frame, "oversized storage response");
        let result = TransferResult::decode(frame)?;
        Ok(match (op, result.status(), result.size, result.token) {
            (Operation::Get, Status::Missing, None, None) => Reply::Missing,
            (Operation::Get, Status::Present, Some(size), token) => {
                ensure!(size <= key.limit(), "oversized storage item");
                ensure!(
                    match key {
                        Key::Index(_) => token
                            .as_ref()
                            .is_some_and(|value| opaque(value, self.token)),
                        _ => token.is_none(),
                    },
                    "invalid storage token"
                );
                Reply::Present { size, token }
            }
            (Operation::Put | Operation::PutIf(_), Status::Stored, None, None) => Reply::Stored,
            (Operation::PutIf(_), Status::Conflict, None, None) => Reply::Conflict,
            _ => bail!("unexpected storage result"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities() -> Capabilities {
        Capabilities {
            service: SERVICE.into(),
            repository: "example".into(),
            max_message_bytes: 4096,
            max_token_bytes: 32,
            access: Access::ReadWrite.into(),
        }
    }

    #[test]
    fn unary_messages() {
        let call = initialize();
        assert_eq!(call.method, "GetCapabilities");
        assert_eq!(call.body, b"\x08\x80\x80\x04\x10\x80\x08");
        let session = negotiated(&capabilities().encode_to_vec()).unwrap();
        let key = Key::Index("a".repeat(64));
        let op = Operation::PutIf(Some("first"));
        let call = session
            .request(&key, op, Path::new("/private/root"))
            .unwrap();
        assert_eq!(call.method, "PutIf");
        assert_eq!(
            call.body,
            concat!(
                "\x0a\x07example\x12\x46index/",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "\x1a\x0d/private/root\x22\x05first"
            )
            .as_bytes()
        );
        assert_eq!(
            session.reply(&key, op, b"\x08\x04").unwrap(),
            Reply::Conflict
        );
        assert_eq!(
            session
                .reply(&key, Operation::Get, b"\x08\x02\x10\x00\x1a\x03one")
                .unwrap(),
            Reply::Present {
                size: 0,
                token: Some("one".into())
            }
        );
    }

    #[test]
    fn require_compatible_service_and_limits() {
        for bad in [
            Capabilities {
                service: "other".into(),
                ..capabilities()
            },
            Capabilities {
                repository: String::new(),
                ..capabilities()
            },
            Capabilities {
                max_message_bytes: 65537,
                ..capabilities()
            },
            Capabilities {
                max_token_bytes: 0,
                ..capabilities()
            },
            Capabilities {
                access: 99,
                ..capabilities()
            },
        ] {
            assert!(negotiated(&bad.encode_to_vec()).is_err());
        }
    }

    #[test]
    fn enforce_write_capabilities_and_preconditions() {
        let dir = Path::new("/private/one");
        let index = Key::Index("a".repeat(64));
        let blob = Key::Object("b".repeat(64));
        let mut caps = capabilities();
        let rw = negotiated(&caps.encode_to_vec()).unwrap();
        assert!(rw.request(&index, Operation::Put, dir).is_err());
        assert!(rw.request(&blob, Operation::PutIf(None), dir).is_err());
        assert!(rw.request(&index, Operation::PutIf(Some("")), dir).is_err());
        caps.access = Access::ReadOnly.into();
        let ro = negotiated(&caps.encode_to_vec()).unwrap();
        assert!(ro.request(&blob, Operation::Put, dir).is_err());
        assert!(ro.request(&index, Operation::PutIf(None), dir).is_err());
        assert!(ro.request(&blob, Operation::Get, dir).is_ok());
    }

    #[test]
    fn reject_malformed_or_inconsistent_results() {
        let s = negotiated(&capabilities().encode_to_vec()).unwrap();
        let key = Key::Index("a".repeat(64));
        for bytes in [
            &b""[..],
            b"\x08",
            b"\x08\x03",
            b"\x08\x01\x10\x00",
            b"\x08\x02\x10\x00",
            b"\x08\x02\x1a\x01a",
            b"\x08\x7f",
            &vec![0; 4097],
        ] {
            assert!(s.reply(&key, Operation::Get, bytes).is_err());
        }
    }

    #[test]
    fn reject_invalid_keys_and_staging() {
        let s = negotiated(&capabilities().encode_to_vec()).unwrap();
        let key = Key::Object("b".repeat(64));
        for path in ["relative", "/a/../b", "/a//b", "/a/./b", "/a\0b", "/"] {
            assert!(s.request(&key, Operation::Get, Path::new(path)).is_err());
        }
        for hash in ["../x".to_owned(), "A".repeat(64), "b".repeat(63)] {
            assert!(
                s.request(&Key::Manifest(hash), Operation::Get, Path::new("/a"))
                    .is_err()
            );
        }
    }
}
