//! The account key and its slots. A random account key opens every space of the account; it is kept on the server
//! only wrapped, once with a key derived from the passphrase (Argon2id) and once with the recovery key. Each slot alone
//! opens it; changing the passphrase rewrites one slot and nothing else.

use argon2::{Algorithm, Argon2, Params, Version};
use craft_repository_protocol::{decode, encode};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::crypto::{Key, SpaceKeys, aad, derive, open, seal};
use crate::{Error, RecoveryKey, random};

const FORMAT: u32 = 1;
const PASSPHRASE: &str = "passphrase";
const RECOVERY: &str = "recovery";
/// Key slots of an account or a space are small; anything larger is not ours.
const MAX_SLOTS_BYTES: usize = 64 * 1024;
const MAX_SLOTS: usize = 16;

/// The cost of deriving a key from the passphrase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    /// Memory in KiB.
    pub m: u32,
    /// Passes.
    pub t: u32,
    /// Lanes.
    pub p: u32,
}

impl KdfParams {
    /// 64 MiB and 3 passes: affordable on a phone and in a browser, costly for whoever tries passphrases.
    pub const DEFAULT: Self = Self { m: 64 * 1024, t: 3, p: 1 };
    /// The cheapest the client accepts, for tests: 8 MiB and one pass.
    pub const LEAST: Self = Self { m: 8 * 1024, t: 1, p: 1 };
    /// The most the client accepts from a slot, so that a slot cannot make a device run out of memory or time.
    pub const MOST: Self = Self { m: 1024 * 1024, t: 10, p: 4 };

    fn check(self) -> Result<Self, Error> {
        let fits = |v, lo, hi| (lo..=hi).contains(&v);
        if fits(self.m, Self::LEAST.m, Self::MOST.m) && fits(self.t, 1, Self::MOST.t) && fits(self.p, 1, Self::MOST.p) {
            Ok(self)
        } else {
            Err(Error::Refused(format!("passphrase parameters outside what the client accepts: {self:?}")))
        }
    }

    fn derive(self, passphrase: &str, salt: &[u8]) -> Result<Key, Error> {
        let params = Params::new(self.check()?.m, self.t, self.p, Some(32))
            .map_err(|e| Error::Refused(format!("passphrase parameters: {e}")))?;
        let mut out = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), salt, out.as_mut())
            .map_err(|e| Error::Refused(format!("passphrase derivation: {e}")))?;
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Slot {
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf: Option<KdfParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    salt: Option<String>,
    key: String,
    /// Fields of slots of later versions (a passkey, say), kept as they are.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

/// The slots of an account, as kept in `/v1/keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRing {
    format: u32,
    slots: Vec<Slot>,
}

/// The key that opens every space of the account. It never leaves the device unwrapped.
pub struct AccountKey(Key);

#[derive(Serialize, Deserialize)]
struct SpaceSlot {
    format: u32,
    key: String,
}

fn slot_aad(kind: &str) -> Vec<u8> {
    aad("account slot", &[kind.as_bytes()])
}

fn passphrase_slot(account: &AccountKey, passphrase: &str, params: KdfParams) -> Result<Slot, Error> {
    let salt: [u8; 16] = random()?;
    let kek = params.derive(passphrase, &salt)?;
    let key = seal(&kek, &slot_aad(PASSPHRASE), account.0.as_ref())?;
    Ok(Slot {
        kind: PASSPHRASE.into(),
        kdf: Some(params),
        salt: Some(encode(&salt)),
        key: encode(&key),
        extra: serde_json::Map::new(),
    })
}

fn recovery_slot(account: &AccountKey, recovery: &RecoveryKey) -> Result<Slot, Error> {
    let kek = derive(recovery.secret(), "craft-repository recovery slot v1")?;
    let key = seal(&kek, &slot_aad(RECOVERY), account.0.as_ref())?;
    Ok(Slot { kind: RECOVERY.into(), kdf: None, salt: None, key: encode(&key), extra: serde_json::Map::new() })
}

fn to_key(bytes: &[u8]) -> Result<Key, Error> {
    let array: [u8; 32] = bytes.try_into().map_err(|_| Error::Tampered("a key is not 32 bytes".into()))?;
    Ok(Zeroizing::new(array))
}

impl KeyRing {
    /// A new account key with its two slots. The recovery key is shown to the user once and never kept.
    pub fn create(passphrase: &str, params: KdfParams) -> Result<(Self, AccountKey, RecoveryKey), Error> {
        let account = AccountKey(Zeroizing::new(random()?));
        let recovery = RecoveryKey::generate()?;
        let slots = vec![passphrase_slot(&account, passphrase, params)?, recovery_slot(&account, &recovery)?];
        Ok((Self { format: FORMAT, slots }, account, recovery))
    }

    fn slot(&self, kind: &str) -> Result<&Slot, Error> {
        self.slots.iter().find(|s| s.kind == kind).ok_or_else(|| Error::Tampered(format!("no {kind} slot")))
    }

    fn replace(&mut self, slot: Slot) {
        self.slots.retain(|s| s.kind != slot.kind);
        self.slots.push(slot);
    }

    pub fn open_with_passphrase(&self, passphrase: &str) -> Result<AccountKey, Error> {
        let slot = self.slot(PASSPHRASE)?;
        let params = slot.kdf.ok_or_else(|| Error::Tampered("passphrase slot without parameters".into()))?;
        let salt = slot.salt.as_deref().and_then(decode).ok_or_else(|| Error::Tampered("slot salt".into()))?;
        let kek = params.derive(passphrase, &salt)?;
        let sealed = decode(&slot.key).ok_or_else(|| Error::Tampered("slot key".into()))?;
        let key = open(&kek, &slot_aad(PASSPHRASE), &sealed).map_err(|_| Error::WrongKey)?;
        Ok(AccountKey(to_key(&key)?))
    }

    pub fn open_with_recovery(&self, recovery: &RecoveryKey) -> Result<AccountKey, Error> {
        let slot = self.slot(RECOVERY)?;
        let kek = derive(recovery.secret(), "craft-repository recovery slot v1")?;
        let sealed = decode(&slot.key).ok_or_else(|| Error::Tampered("slot key".into()))?;
        let key = open(&kek, &slot_aad(RECOVERY), &sealed).map_err(|_| Error::WrongKey)?;
        Ok(AccountKey(to_key(&key)?))
    }

    /// A new passphrase: the passphrase slot is made again; the recovery key still works.
    pub fn set_passphrase(&mut self, account: &AccountKey, passphrase: &str, params: KdfParams) -> Result<(), Error> {
        let slot = passphrase_slot(account, passphrase, params)?;
        self.replace(slot);
        Ok(())
    }

    /// A new recovery key, for when the old one is lost: the old one stops working.
    pub fn new_recovery_key(&mut self, account: &AccountKey) -> Result<RecoveryKey, Error> {
        let recovery = RecoveryKey::generate()?;
        self.replace(recovery_slot(account, &recovery)?);
        Ok(recovery)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(self).map_err(|e| Error::Refused(e.to_string()))
    }

    /// Reads the slots kept on a server: hostile input, so sizes are capped and nothing is trusted until it opens.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_SLOTS_BYTES {
            return Err(Error::Tampered("key slots too large".into()));
        }
        let ring: Self = serde_json::from_slice(bytes).map_err(|e| Error::Tampered(format!("key slots: {e}")))?;
        if ring.format != FORMAT {
            return Err(Error::Refused(format!("key slots of format {}: update the app", ring.format)));
        }
        if ring.slots.len() > MAX_SLOTS {
            return Err(Error::Tampered("too many key slots".into()));
        }
        Ok(ring)
    }
}

impl AccountKey {
    fn space_aad(space: &str) -> Vec<u8> {
        aad("space key", &[space.as_bytes()])
    }

    /// A new random key for a space: its keys, and its slot to keep in `/v1/spaces/{space}/keys`.
    pub fn new_space(&self, space: &str) -> Result<(SpaceKeys, Vec<u8>), Error> {
        let space_key: Key = Zeroizing::new(random()?);
        let sealed = seal(&self.0, &Self::space_aad(space), space_key.as_ref())?;
        let slot = serde_json::to_vec(&SpaceSlot { format: FORMAT, key: encode(&sealed) })
            .map_err(|e| Error::Refused(e.to_string()))?;
        Ok((SpaceKeys::new(space, &space_key)?, slot))
    }

    /// Opens the slot of a space. A slot of another space, or of another account, does not open.
    pub fn open_space(&self, space: &str, slot: &[u8]) -> Result<SpaceKeys, Error> {
        if slot.len() > MAX_SLOTS_BYTES {
            return Err(Error::Tampered("space slot too large".into()));
        }
        let slot: SpaceSlot = serde_json::from_slice(slot).map_err(|e| Error::Tampered(format!("space slot: {e}")))?;
        if slot.format != FORMAT {
            return Err(Error::Refused(format!("space slot of format {}: update the app", slot.format)));
        }
        let sealed = decode(&slot.key).ok_or_else(|| Error::Tampered("space slot key".into()))?;
        let space_key = open(&self.0, &Self::space_aad(space), &sealed)?;
        SpaceKeys::new(space, &*to_key(&space_key)?)
    }
}
