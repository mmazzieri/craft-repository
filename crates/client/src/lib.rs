//! Client of the craft-repository protocol: the keys only the user holds, the encryption of records, a session that
//! speaks to a server through an `Endpoint`, and the sync round. See `docs/encryption.md` and `docs/sync.md`.
//!
//! What leaves this crate for the server is always encrypted: key slots wrapped with the passphrase or the recovery
//! key, space keys wrapped with the account key, records sealed with the space key.
#![forbid(unsafe_code)]

mod crypto;
mod recovery;
mod session;
mod slots;
mod sync;

pub use crypto::{SpaceKeys, open_record, seal_record, sealed_len};
pub use recovery::RecoveryKey;
pub use session::{Change, Session, Space};
pub use slots::{AccountKey, KdfParams, KeyRing};
pub use sync::{Replica, Report, Resolution, SyncState, sync};

use std::fmt;

/// What can go wrong on the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The server answered with an error.
    Server { status: u16, code: String, message: String },
    /// A write was based on versions that changed; nothing was written.
    Conflict(Vec<craft_repository_protocol::Conflict>),
    /// The passphrase or the recovery key does not open the key slots.
    WrongKey,
    /// A recovery key that was typed wrong: its check digits do not match.
    BadRecoveryKey,
    /// What the server gave cannot be opened with these keys: changed, swapped or not ours.
    Tampered(String),
    /// Data over the limits of this server, or parameters outside what the client accepts.
    Refused(String),
    /// The system could not give random bytes.
    Random,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server { status, code, message } => write!(f, "server error {status} {code}: {message}"),
            Self::Conflict(c) => write!(f, "{} records changed on the server", c.len()),
            Self::WrongKey => f.write_str("the passphrase or recovery key does not open these keys"),
            Self::BadRecoveryKey => f.write_str("the recovery key is mistyped"),
            Self::Tampered(what) => write!(f, "data from the server could not be verified: {what}"),
            Self::Refused(what) => f.write_str(what),
            Self::Random => f.write_str("the system gave no random bytes"),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Random)?;
    Ok(bytes)
}
