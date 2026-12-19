//! Wire types of the craft-repository protocol, version 1 (`docs/protocol.md`).
//!
//! No I/O: a server and a client both build on these types, and `Endpoint` lets the conformance suite talk to a
//! server in memory or over the network alike.
#![forbid(unsafe_code)]

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The version a server of this crate announces.
pub const PROTOCOL: u32 = 1;

/// Error codes of `ErrorBody::error`.
pub mod code {
    pub const BAD_REQUEST: &str = "bad_request";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const NOT_FOUND: &str = "not_found";
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    pub const CONFLICT: &str = "conflict";
    pub const HISTORY_GONE: &str = "history_gone";
    pub const TOO_LARGE: &str = "too_large";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const UNAVAILABLE: &str = "unavailable";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// A request as the protocol sees it: what HTTP carries, without the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// Path and query, as `/v1/spaces/…/changes?since=3`.
    pub path: String,
    pub token: Option<String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Self { method, path: path.into(), token: None, body: Vec::new() }
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::Get, path)
    }

    pub fn post(path: impl Into<String>) -> Self {
        Self::new(Method::Post, path)
    }

    pub fn put(path: impl Into<String>) -> Self {
        Self::new(Method::Put, path)
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::Delete, path)
    }

    pub fn token(mut self, token: &str) -> Self {
        self.token = Some(token.to_owned());
        self
    }

    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    /// A JSON body. A value that cannot be written gives an empty body, which every route refuses.
    pub fn json<T: Serialize>(self, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_default();
        self.body(body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// `application/json` or `application/octet-stream`.
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json<T: Serialize>(status: u16, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Self { status, content_type: JSON, body },
            Err(_) => Self::error(400, code::BAD_REQUEST, "the answer could not be written"),
        }
    }

    pub fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self { status, content_type: OCTETS, body }
    }

    pub fn empty(status: u16) -> Self {
        Self { status, content_type: JSON, body: Vec::new() }
    }

    pub fn error(status: u16, code: &str, message: &str) -> Self {
        Self::error_body(status, ErrorBody::new(code, message))
    }

    pub fn error_body(status: u16, body: ErrorBody) -> Self {
        let body = serde_json::to_vec(&body).unwrap_or_default();
        Self { status, content_type: JSON, body }
    }

    /// The body read as `T`.
    pub fn parse<T: for<'de> Deserialize<'de>>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.body).map_err(|e| format!("{e} in {}", String::from_utf8_lossy(&self.body)))
    }
}

pub const JSON: &str = "application/json";
pub const OCTETS: &str = "application/octet-stream";

/// A server, reached in memory or over the network.
pub trait Endpoint {
    fn handle(&mut self, request: Request) -> Response;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub max_record_bytes: u64,
    pub max_commit_records: u64,
    pub max_commit_bytes: u64,
    pub max_blob_bytes: u64,
    pub max_page_records: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_record_bytes: 64 * 1024,
            max_commit_records: 1000,
            max_commit_bytes: 8 * 1024 * 1024,
            max_blob_bytes: 64 * 1024 * 1024,
            max_page_records: 1000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub protocol: u32,
    pub limits: Limits,
    pub tombstone_retention_days: u32,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub id: String,
    pub app: String,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceList {
    pub spaces: Vec<Space>,
}

/// A record as the server gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub version: u64,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    pub records: Vec<Record>,
    pub seq: u64,
    pub more: bool,
}

/// A record as the client writes it: `data`, or `deleted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Write {
    pub id: String,
    pub base: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub records: Vec<Write>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    pub id: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Committed {
    pub seq: u64,
    pub records: Vec<Written>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub id: String,
    pub version: u64,
    #[serde(default)]
    pub deleted: bool,
}

/// Key slots as the server gives them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keys {
    pub version: u64,
    pub data: String,
}

/// Key slots as the client puts them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutKeys {
    pub base: u64,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeysVersion {
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceExport {
    pub id: String,
    pub app: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Keys>,
    pub records: Vec<Record>,
    pub blobs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Export {
    pub protocol: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Keys>,
    pub spaces: Vec<SpaceExport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon: Option<u64>,
}

impl ErrorBody {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            error: code.to_owned(),
            message: message.to_owned(),
            conflicts: Vec::new(),
            version: None,
            horizon: None,
        }
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 32 lowercase hexadecimal digits.
pub fn is_space_id(s: &str) -> bool {
    is_hex(s, 32)
}

/// 64 lowercase hexadecimal digits.
pub fn is_record_id(s: &str) -> bool {
    is_hex(s, 64)
}

/// 64 lowercase hexadecimal digits: the SHA-256 of the blob.
pub fn is_blob_id(s: &str) -> bool {
    is_hex(s, 64)
}

/// 1 to 32 characters of `a-z`, `0-9` and `-`, starting with a letter.
pub fn is_app(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && s.len() <= 32
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    out
}

/// The id of a blob with these bytes.
pub fn blob_id(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_refuse_what_could_escape_a_path_or_differ_in_case() {
        assert!(is_space_id(&"a".repeat(32)));
        assert!(!is_space_id(&"A".repeat(32)));
        assert!(!is_space_id(&format!("{}/", "a".repeat(31))));
        assert!(!is_record_id(&"a".repeat(63)));
        assert!(is_app("cashcraft"));
        assert!(!is_app("1app"));
        assert!(!is_app("app/../x"));
        assert!(!is_app(&"a".repeat(33)));
    }
}
