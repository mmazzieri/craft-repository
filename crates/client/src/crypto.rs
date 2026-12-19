//! Sealing with XChaCha20-Poly1305: `[format 1][nonce 24][ciphertext and tag]`, with associated data that binds each
//! sealed value to its place, so that the server cannot move it elsewhere.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{Error, random};

const FORMAT: u8 = 1;
const NONCE: usize = 24;
const TAG: usize = 16;
/// Bytes a sealed value adds to its plaintext.
pub(crate) const OVERHEAD: usize = 1 + NONCE + TAG;

pub(crate) type Key = Zeroizing<[u8; 32]>;

pub(crate) fn seal(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| Error::Refused("bad key length".into()))?;
    let nonce_bytes: [u8; NONCE] = random()?;
    let nonce = XNonce::from(nonce_bytes);
    let sealed = cipher
        .encrypt(&nonce, Payload { msg: plaintext, aad })
        .map_err(|_| Error::Refused("the value is too long to seal".into()))?;
    let mut out = Vec::with_capacity(1 + NONCE + sealed.len());
    out.push(FORMAT);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub(crate) fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
    let (format, rest) = sealed.split_first().ok_or_else(|| Error::Tampered("empty value".into()))?;
    if *format != FORMAT {
        return Err(Error::Tampered(format!("unknown sealing format {format}")));
    }
    if rest.len() < NONCE + TAG {
        return Err(Error::Tampered("value too short".into()));
    }
    let (nonce, body) = rest.split_at(NONCE);
    let nonce = XNonce::try_from(nonce).map_err(|_| Error::Tampered("bad nonce".into()))?;
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| Error::Refused("bad key length".into()))?;
    cipher
        .decrypt(&nonce, Payload { msg: body, aad })
        .map(Zeroizing::new)
        .map_err(|_| Error::Tampered("authentication failed".into()))
}

/// Associated data: a label, then each part with its length, so that parts cannot slide into each other.
pub(crate) fn aad(label: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in std::iter::once(label.as_bytes()).chain(parts.iter().copied()) {
        out.extend_from_slice(&(part.len() as u64).to_le_bytes());
        out.extend_from_slice(part);
    }
    out
}

pub(crate) fn derive(key: &[u8], info: &str) -> Result<Key, Error> {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, key)
        .expand(info.as_bytes(), out.as_mut())
        .map_err(|_| Error::Refused("key derivation failed".into()))?;
    Ok(out)
}

/// The keys of one space, derived from its random space key: one seals records, the other makes opaque ids.
pub struct SpaceKeys {
    space: String,
    records: Key,
    ids: Key,
}

impl SpaceKeys {
    pub(crate) fn new(space: &str, space_key: &[u8; 32]) -> Result<Self, Error> {
        Ok(Self {
            space: space.to_owned(),
            records: derive(space_key, "craft-repository record key v1")?,
            ids: derive(space_key, "craft-repository record id v1")?,
        })
    }

    pub fn space(&self) -> &str {
        &self.space
    }

    /// The id of a record whose own id would tell something (a date, a path): the same on every device, and opaque
    /// to the server.
    pub fn record_id(&self, natural: &[u8]) -> Result<String, Error> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(self.ids.as_ref()).map_err(|_| Error::Refused("bad key length".into()))?;
        mac.update(self.space.as_bytes());
        mac.update(&[0]);
        mac.update(natural);
        Ok(craft_repository_protocol::hex(&mac.finalize().into_bytes()))
    }

    /// A random record id, for elements whose id tells nothing.
    pub fn new_record_id() -> Result<String, Error> {
        Ok(craft_repository_protocol::hex(&random::<32>()?))
    }
}

/// The padded size of a plaintext of `len` bytes: powers of two from 256 bytes to 16 KiB, then whole 16 KiB.
fn padded(len: usize) -> usize {
    let len = len + 4;
    if len <= 16 * 1024 { len.next_power_of_two().max(256) } else { len.div_ceil(16 * 1024) * 16 * 1024 }
}

/// What a record of `len` bytes weighs once sealed: to check it against `max_record_bytes` before sending it.
pub fn sealed_len(len: usize) -> usize {
    padded(len) + OVERHEAD
}

/// Seals the data of a record: padded, then bound to its space and id.
pub fn seal_record(keys: &SpaceKeys, id: &str, data: &[u8]) -> Result<Vec<u8>, Error> {
    let len = u32::try_from(data.len()).map_err(|_| Error::Refused("record too long".into()))?;
    let mut plain = Zeroizing::new(Vec::with_capacity(padded(data.len())));
    plain.extend_from_slice(&len.to_le_bytes());
    plain.extend_from_slice(data);
    plain.resize(padded(data.len()), 0);
    seal(&keys.records, &aad("record", &[keys.space.as_bytes(), id.as_bytes()]), &plain)
}

/// Opens the data of a record, checking that it was sealed for this space and this id.
pub fn open_record(keys: &SpaceKeys, id: &str, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
    let plain = open(&keys.records, &aad("record", &[keys.space.as_bytes(), id.as_bytes()]), sealed)?;
    let (len, rest) = plain.split_at_checked(4).ok_or_else(|| Error::Tampered("record without length".into()))?;
    let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]);
    let len = usize::try_from(len).map_err(|_| Error::Tampered("record length".into()))?;
    rest.get(..len).map(|d| Zeroizing::new(d.to_vec())).ok_or_else(|| Error::Tampered("record length".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_grows_with_the_data_and_hides_small_differences() {
        assert_eq!(sealed_len(0), sealed_len(200));
        assert!(sealed_len(300) > sealed_len(200));
        assert!(sealed_len(100_000) >= 100_000);
        for len in [0, 1, 252, 253, 16 * 1024, 70_000] {
            assert!(padded(len) >= len + 4);
        }
    }
}
