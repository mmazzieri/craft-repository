//! An in-memory server of the craft-repository protocol: the rules of `craft-repository-service` over a store in
//! memory. Tests of the protocol, of the client and of the apps use it; the conformance suite checks it like any
//! other server.
//!
//! Tokens are made by `add_account`, in place of the sign-in that each real server does in its own way.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use craft_repository_protocol::{self as protocol, Endpoint, Limits, Request, Response};
use craft_repository_service::{
    AccountId, Change, Failure, Outcome, Page, Scope, Service, Slot, SpaceInfo, Store, Stored, conflict, token_hash,
};

#[derive(Debug, Clone)]
struct Entry {
    version: u64,
    /// `None` for a tombstone.
    data: Option<Vec<u8>>,
    /// When a tombstone was made.
    deleted_at: i64,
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

/// A store in memory.
#[derive(Debug, Clone, Default)]
pub struct Memory {
    tokens: BTreeMap<String, AccountId>,
    accounts: BTreeMap<AccountId, Account>,
    /// Space ids ever made, by any account: never given again.
    taken: BTreeSet<String>,
    next_account: AccountId,
}

impl Memory {
    fn space(&mut self, account: AccountId, id: &str) -> Option<&mut Space> {
        self.accounts.get_mut(&account)?.spaces.get_mut(id)
    }

    /// Forgets the tombstones of a space written up to `seq`, as after the retention, and moves the horizon there.
    pub fn purge_space(&mut self, space: &str, seq: u64) {
        for account in self.accounts.values_mut() {
            if let Some(s) = account.spaces.get_mut(space) {
                let seq = seq.min(s.seq);
                s.records.retain(|_, e| e.data.is_some() || e.version > seq);
                s.horizon = s.horizon.max(seq);
            }
        }
    }
}

/// Records oldest first; within a commit, by id.
fn sorted(space: &Space) -> Vec<(&String, &Entry)> {
    let mut all: Vec<_> = space.records.iter().collect();
    all.sort_by(|a, b| a.1.version.cmp(&b.1.version).then_with(|| a.0.cmp(b.0)));
    all
}

fn slot_of<'a>(account: &'a mut Account, scope: Scope<'_>) -> Option<&'a mut Option<Slot>> {
    match scope {
        Scope::Account => Some(&mut account.keys),
        Scope::Space(id) => account.spaces.get_mut(id).map(|s| &mut s.keys),
    }
}

impl Store for Memory {
    fn add_account(&mut self) -> Result<AccountId, Failure> {
        self.next_account += 1;
        self.accounts.insert(self.next_account, Account::default());
        Ok(self.next_account)
    }

    fn add_token(&mut self, account: AccountId, hash: &str) -> Result<(), Failure> {
        self.tokens.insert(hash.to_owned(), account);
        Ok(())
    }

    fn account(&mut self, hash: &str) -> Result<Option<AccountId>, Failure> {
        Ok(self.tokens.get(hash).copied())
    }

    fn delete_account(&mut self, account: AccountId) -> Result<(), Failure> {
        if let Some(acc) = self.accounts.remove(&account) {
            self.taken.extend(acc.spaces.into_keys());
        }
        self.tokens.retain(|_, a| *a != account);
        Ok(())
    }

    fn keys(&mut self, account: AccountId, scope: Scope<'_>) -> Result<Option<Slot>, Failure> {
        let acc = self.accounts.get_mut(&account);
        Ok(acc.and_then(|a| slot_of(a, scope)).and_then(|s| s.clone()))
    }

    fn put_keys(
        &mut self,
        account: AccountId,
        scope: Scope<'_>,
        base: u64,
        data: &[u8],
    ) -> Result<Option<Result<u64, u64>>, Failure> {
        let Some(slot) = self.accounts.get_mut(&account).and_then(|a| slot_of(a, scope)) else {
            return Ok(None);
        };
        let present = slot.as_ref().map_or(0, |s| s.version);
        if base != present {
            return Ok(Some(Err(present)));
        }
        *slot = Some(Slot { version: present + 1, data: data.to_vec() });
        Ok(Some(Ok(present + 1)))
    }

    fn spaces(&mut self, account: AccountId) -> Result<Vec<protocol::Space>, Failure> {
        let Some(acc) = self.accounts.get(&account) else { return Ok(Vec::new()) };
        let spaces = acc.spaces.iter();
        Ok(spaces.map(|(id, s)| protocol::Space { id: id.clone(), app: s.app.clone(), seq: s.seq }).collect())
    }

    fn space(&mut self, account: AccountId, id: &str) -> Result<Option<SpaceInfo>, Failure> {
        let space = self.space(account, id);
        Ok(space.map(|s| SpaceInfo { app: s.app.clone(), seq: s.seq, horizon: s.horizon }))
    }

    fn create_space(&mut self, account: AccountId, id: &str, app: &str) -> Result<bool, Failure> {
        if self.taken.contains(id) {
            return Ok(false);
        }
        let Some(acc) = self.accounts.get_mut(&account) else { return Ok(false) };
        self.taken.insert(id.to_owned());
        let space = Space {
            app: app.to_owned(),
            seq: 0,
            horizon: 0,
            keys: None,
            records: BTreeMap::new(),
            blobs: BTreeMap::new(),
        };
        acc.spaces.insert(id.to_owned(), space);
        Ok(true)
    }

    fn delete_space(&mut self, account: AccountId, id: &str) -> Result<bool, Failure> {
        let acc = self.accounts.get_mut(&account);
        Ok(acc.and_then(|a| a.spaces.remove(id)).is_some())
    }

    fn changes(&mut self, account: AccountId, space: &str, since: u64, limit: u64) -> Result<Option<Page>, Failure> {
        let Some(space) = self.space(account, space) else { return Ok(None) };
        let newer: Vec<_> = sorted(space).into_iter().filter(|(_, e)| e.version > since).collect();
        let mut records = Vec::new();
        let mut last = since;
        for (id, entry) in &newer {
            if records.len() as u64 >= limit && entry.version != last {
                break;
            }
            last = entry.version;
            records.push(Stored { id: (*id).clone(), version: entry.version, data: entry.data.clone() });
        }
        let more = records.len() < newer.len();
        Ok(Some(Page { records, more, seq: space.seq, horizon: space.horizon }))
    }

    fn commit(
        &mut self,
        account: AccountId,
        space: &str,
        changes: &[Change],
        now: i64,
    ) -> Result<Option<Outcome>, Failure> {
        let Some(space) = self.space(account, space) else { return Ok(None) };
        let conflicts: Vec<_> = changes
            .iter()
            .filter_map(|c| conflict(c, space.records.get(&c.id).map(|e| (e.version, e.data.is_some()))))
            .collect();
        if !conflicts.is_empty() {
            return Ok(Some(Outcome::Conflicts(conflicts)));
        }
        space.seq += 1;
        let seq = space.seq;
        for change in changes {
            let entry = Entry { version: seq, data: change.data.clone(), deleted_at: now };
            space.records.insert(change.id.clone(), entry);
        }
        Ok(Some(Outcome::Written(seq)))
    }

    fn blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        Ok(self.space(account, space).and_then(|s| s.blobs.get(id).cloned()))
    }

    fn put_blob(&mut self, account: AccountId, space: &str, id: &str, data: &[u8]) -> Result<Option<bool>, Failure> {
        let Some(space) = self.space(account, space) else { return Ok(None) };
        Ok(Some(space.blobs.insert(id.to_owned(), data.to_vec()).is_some()))
    }

    fn delete_blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<bool, Failure> {
        Ok(self.space(account, space).and_then(|s| s.blobs.remove(id)).is_some())
    }

    fn blobs(&mut self, account: AccountId, space: &str) -> Result<Vec<String>, Failure> {
        Ok(self.space(account, space).map(|s| s.blobs.keys().cloned().collect()).unwrap_or_default())
    }

    fn purge(&mut self, before: i64) -> Result<u64, Failure> {
        let mut purged = 0;
        for space in self.accounts.values_mut().flat_map(|a| a.spaces.values_mut()) {
            let gone: Vec<_> = space
                .records
                .iter()
                .filter(|(_, e)| e.data.is_none() && e.deleted_at < before)
                .map(|(id, e)| (id.clone(), e.version))
                .collect();
            for (id, version) in gone {
                space.records.remove(&id);
                space.horizon = space.horizon.max(version);
                purged += 1;
            }
        }
        Ok(purged)
    }
}

/// The in-memory server.
pub struct Reference {
    service: Service<Memory>,
}

impl Default for Reference {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Reference {
    pub fn new(limits: Limits) -> Self {
        Self { service: Service::new(Memory::default(), limits) }
    }

    /// Makes an account and gives its token. Tokens here are not secret: this server lives in tests.
    pub fn add_account(&mut self) -> String {
        let store = self.service.store();
        let id = store.add_account().unwrap_or_default();
        let token = format!("token-{id}");
        // The memory store does not fail.
        let _ = store.add_token(id, &token_hash(&token));
        token
    }

    /// Forgets the tombstones of a space written up to `seq`, as a server does after its retention, and moves the
    /// horizon there. Unknown spaces are passed over.
    pub fn purge(&mut self, space: &str, seq: u64) {
        self.service.store().purge_space(space, seq);
    }
}

impl Endpoint for Reference {
    fn handle(&mut self, request: Request) -> Response {
        self.service.handle(request)
    }
}
