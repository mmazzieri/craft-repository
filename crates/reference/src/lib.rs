//! An in-memory server of the craft-repository protocol. It defines the behaviour that `docs/protocol.md`
//! describes and that the conformance suite checks; real servers keep the same rules in a database.
//!
//! Tokens are made by `add_account`, in place of the sign-in that each real server does in its own way.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use craft_repository_protocol::{
    self as protocol, Changes, Commit, Committed, Conflict, ErrorBody, Export, Info, Keys, KeysVersion, Limits, Method,
    PutKeys, Record, Request, Response, SpaceExport, SpaceList, Written, code,
};
use serde::Deserialize;

#[derive(Debug, Clone)]
struct Slot {
    version: u64,
    data: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Entry {
    version: u64,
    /// `None` for a tombstone.
    data: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct Space {
    app: String,
    seq: u64,
    horizon: u64,
    keys: Option<Slot>,
    records: BTreeMap<String, Entry>,
    blobs: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
struct Account {
    keys: Option<Slot>,
    spaces: BTreeMap<String, Space>,
}

#[derive(Debug, Clone)]
pub struct Reference {
    limits: Limits,
    retention_days: u32,
    tokens: BTreeMap<String, u64>,
    accounts: BTreeMap<u64, Account>,
    /// Space ids ever made, by any account: never given again.
    taken: BTreeSet<String>,
    next_account: u64,
}

impl Default for Reference {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

#[derive(Deserialize)]
struct NewSpace {
    id: String,
    app: String,
}

type Answer = Result<Response, Response>;

fn bad(message: &str) -> Response {
    Response::error(400, code::BAD_REQUEST, message)
}

fn too_large(message: &str) -> Response {
    Response::error(413, code::TOO_LARGE, message)
}

fn not_found() -> Response {
    Response::error(404, code::NOT_FOUND, "not found")
}

fn method_not_allowed() -> Response {
    Response::error(405, code::METHOD_NOT_ALLOWED, "method not allowed on this route")
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| bad(&format!("malformed body: {e}")))
}

fn keys_out(slot: &Slot) -> Keys {
    Keys { version: slot.version, data: protocol::encode(&slot.data) }
}

fn record_out(id: &str, entry: &Entry) -> Record {
    Record {
        id: id.to_owned(),
        version: entry.version,
        deleted: entry.data.is_none(),
        data: entry.data.as_deref().map(protocol::encode),
    }
}

/// `PUT` of key slots, with the check of `base`.
fn put_keys(slot: &mut Option<Slot>, body: &[u8], limits: &Limits) -> Answer {
    let put: PutKeys = parse(body)?;
    let data = protocol::decode(&put.data).ok_or_else(|| bad("key slots are not base64url"))?;
    if data.len() as u64 > limits.max_record_bytes {
        return Err(too_large("key slots over max_record_bytes"));
    }
    let present = slot.as_ref().map_or(0, |s| s.version);
    if put.base != present {
        let mut error = ErrorBody::new(code::CONFLICT, "the key slots changed");
        error.version = Some(present);
        return Err(Response::error_body(409, error));
    }
    let version = present + 1;
    *slot = Some(Slot { version, data });
    Ok(Response::json(200, &KeysVersion { version }))
}

impl Reference {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            retention_days: 30,
            tokens: BTreeMap::new(),
            accounts: BTreeMap::new(),
            taken: BTreeSet::new(),
            next_account: 1,
        }
    }

    /// Makes an account and gives its token. Tokens here are not secret: this server lives in tests.
    pub fn add_account(&mut self) -> String {
        let id = self.next_account;
        self.next_account += 1;
        self.accounts.insert(id, Account::default());
        let token = format!("token-{id}");
        self.tokens.insert(token.clone(), id);
        token
    }

    /// Forgets the tombstones of a space written up to `seq`, as a server does after its retention, and moves the
    /// horizon there. Unknown spaces are passed over.
    pub fn purge(&mut self, space: &str, seq: u64) {
        for account in self.accounts.values_mut() {
            if let Some(s) = account.spaces.get_mut(space) {
                let seq = seq.min(s.seq);
                s.records.retain(|_, e| e.data.is_some() || e.version > seq);
                s.horizon = s.horizon.max(seq);
            }
        }
    }

    fn info(&self) -> Info {
        Info {
            protocol: protocol::PROTOCOL,
            limits: self.limits,
            tombstone_retention_days: self.retention_days,
            features: Vec::new(),
        }
    }

    fn route(&mut self, request: &Request) -> Answer {
        let (path, query) = request.path.split_once('?').unwrap_or((request.path.as_str(), ""));
        let parts: Vec<&str> = path.split('/').collect();
        let method = request.method;
        if parts.first() != Some(&"") || parts.get(1) != Some(&"v1") {
            return Err(not_found());
        }
        let rest = parts.get(2..).unwrap_or_default();
        if rest == ["info"] {
            return match method {
                Method::Get => Ok(Response::json(200, &self.info())),
                _ => Err(method_not_allowed()),
            };
        }
        if !matches!(rest.first(), Some(&("keys" | "account" | "export" | "spaces"))) {
            return Err(not_found());
        }
        let account = request
            .token
            .as_ref()
            .and_then(|t| self.tokens.get(t))
            .copied()
            .ok_or_else(|| Response::error(401, code::UNAUTHORIZED, "no valid token"))?;
        let limits = self.limits;
        match rest {
            ["keys"] => {
                let acc = self.account(account)?;
                match method {
                    Method::Get => acc.keys.as_ref().map(|s| Response::json(200, &keys_out(s))).ok_or_else(not_found),
                    Method::Put => put_keys(&mut acc.keys, &request.body, &limits),
                    _ => Err(method_not_allowed()),
                }
            }
            ["account"] => match method {
                Method::Delete => {
                    if let Some(acc) = self.accounts.remove(&account) {
                        self.taken.extend(acc.spaces.into_keys());
                    }
                    self.tokens.retain(|_, a| *a != account);
                    Ok(Response::empty(204))
                }
                _ => Err(method_not_allowed()),
            },
            ["export"] => match method {
                Method::Get => Ok(Response::json(200, &self.export(account)?)),
                _ => Err(method_not_allowed()),
            },
            ["spaces"] => match method {
                Method::Get => {
                    let acc = self.account(account)?;
                    let spaces = acc
                        .spaces
                        .iter()
                        .map(|(id, s)| protocol::Space { id: id.clone(), app: s.app.clone(), seq: s.seq })
                        .collect();
                    Ok(Response::json(200, &SpaceList { spaces }))
                }
                Method::Post => self.new_space(account, &request.body),
                _ => Err(method_not_allowed()),
            },
            ["spaces", id] => match method {
                Method::Delete => {
                    let acc = self.account(account)?;
                    acc.spaces.remove(*id).ok_or_else(not_found)?;
                    self.taken.insert((*id).to_owned());
                    Ok(Response::empty(204))
                }
                _ => Err(method_not_allowed()),
            },
            ["spaces", id, "changes"] => match method {
                Method::Get => changes(self.space(account, id)?, query, &limits),
                _ => Err(method_not_allowed()),
            },
            ["spaces", id, "commit"] => match method {
                Method::Post => commit(self.space(account, id)?, &request.body, &limits),
                _ => Err(method_not_allowed()),
            },
            ["spaces", id, "keys"] => {
                let space = self.space(account, id)?;
                match method {
                    Method::Get => space.keys.as_ref().map(|s| Response::json(200, &keys_out(s))).ok_or_else(not_found),
                    Method::Put => put_keys(&mut space.keys, &request.body, &limits),
                    _ => Err(method_not_allowed()),
                }
            }
            ["spaces", id, "blobs", blob] => {
                let space = self.space(account, id)?;
                if !protocol::is_blob_id(blob) {
                    return Err(bad("a blob id is 64 lowercase hexadecimal digits"));
                }
                match method {
                    Method::Get => {
                        space.blobs.get(*blob).map(|b| Response::bytes(200, b.clone())).ok_or_else(not_found)
                    }
                    Method::Put => {
                        if request.body.len() as u64 > limits.max_blob_bytes {
                            return Err(too_large("blob over max_blob_bytes"));
                        }
                        if protocol::blob_id(&request.body) != *blob {
                            return Err(bad("the SHA-256 of the bytes is not the blob id"));
                        }
                        let status = if space.blobs.contains_key(*blob) { 200 } else { 201 };
                        space.blobs.insert((*blob).to_owned(), request.body.clone());
                        Ok(Response::empty(status))
                    }
                    Method::Delete => {
                        space.blobs.remove(*blob).ok_or_else(not_found)?;
                        Ok(Response::empty(204))
                    }
                    Method::Post => Err(method_not_allowed()),
                }
            }
            _ => Err(not_found()),
        }
    }

    fn account(&mut self, account: u64) -> Result<&mut Account, Response> {
        self.accounts.get_mut(&account).ok_or_else(|| Response::error(401, code::UNAUTHORIZED, "no valid token"))
    }

    /// A space of this account; a space of another account is not found, like one that does not exist.
    fn space(&mut self, account: u64, id: &str) -> Result<&mut Space, Response> {
        if !protocol::is_space_id(id) {
            return Err(bad("a space id is 32 lowercase hexadecimal digits"));
        }
        self.account(account)?.spaces.get_mut(id).ok_or_else(not_found)
    }

    fn new_space(&mut self, account: u64, body: &[u8]) -> Answer {
        let new: NewSpace = parse(body)?;
        if !protocol::is_space_id(&new.id) {
            return Err(bad("a space id is 32 lowercase hexadecimal digits"));
        }
        if !protocol::is_app(&new.app) {
            return Err(bad("an app name is 1 to 32 of a-z, 0-9 and -, starting with a letter"));
        }
        if self.taken.contains(&new.id) || self.accounts.values().any(|a| a.spaces.contains_key(&new.id)) {
            return Err(Response::error(409, code::CONFLICT, "this space id is taken"));
        }
        let space = Space {
            app: new.app.clone(),
            seq: 0,
            horizon: 0,
            keys: None,
            records: BTreeMap::new(),
            blobs: BTreeMap::new(),
        };
        self.account(account)?.spaces.insert(new.id.clone(), space);
        Ok(Response::json(201, &protocol::Space { id: new.id, app: new.app, seq: 0 }))
    }

    fn export(&mut self, account: u64) -> Result<Export, Response> {
        let acc = self.account(account)?;
        let spaces = acc
            .spaces
            .iter()
            .map(|(id, s)| SpaceExport {
                id: id.clone(),
                app: s.app.clone(),
                seq: s.seq,
                keys: s.keys.as_ref().map(keys_out),
                records: sorted(s).into_iter().map(|(id, e)| record_out(id, e)).collect(),
                blobs: s.blobs.keys().cloned().collect(),
            })
            .collect();
        Ok(Export { protocol: protocol::PROTOCOL, keys: acc.keys.as_ref().map(keys_out), spaces })
    }
}

/// Records oldest first; within a commit, by id.
fn sorted(space: &Space) -> Vec<(&String, &Entry)> {
    let mut all: Vec<_> = space.records.iter().collect();
    all.sort_by(|a, b| a.1.version.cmp(&b.1.version).then_with(|| a.0.cmp(b.0)));
    all
}

fn query_u64(query: &str, key: &str) -> Result<Option<u64>, Response> {
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return v.parse().map(Some).map_err(|_| bad(&format!("{key} is not a whole number")));
        }
    }
    Ok(None)
}

fn changes(space: &Space, query: &str, limits: &Limits) -> Answer {
    let since = query_u64(query, "since")?.unwrap_or(0);
    let limit = query_u64(query, "limit")?.unwrap_or(limits.max_page_records).clamp(1, limits.max_page_records);
    if since > 0 && since < space.horizon {
        let mut error = ErrorBody::new(code::HISTORY_GONE, "changes from before the horizon are gone");
        error.horizon = Some(space.horizon);
        return Err(Response::error_body(410, error));
    }
    let newer: Vec<_> = sorted(space).into_iter().filter(|(_, e)| e.version > since).collect();
    let mut records = Vec::new();
    let mut last = since;
    for (id, entry) in &newer {
        if records.len() as u64 >= limit && entry.version != last {
            break;
        }
        last = entry.version;
        records.push(record_out(id, entry));
    }
    let more = records.len() < newer.len();
    let seq = if more { last } else { space.seq };
    Ok(Response::json(200, &Changes { records, seq, more }))
}

fn commit(space: &mut Space, body: &[u8], limits: &Limits) -> Answer {
    if body.len() as u64 > limits.max_commit_bytes.saturating_mul(2).saturating_add(1 << 20) {
        return Err(too_large("commit over max_commit_bytes"));
    }
    let commit: Commit = parse(body)?;
    if commit.records.is_empty() {
        return Err(bad("a commit has at least one record"));
    }
    if commit.records.len() as u64 > limits.max_commit_records {
        return Err(too_large("commit over max_commit_records"));
    }
    let mut ids = BTreeSet::new();
    let mut total = 0u64;
    let mut writes = Vec::with_capacity(commit.records.len());
    for write in &commit.records {
        if !protocol::is_record_id(&write.id) {
            return Err(bad("a record id is 64 lowercase hexadecimal digits"));
        }
        if !ids.insert(write.id.as_str()) {
            return Err(bad("a record appears twice in the commit"));
        }
        let data = match (&write.data, write.deleted) {
            (Some(text), false) => {
                let data = protocol::decode(text).ok_or_else(|| bad("record data is not base64url"))?;
                if data.len() as u64 > limits.max_record_bytes {
                    return Err(too_large("record over max_record_bytes"));
                }
                total += data.len() as u64;
                Some(data)
            }
            (None, true) => None,
            _ => return Err(bad("a record has data or is deleted, not both and not neither")),
        };
        writes.push((write, data));
    }
    if total > limits.max_commit_bytes {
        return Err(too_large("commit over max_commit_bytes"));
    }
    let conflicts: Vec<Conflict> = writes
        .iter()
        .filter_map(|(write, data)| {
            let present = space.records.get(&write.id);
            let version = present.map_or(0, |e| e.version);
            let live = present.is_some_and(|e| e.data.is_some());
            let fits = write.base == version && (data.is_some() || live);
            (!fits).then(|| Conflict { id: write.id.clone(), version, deleted: present.is_some() && !live })
        })
        .collect();
    if !conflicts.is_empty() {
        let mut error = ErrorBody::new(code::CONFLICT, "records changed since their base");
        error.conflicts = conflicts;
        return Err(Response::error_body(409, error));
    }
    space.seq += 1;
    let seq = space.seq;
    let mut written = Vec::with_capacity(writes.len());
    for (write, data) in writes {
        space.records.insert(write.id.clone(), Entry { version: seq, data });
        written.push(Written { id: write.id.clone(), version: seq });
    }
    Ok(Response::json(200, &Committed { seq, records: written }))
}

impl protocol::Endpoint for Reference {
    fn handle(&mut self, request: Request) -> Response {
        match self.route(&request) {
            Ok(response) | Err(response) => response,
        }
    }
}
