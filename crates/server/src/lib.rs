//! The server of the craft-repository protocol: the rules of `craft-repository-service` over a store in SQLite (a
//! personal server, one file) or in PostgreSQL (a server for many accounts), reached over HTTP.
//!
//! The server speaks plain HTTP; TLS is the work of a reverse proxy in front of it (`docs/server.md`).
#![forbid(unsafe_code)]

use std::fmt;
use std::path::PathBuf;

use craft_repository_protocol as protocol;
use craft_repository_service::{AccountId, Failure, Store, token_hash};

pub mod http;
mod postgres;
mod sqlite;

pub use postgres::Postgres;
pub use sqlite::Sqlite;

/// The version of the tables, in `PRAGMA user_version` for SQLite and in `craft_repository_schema` for PostgreSQL. A
/// change to the tables raises it and migrates older databases; a database of a newer version is refused.
pub const SCHEMA_VERSION: i64 = 1;

pub(crate) fn to_u64(value: i64) -> Result<u64, Failure> {
    u64::try_from(value).map_err(|_| Failure(format!("a negative number in the database: {value}")))
}

pub(crate) fn to_i64(value: u64) -> Result<i64, Failure> {
    i64::try_from(value).map_err(|_| Failure(format!("a number too large for the database: {value}")))
}

/// Where the data is: `postgres://…` (or `postgresql://…`), `sqlite:<path>` or the path of a SQLite file.
#[derive(Clone, PartialEq, Eq)]
pub enum Database {
    Sqlite(PathBuf),
    Postgres(String),
}

impl Database {
    pub fn parse(text: &str) -> Self {
        if text.starts_with("postgres://") || text.starts_with("postgresql://") {
            Self::Postgres(text.to_owned())
        } else {
            Self::Sqlite(PathBuf::from(text.strip_prefix("sqlite:").unwrap_or(text)))
        }
    }

    /// Opens a connection, making or migrating the tables.
    pub fn open(&self) -> Result<Box<dyn Store + Send>, Failure> {
        Ok(match self {
            Self::Sqlite(path) => Box::new(Sqlite::open(path)?),
            Self::Postgres(url) => Box::new(Postgres::open(url)?),
        })
    }
}

/// Never shows the address of a PostgreSQL server, which can hold a password.
impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(path) => write!(f, "SQLite file {}", path.display()),
            Self::Postgres(_) => f.write_str("PostgreSQL"),
        }
    }
}

/// A new token: 32 random bytes in base64url.
pub fn new_token() -> Result<String, Failure> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Failure(format!("no random numbers: {e}")))?;
    Ok(protocol::encode(&bytes))
}

/// Gives an account a new token, of which the store keeps only the hash.
pub fn add_token(store: &mut dyn Store, account: AccountId) -> Result<String, Failure> {
    let token = new_token()?;
    store.add_token(account, &token_hash(&token))?;
    Ok(token)
}
