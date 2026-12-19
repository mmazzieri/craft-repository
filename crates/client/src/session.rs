//! A session with a server: the account's slots, spaces, commits and changes, with everything sealed and opened on
//! the way. The server sees only what `docs/protocol.md` says it sees.

use craft_repository_protocol::{
    Changes, Commit, Committed, Endpoint, ErrorBody, Info, Keys, KeysVersion, PutKeys, Request, Response, Write,
    decode, encode, hex,
};
use serde::de::DeserializeOwned;
use serde_json::json;
use zeroize::Zeroizing;

use crate::crypto::{OVERHEAD, SpaceKeys, open_record, seal_record, sealed_len};
use crate::{AccountKey, Error, KdfParams, KeyRing, RecoveryKey, random};

pub struct Session<E: Endpoint> {
    endpoint: E,
    token: String,
    info: Option<Info>,
    /// The version of the account's slots on the server, as last seen.
    ring_version: u64,
}

/// An open space: its id, its keys and the last sequence read from the server.
pub struct Space {
    pub keys: SpaceKeys,
    pub seq: u64,
}

/// A record as it came from the server, opened.
#[derive(Debug)]
pub struct Change {
    pub id: String,
    pub version: u64,
    /// `None` for a deleted record.
    pub data: Option<Zeroizing<Vec<u8>>>,
}

fn server_error(response: &Response) -> Error {
    match response.parse::<ErrorBody>() {
        Ok(body) if body.error == craft_repository_protocol::code::CONFLICT && !body.conflicts.is_empty() => {
            Error::Conflict(body.conflicts)
        }
        Ok(body) => Error::Server { status: response.status, code: body.error, message: body.message },
        Err(_) => Error::Server {
            status: response.status,
            code: String::new(),
            message: String::from_utf8_lossy(&response.body).chars().take(200).collect(),
        },
    }
}

impl<E: Endpoint> Session<E> {
    pub fn new(endpoint: E, token: &str) -> Self {
        Self { endpoint, token: token.to_owned(), info: None, ring_version: 0 }
    }

    pub fn endpoint(&mut self) -> &mut E {
        &mut self.endpoint
    }

    fn call(&mut self, request: Request) -> Response {
        let token = self.token.clone();
        self.endpoint.handle(request.token(&token))
    }

    fn expect<T: DeserializeOwned>(&mut self, request: Request) -> Result<T, Error> {
        let response = self.call(request);
        if !(200..300).contains(&response.status) {
            return Err(server_error(&response));
        }
        response.parse().map_err(Error::Tampered)
    }

    pub fn info(&mut self) -> Result<Info, Error> {
        if let Some(info) = &self.info {
            return Ok(info.clone());
        }
        let response = self.endpoint.handle(Request::get("/v1/info"));
        if response.status != 200 {
            return Err(server_error(&response));
        }
        let info: Info = response.parse().map_err(Error::Tampered)?;
        if info.protocol != craft_repository_protocol::PROTOCOL {
            return Err(Error::Refused(format!("the server speaks protocol {}", info.protocol)));
        }
        self.info = Some(info.clone());
        Ok(info)
    }

    /// The account's slots as kept on the server, or `None` for an account that has none yet.
    pub fn key_ring(&mut self) -> Result<Option<KeyRing>, Error> {
        let response = self.call(Request::get("/v1/keys"));
        if response.status == 404 {
            self.ring_version = 0;
            return Ok(None);
        }
        if response.status != 200 {
            return Err(server_error(&response));
        }
        let keys: Keys = response.parse().map_err(Error::Tampered)?;
        let bytes = decode(&keys.data).ok_or_else(|| Error::Tampered("key slots are not base64url".into()))?;
        self.ring_version = keys.version;
        KeyRing::from_bytes(&bytes).map(Some)
    }

    /// Puts the slots back, from the version last read; another device that changed them in between makes it fail.
    pub fn put_key_ring(&mut self, ring: &KeyRing) -> Result<(), Error> {
        let put = PutKeys { base: self.ring_version, data: encode(&ring.to_bytes()?) };
        let done: KeysVersion = self.expect(Request::put("/v1/keys").json(&put))?;
        self.ring_version = done.version;
        Ok(())
    }

    /// First use of an account: makes its key and slots. The recovery key is for the user to keep, once.
    pub fn create_account(&mut self, passphrase: &str, params: KdfParams) -> Result<(AccountKey, RecoveryKey), Error> {
        if self.key_ring()?.is_some() {
            return Err(Error::Refused("this account has its keys already".into()));
        }
        let (ring, account, recovery) = KeyRing::create(passphrase, params)?;
        self.put_key_ring(&ring)?;
        Ok((account, recovery))
    }

    pub fn unlock(&mut self, passphrase: &str) -> Result<AccountKey, Error> {
        self.key_ring()?
            .ok_or_else(|| Error::Refused("this account has no keys yet".into()))?
            .open_with_passphrase(passphrase)
    }

    pub fn unlock_with_recovery(&mut self, recovery: &RecoveryKey) -> Result<AccountKey, Error> {
        self.key_ring()?
            .ok_or_else(|| Error::Refused("this account has no keys yet".into()))?
            .open_with_recovery(recovery)
    }

    /// A new passphrase, from an account already open (with the old passphrase or the recovery key).
    pub fn change_passphrase(
        &mut self,
        account: &AccountKey,
        passphrase: &str,
        params: KdfParams,
    ) -> Result<(), Error> {
        let mut ring = self.key_ring()?.ok_or_else(|| Error::Refused("this account has no keys yet".into()))?;
        ring.set_passphrase(account, passphrase, params)?;
        self.put_key_ring(&ring)
    }

    /// A new space for `app`, with a random id and key.
    pub fn create_space(&mut self, account: &AccountKey, app: &str) -> Result<Space, Error> {
        let id = hex(&random::<16>()?);
        let _: craft_repository_protocol::Space =
            self.expect(Request::post("/v1/spaces").json(&json!({"id": id, "app": app})))?;
        let (keys, slot) = account.new_space(&id)?;
        let _: KeysVersion =
            self.expect(Request::put(format!("/v1/spaces/{id}/keys")).json(&PutKeys { base: 0, data: encode(&slot) }))?;
        Ok(Space { keys, seq: 0 })
    }

    /// The spaces of the account, as `(id, app)`.
    pub fn spaces(&mut self) -> Result<Vec<(String, String)>, Error> {
        let list: craft_repository_protocol::SpaceList = self.expect(Request::get("/v1/spaces"))?;
        Ok(list.spaces.into_iter().map(|s| (s.id, s.app)).collect())
    }

    pub fn open_space(&mut self, account: &AccountKey, id: &str) -> Result<Space, Error> {
        let keys: Keys = self.expect(Request::get(format!("/v1/spaces/{id}/keys")))?;
        let slot = decode(&keys.data).ok_or_else(|| Error::Tampered("space slot is not base64url".into()))?;
        Ok(Space { keys: account.open_space(id, &slot)?, seq: 0 })
    }

    /// Writes records, all or none: `(id, base, data)`, with `None` to delete. Data is padded and sealed here.
    pub fn commit(&mut self, space: &Space, writes: &[(String, u64, Option<&[u8]>)]) -> Result<Committed, Error> {
        let limits = self.info()?.limits;
        let mut records = Vec::with_capacity(writes.len());
        for (id, base, data) in writes {
            let data = match data {
                Some(data) => {
                    if sealed_len(data.len()) as u64 > limits.max_record_bytes {
                        return Err(Error::Refused(format!(
                            "a record of {} bytes is over what this server keeps ({} bytes sealed, {OVERHEAD} of them for the seal)",
                            data.len(),
                            limits.max_record_bytes
                        )));
                    }
                    Some(encode(&seal_record(&space.keys, id, data)?))
                }
                None => None,
            };
            records.push(Write { id: id.clone(), base: *base, deleted: data.is_none(), data });
        }
        let path = format!("/v1/spaces/{}/commit", space.keys.space());
        self.expect(Request::post(path).json(&Commit { records }))
    }

    /// The records changed since `space.seq`, opened, following the pages; `space.seq` moves on. A record that does
    /// not open stops the reading with `Tampered`, and `space.seq` stays where it was.
    pub fn pull(&mut self, space: &mut Space) -> Result<Vec<Change>, Error> {
        let mut out = Vec::new();
        let mut since = space.seq;
        loop {
            let path = format!("/v1/spaces/{}/changes?since={since}", space.keys.space());
            let page: Changes = self.expect(Request::get(path))?;
            if page.seq < since {
                return Err(Error::Tampered("the server went back in its sequence".into()));
            }
            for record in page.records {
                if record.version <= since || record.version > page.seq {
                    return Err(Error::Tampered("a record outside the page".into()));
                }
                let data = match (record.deleted, record.data) {
                    (true, None) => None,
                    (false, Some(text)) => {
                        let sealed = decode(&text).ok_or_else(|| Error::Tampered("record is not base64url".into()))?;
                        Some(open_record(&space.keys, &record.id, &sealed)?)
                    }
                    _ => return Err(Error::Tampered("a record both deleted and with data".into())),
                };
                out.push(Change { id: record.id, version: record.version, data });
            }
            if page.more && page.seq == since {
                return Err(Error::Tampered("a page that does not move on".into()));
            }
            since = page.seq;
            if !page.more {
                break;
            }
        }
        space.seq = since;
        Ok(out)
    }
}
