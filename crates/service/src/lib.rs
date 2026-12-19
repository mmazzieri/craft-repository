//! The rules of the craft-repository protocol (`docs/protocol.md`) over a `Store`: routes, checks of ids, bodies and
//! limits, and the answers. A store keeps bytes and does each operation as one transaction; it never decides what a
//! request may do. The reference server keeps a store in memory, the real server one in SQLite or PostgreSQL, so they
//! answer alike by construction and the conformance suite checks the stores.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use craft_repository_protocol::{
    self as protocol, Changes, Commit, Committed, Conflict, ErrorBody, Export, Info, Keys, KeysVersion, Limits, Method,
    PutKeys, Record, Request, Response, SpaceExport, SpaceList, Written, code,
};
use serde::Deserialize;

pub type AccountId = i64;

/// A store could not do what was asked: the database is down, full or broken. Never because of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure(pub String);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Failure {}

/// Key slots, with their version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub version: u64,
    pub data: Vec<u8>,
}

/// Whose key slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    Account,
    Space(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceInfo {
    pub app: String,
    pub seq: u64,
    pub horizon: u64,
}

/// A record as a store keeps it; `data` is `None` for a tombstone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub id: String,
    pub version: u64,
    pub data: Option<Vec<u8>>,
}

/// One answer of `changes`, read in one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// Records whose version is above `since`, by version and then id. At most `limit`, except that every record of
    /// the last version given is there: a page never splits a commit.
    pub records: Vec<Stored>,
    /// Whether records above the last one given remain.
    pub more: bool,
    /// The last sequence of the space.
    pub seq: u64,
    pub horizon: u64,
}

/// A write of a commit, checked: `data` is `None` for a deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub id: String,
    pub base: u64,
    pub data: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every record was written with this sequence.
    Written(u64),
    /// Nothing was written.
    Conflicts(Vec<Conflict>),
}

/// The state of a record a commit wants to write: its version and whether it is live, or `None` if the store has no
/// row for it.
pub type Present = Option<(u64, bool)>;

/// The conflict of a write with the present state of its record, if any. Stores call it inside the transaction of
/// the commit, for every write, and write nothing if any write conflicts.
pub fn conflict(change: &Change, present: Present) -> Option<Conflict> {
    let version = present.map_or(0, |(v, _)| v);
    let live = present.is_some_and(|(_, live)| live);
    let fits = change.base == version && (change.data.is_some() || live);
    (!fits).then(|| Conflict { id: change.id.clone(), version, deleted: present.is_some() && !live })
}

/// What a server keeps. Each method is one transaction. Ids and sizes are already checked when a method is called;
/// a space of another account is treated like one that does not exist.
pub trait Store {
    fn add_account(&mut self) -> Result<AccountId, Failure>;
    /// Adds a token, known by its SHA-256 in hexadecimal: stores never keep a token itself.
    fn add_token(&mut self, account: AccountId, hash: &str) -> Result<(), Failure>;
    fn account(&mut self, hash: &str) -> Result<Option<AccountId>, Failure>;
    /// Deletes the account with its tokens, spaces, records, keys and blobs; its space ids stay taken.
    fn delete_account(&mut self, account: AccountId) -> Result<(), Failure>;

    fn keys(&mut self, account: AccountId, scope: Scope<'_>) -> Result<Option<Slot>, Failure>;
    /// Replaces the key slots if `base` is their present version (0 when there are none) and gives the new version;
    /// otherwise gives the present version as the error. `None` if the space does not exist.
    fn put_keys(
        &mut self,
        account: AccountId,
        scope: Scope<'_>,
        base: u64,
        data: &[u8],
    ) -> Result<Option<Result<u64, u64>>, Failure>;

    fn spaces(&mut self, account: AccountId) -> Result<Vec<protocol::Space>, Failure>;
    fn space(&mut self, account: AccountId, id: &str) -> Result<Option<SpaceInfo>, Failure>;
    /// Makes a space, or gives `false` if its id is in use or was used before, by any account.
    fn create_space(&mut self, account: AccountId, id: &str, app: &str) -> Result<bool, Failure>;
    /// Deletes a space with its records, keys and blobs; its id stays taken. `false` if there was none.
    fn delete_space(&mut self, account: AccountId, id: &str) -> Result<bool, Failure>;

    fn changes(&mut self, account: AccountId, space: &str, since: u64, limit: u64) -> Result<Option<Page>, Failure>;
    /// Checks every change with `conflict` and, if none conflicts, writes them all with the next sequence of the
    /// space; a deletion keeps a tombstone made at `now` (seconds since 1970). `None` if the space does not exist.
    fn commit(
        &mut self,
        account: AccountId,
        space: &str,
        changes: &[Change],
        now: i64,
    ) -> Result<Option<Outcome>, Failure>;

    fn blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<Option<Vec<u8>>, Failure>;
    /// Keeps a blob and says whether it was there already. `None` if the space does not exist.
    fn put_blob(&mut self, account: AccountId, space: &str, id: &str, data: &[u8]) -> Result<Option<bool>, Failure>;
    fn delete_blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<bool, Failure>;
    fn blobs(&mut self, account: AccountId, space: &str) -> Result<Vec<String>, Failure>;

    /// Forgets the tombstones made before `before` and moves the horizon of their spaces to the highest version
    /// forgotten. Gives how many were forgotten.
    fn purge(&mut self, before: i64) -> Result<u64, Failure>;
}

/// Seconds since 1970, by the clock of this computer.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A server of the protocol over a store.
pub struct Service<S> {
    store: S,
    limits: Limits,
    retention_days: u32,
    clock: fn() -> i64,
    on_failure: fn(&Failure),
}

#[derive(Deserialize)]
struct NewSpace {
    id: String,
    app: String,
}

/// Why a request was not answered with success: an answer for the client, or a failure of the store.
enum Rejection {
    Answer(Response),
    Failure(Failure),
}

impl From<Response> for Rejection {
    fn from(response: Response) -> Self {
        Self::Answer(response)
    }
}

impl From<Failure> for Rejection {
    fn from(failure: Failure) -> Self {
        Self::Failure(failure)
    }
}

type Answer = Result<Response, Rejection>;

fn bad(message: &str) -> Rejection {
    Rejection::Answer(Response::error(400, code::BAD_REQUEST, message))
}

fn too_large(message: &str) -> Rejection {
    Rejection::Answer(Response::error(413, code::TOO_LARGE, message))
}

fn not_found() -> Rejection {
    Rejection::Answer(Response::error(404, code::NOT_FOUND, "not found"))
}

fn method_not_allowed() -> Rejection {
    Rejection::Answer(Response::error(405, code::METHOD_NOT_ALLOWED, "method not allowed on this route"))
}

fn unauthorized() -> Rejection {
    Rejection::Answer(Response::error(401, code::UNAUTHORIZED, "no valid token"))
}

/// What the client sees of a failure of the store: not its text, which may name the database.
fn unavailable() -> Response {
    Response::error(503, code::UNAVAILABLE, "the server cannot answer now; try again later")
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, Rejection> {
    serde_json::from_slice(body).map_err(|e| bad(&format!("malformed body: {e}")))
}

fn keys_out(slot: &Slot) -> Keys {
    Keys { version: slot.version, data: protocol::encode(&slot.data) }
}

fn record_out(stored: &Stored) -> Record {
    Record {
        id: stored.id.clone(),
        version: stored.version,
        deleted: stored.data.is_none(),
        data: stored.data.as_deref().map(protocol::encode),
    }
}

fn query_u64(query: &str, key: &str) -> Result<Option<u64>, Rejection> {
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return v.parse().map(Some).map_err(|_| bad(&format!("{key} is not a whole number")));
        }
    }
    Ok(None)
}

fn check_space_id(id: &str) -> Result<(), Rejection> {
    if protocol::is_space_id(id) { Ok(()) } else { Err(bad("a space id is 32 lowercase hexadecimal digits")) }
}

/// The hash under which a store knows a token.
pub fn token_hash(token: &str) -> String {
    protocol::blob_id(token.as_bytes())
}

impl<S: Store> Service<S> {
    pub fn new(store: S, limits: Limits) -> Self {
        Self { store, limits, retention_days: 30, clock: now, on_failure: |_| {} }
    }

    /// The clock used for tombstones, for tests.
    pub fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self
    }

    /// Called with every failure of the store, which the client sees only as `unavailable`: for the log.
    pub fn on_failure(mut self, report: fn(&Failure)) -> Self {
        self.on_failure = report;
        self
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    pub fn retention_days(&self) -> u32 {
        self.retention_days
    }

    pub fn store(&mut self) -> &mut S {
        &mut self.store
    }

    pub fn into_store(self) -> S {
        self.store
    }

    /// Forgets the tombstones older than the retention announced in `/v1/info`.
    pub fn purge(&mut self) -> Result<u64, Failure> {
        let before = (self.clock)().saturating_sub(i64::from(self.retention_days) * 86_400);
        self.store.purge(before)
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
        let token = request.token.as_deref().ok_or_else(unauthorized)?;
        let account = self.store.account(&token_hash(token))?.ok_or_else(unauthorized)?;
        match rest {
            ["keys"] => self.keys(account, Scope::Account, method, &request.body),
            ["account"] => match method {
                Method::Delete => {
                    self.store.delete_account(account)?;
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
                    let spaces = self.store.spaces(account)?;
                    Ok(Response::json(200, &SpaceList { spaces }))
                }
                Method::Post => self.new_space(account, &request.body),
                _ => Err(method_not_allowed()),
            },
            ["spaces", id] => {
                check_space_id(id)?;
                match method {
                    Method::Delete => {
                        if self.store.delete_space(account, id)? {
                            Ok(Response::empty(204))
                        } else {
                            Err(not_found())
                        }
                    }
                    _ => Err(method_not_allowed()),
                }
            }
            ["spaces", id, "changes"] => {
                check_space_id(id)?;
                match method {
                    Method::Get => self.changes(account, id, query),
                    _ => Err(method_not_allowed()),
                }
            }
            ["spaces", id, "commit"] => {
                check_space_id(id)?;
                match method {
                    Method::Post => self.commit(account, id, &request.body),
                    _ => Err(method_not_allowed()),
                }
            }
            ["spaces", id, "keys"] => {
                check_space_id(id)?;
                self.existing(account, id)?;
                self.keys(account, Scope::Space(id), method, &request.body)
            }
            ["spaces", id, "blobs", blob] => {
                check_space_id(id)?;
                self.existing(account, id)?;
                if !protocol::is_blob_id(blob) {
                    return Err(bad("a blob id is 64 lowercase hexadecimal digits"));
                }
                self.blob(account, id, blob, method, &request.body)
            }
            _ => Err(not_found()),
        }
    }

    /// A space of this account; a space of another account is not found, like one that does not exist.
    fn existing(&mut self, account: AccountId, id: &str) -> Result<SpaceInfo, Rejection> {
        self.store.space(account, id)?.ok_or_else(not_found)
    }

    fn keys(&mut self, account: AccountId, scope: Scope<'_>, method: Method, body: &[u8]) -> Answer {
        match method {
            Method::Get => {
                let slot = self.store.keys(account, scope)?;
                slot.map(|s| Response::json(200, &keys_out(&s))).ok_or_else(not_found)
            }
            Method::Put => {
                let put: PutKeys = parse(body)?;
                let data = protocol::decode(&put.data).ok_or_else(|| bad("key slots are not base64url"))?;
                if data.len() as u64 > self.limits.max_record_bytes {
                    return Err(too_large("key slots over max_record_bytes"));
                }
                match self.store.put_keys(account, scope, put.base, &data)? {
                    None => Err(not_found()),
                    Some(Ok(version)) => Ok(Response::json(200, &KeysVersion { version })),
                    Some(Err(present)) => {
                        let mut error = ErrorBody::new(code::CONFLICT, "the key slots changed");
                        error.version = Some(present);
                        Err(Response::error_body(409, error).into())
                    }
                }
            }
            _ => Err(method_not_allowed()),
        }
    }

    fn blob(&mut self, account: AccountId, space: &str, blob: &str, method: Method, body: &[u8]) -> Answer {
        match method {
            Method::Get => {
                let bytes = self.store.blob(account, space, blob)?;
                bytes.map(|b| Response::bytes(200, b)).ok_or_else(not_found)
            }
            Method::Put => {
                if body.len() as u64 > self.limits.max_blob_bytes {
                    return Err(too_large("blob over max_blob_bytes"));
                }
                if protocol::blob_id(body) != blob {
                    return Err(bad("the SHA-256 of the bytes is not the blob id"));
                }
                match self.store.put_blob(account, space, blob, body)? {
                    None => Err(not_found()),
                    Some(existed) => Ok(Response::empty(if existed { 200 } else { 201 })),
                }
            }
            Method::Delete => {
                if self.store.delete_blob(account, space, blob)? {
                    Ok(Response::empty(204))
                } else {
                    Err(not_found())
                }
            }
            Method::Post => Err(method_not_allowed()),
        }
    }

    fn new_space(&mut self, account: AccountId, body: &[u8]) -> Answer {
        let new: NewSpace = parse(body)?;
        check_space_id(&new.id)?;
        if !protocol::is_app(&new.app) {
            return Err(bad("an app name is 1 to 32 of a-z, 0-9 and -, starting with a letter"));
        }
        if !self.store.create_space(account, &new.id, &new.app)? {
            return Err(Response::error(409, code::CONFLICT, "this space id is taken").into());
        }
        Ok(Response::json(201, &protocol::Space { id: new.id, app: new.app, seq: 0 }))
    }

    fn changes(&mut self, account: AccountId, space: &str, query: &str) -> Answer {
        let since = query_u64(query, "since")?.unwrap_or(0);
        let cap = self.limits.max_page_records;
        let limit = query_u64(query, "limit")?.unwrap_or(cap).clamp(1, cap);
        let page = self.store.changes(account, space, since, limit)?.ok_or_else(not_found)?;
        if since > 0 && since < page.horizon {
            let mut error = ErrorBody::new(code::HISTORY_GONE, "changes from before the horizon are gone");
            error.horizon = Some(page.horizon);
            return Err(Response::error_body(410, error).into());
        }
        let last = page.records.last().map_or(since, |r| r.version);
        let seq = if page.more { last } else { page.seq };
        let records = page.records.iter().map(record_out).collect();
        Ok(Response::json(200, &Changes { records, seq, more: page.more }))
    }

    fn commit(&mut self, account: AccountId, space: &str, body: &[u8]) -> Answer {
        let limits = self.limits;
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
        let mut changes = Vec::with_capacity(commit.records.len());
        for write in commit.records {
            if !protocol::is_record_id(&write.id) {
                return Err(bad("a record id is 64 lowercase hexadecimal digits"));
            }
            if !ids.insert(write.id.clone()) {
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
            changes.push(Change { id: write.id, base: write.base, data });
        }
        if total > limits.max_commit_bytes {
            return Err(too_large("commit over max_commit_bytes"));
        }
        let now = (self.clock)();
        match self.store.commit(account, space, &changes, now)? {
            None => Err(not_found()),
            Some(Outcome::Written(seq)) => {
                let records = changes.into_iter().map(|c| Written { id: c.id, version: seq }).collect();
                Ok(Response::json(200, &Committed { seq, records }))
            }
            Some(Outcome::Conflicts(conflicts)) => {
                let mut error = ErrorBody::new(code::CONFLICT, "records changed since their base");
                error.conflicts = conflicts;
                Err(Response::error_body(409, error).into())
            }
        }
    }

    fn export(&mut self, account: AccountId) -> Result<Export, Rejection> {
        let keys = self.store.keys(account, Scope::Account)?;
        let mut spaces = Vec::new();
        for space in self.store.spaces(account)? {
            // A space deleted while the export is made is left out.
            let Some(page) = self.store.changes(account, &space.id, 0, u64::MAX)? else {
                continue;
            };
            let keys = self.store.keys(account, Scope::Space(&space.id))?;
            let blobs = self.store.blobs(account, &space.id)?;
            spaces.push(SpaceExport {
                id: space.id,
                app: space.app,
                seq: page.seq,
                keys: keys.as_ref().map(keys_out),
                records: page.records.iter().map(record_out).collect(),
                blobs,
            });
        }
        Ok(Export { protocol: protocol::PROTOCOL, keys: keys.as_ref().map(keys_out), spaces })
    }
}

impl<S: Store> protocol::Endpoint for Service<S> {
    fn handle(&mut self, request: Request) -> Response {
        match self.route(&request) {
            Ok(response) | Err(Rejection::Answer(response)) => response,
            Err(Rejection::Failure(failure)) => {
                (self.on_failure)(&failure);
                unavailable()
            }
        }
    }
}

impl<T: Store + ?Sized> Store for Box<T> {
    fn add_account(&mut self) -> Result<AccountId, Failure> {
        (**self).add_account()
    }
    fn add_token(&mut self, account: AccountId, hash: &str) -> Result<(), Failure> {
        (**self).add_token(account, hash)
    }
    fn account(&mut self, hash: &str) -> Result<Option<AccountId>, Failure> {
        (**self).account(hash)
    }
    fn delete_account(&mut self, account: AccountId) -> Result<(), Failure> {
        (**self).delete_account(account)
    }
    fn keys(&mut self, account: AccountId, scope: Scope<'_>) -> Result<Option<Slot>, Failure> {
        (**self).keys(account, scope)
    }
    fn put_keys(
        &mut self,
        account: AccountId,
        scope: Scope<'_>,
        base: u64,
        data: &[u8],
    ) -> Result<Option<Result<u64, u64>>, Failure> {
        (**self).put_keys(account, scope, base, data)
    }
    fn spaces(&mut self, account: AccountId) -> Result<Vec<protocol::Space>, Failure> {
        (**self).spaces(account)
    }
    fn space(&mut self, account: AccountId, id: &str) -> Result<Option<SpaceInfo>, Failure> {
        (**self).space(account, id)
    }
    fn create_space(&mut self, account: AccountId, id: &str, app: &str) -> Result<bool, Failure> {
        (**self).create_space(account, id, app)
    }
    fn delete_space(&mut self, account: AccountId, id: &str) -> Result<bool, Failure> {
        (**self).delete_space(account, id)
    }
    fn changes(&mut self, account: AccountId, space: &str, since: u64, limit: u64) -> Result<Option<Page>, Failure> {
        (**self).changes(account, space, since, limit)
    }
    fn commit(
        &mut self,
        account: AccountId,
        space: &str,
        changes: &[Change],
        now: i64,
    ) -> Result<Option<Outcome>, Failure> {
        (**self).commit(account, space, changes, now)
    }
    fn blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        (**self).blob(account, space, id)
    }
    fn put_blob(&mut self, account: AccountId, space: &str, id: &str, data: &[u8]) -> Result<Option<bool>, Failure> {
        (**self).put_blob(account, space, id, data)
    }
    fn delete_blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<bool, Failure> {
        (**self).delete_blob(account, space, id)
    }
    fn blobs(&mut self, account: AccountId, space: &str) -> Result<Vec<String>, Failure> {
        (**self).blobs(account, space)
    }
    fn purge(&mut self, before: i64) -> Result<u64, Failure> {
        (**self).purge(before)
    }
}
