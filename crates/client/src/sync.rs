//! Keeping a device in step with a space: a queue of local changes, and a round that reads what changed on the
//! server, lets the app settle the records changed on both sides, and sends the queue.
//!
//! Every commit also writes the **state record**: sealed by the device, it holds a digest of every record of the
//! space as it will be after the commit. Since each commit rewrites it from its present version, two devices cannot
//! commit from different views: one of them gets a conflict and reads first. A device that has read up to the end
//! compares the digest with what it has, so a server that leaves a record out, or gives an older version of one, is
//! caught.

use std::collections::BTreeMap;

use craft_repository_protocol::{decode, encode, is_record_id};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::session::{Session, Space};
use crate::{Error, SpaceKeys};
use craft_repository_protocol::Endpoint;

const STATE_FORMAT: u32 = 1;
/// Rounds of read and send before giving up, when other devices keep writing in between.
const ROUNDS: usize = 8;

/// The app's own copy of the records: what the sync round tells it.
pub trait Replica {
    /// A record changed on the server, and not here: take it. `None` is a deletion.
    fn apply(&mut self, id: &str, data: Option<&[u8]>) -> Result<(), Error>;
    /// A record changed both here and on the server. The app decides by its own rule; with `Merged`, the app has
    /// already put the merged value in its copy.
    fn resolve(&mut self, id: &str, mine: Option<&[u8]>, theirs: Option<&[u8]>) -> Result<Resolution, Error>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Keep the local change, and send it over the server's.
    Mine,
    /// Drop the local change and take the server's (the round calls `apply`).
    Theirs,
    /// Send this instead (`None` deletes).
    Merged(Option<Vec<u8>>),
}

/// What a device keeps between rounds, next to its own data: where it read up to, what the server holds as far as
/// it knows, and the changes not sent yet. The app saves it with its data, in the same transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub seq: u64,
    /// Version on the server of each record known, tombstones included.
    versions: BTreeMap<String, u64>,
    /// Digest of the data of each live record on the server.
    hashes: BTreeMap<String, String>,
    /// Changes not sent: base64url data, or `None` to delete.
    outbox: BTreeMap<String, Option<String>>,
    /// The generation of the last state record seen: it only grows.
    generation: u64,
}

/// What a round did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub received: usize,
    pub sent: usize,
    pub resolved: usize,
}

#[derive(Serialize, Deserialize)]
struct StateRecord {
    format: u32,
    generation: u64,
    records: u64,
    digest: String,
}

fn hash(data: &[u8]) -> String {
    craft_repository_protocol::hex(&Sha256::new().chain_update(b"craft-repository data").chain_update(data).finalize())
}

fn digest(hashes: &BTreeMap<String, String>) -> String {
    let mut h = Sha256::new().chain_update(b"craft-repository state");
    for (id, data) in hashes {
        h.update(id.as_bytes());
        h.update(data.as_bytes());
    }
    craft_repository_protocol::hex(&h.finalize())
}

fn state_id(keys: &SpaceKeys) -> Result<String, Error> {
    keys.record_id(b"\0craft-repository state")
}

impl SyncState {
    /// A local change to send at the next round. Ids are those of `SpaceKeys`: random, or `record_id` of the app's own.
    pub fn stage(&mut self, id: &str, data: Option<&[u8]>) -> Result<(), Error> {
        if !is_record_id(id) {
            return Err(Error::Refused("a record id is 64 lowercase hexadecimal digits".into()));
        }
        self.outbox.insert(id.to_owned(), data.map(encode));
        Ok(())
    }

    /// Changes not sent yet.
    pub fn pending(&self) -> usize {
        self.outbox.len()
    }

    fn pending_data(&self, id: &str) -> Result<Option<Vec<u8>>, Error> {
        match self.outbox.get(id) {
            Some(Some(text)) => decode(text).map(Some).ok_or_else(|| Error::Refused("bad queued data".into())),
            _ => Ok(None),
        }
    }

    fn known(&mut self, id: &str, version: u64, data: Option<&[u8]>) {
        self.versions.insert(id.to_owned(), version);
        match data {
            Some(data) => self.hashes.insert(id.to_owned(), hash(data)),
            None => self.hashes.remove(id),
        };
    }
}

/// One round: read everything new, check it against the state record, settle conflicts, send the queue.
pub fn sync<E: Endpoint>(
    session: &mut Session<E>,
    space: &mut Space,
    state: &mut SyncState,
    replica: &mut dyn Replica,
) -> Result<Report, Error> {
    let mut report = Report::default();
    let state_id = state_id(&space.keys)?;
    let max_records = usize::try_from(session.info()?.limits.max_commit_records).unwrap_or(usize::MAX).max(2);
    for _ in 0..ROUNDS {
        receive(session, space, state, replica, &state_id, &mut report)?;
        if state.outbox.is_empty() {
            return Ok(report);
        }
        // Deleting what the server never had is nothing to send.
        let never_sent: Vec<String> = state
            .outbox
            .iter()
            .filter(|(id, data)| data.is_none() && !state.hashes.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in never_sent {
            state.outbox.remove(&id);
        }
        match send(session, space, state, &state_id, max_records - 1, &mut report) {
            Ok(()) if state.outbox.is_empty() => return Ok(report),
            Ok(()) | Err(Error::Conflict(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(Error::Refused("other devices kept writing: try again later".into()))
}

fn receive<E: Endpoint>(
    session: &mut Session<E>,
    space: &mut Space,
    state: &mut SyncState,
    replica: &mut dyn Replica,
    state_id: &str,
    report: &mut Report,
) -> Result<(), Error> {
    space.seq = state.seq;
    let changes = session.pull(space)?;
    // First check what came against the state record, then give it to the app: nothing unverified reaches it.
    let mut claimed: Option<StateRecord> = None;
    let mut after = state.hashes.clone();
    for change in &changes {
        let data = change.data.as_deref().map(Vec::as_slice);
        if change.id == state_id {
            let bytes = data.ok_or_else(|| Error::Tampered("the state record was deleted".into()))?;
            let record: StateRecord =
                serde_json::from_slice(bytes).map_err(|e| Error::Tampered(format!("state record: {e}")))?;
            if record.format != STATE_FORMAT {
                return Err(Error::Refused(format!("a state record of format {}: update the app", record.format)));
            }
            claimed = Some(record);
            continue;
        }
        match data {
            Some(data) => after.insert(change.id.clone(), hash(data)),
            None => after.remove(&change.id),
        };
    }
    if let Some(record) = &claimed {
        if record.generation < state.generation {
            return Err(Error::Tampered("the state record went back".into()));
        }
        let records = u64::try_from(after.len()).unwrap_or(u64::MAX);
        if record.digest != digest(&after) || record.records != records {
            return Err(Error::Tampered(format!(
                "the server's records do not match the state the last device wrote ({records} here, {} there)",
                record.records
            )));
        }
    }
    for change in &changes {
        let data = change.data.as_deref().map(Vec::as_slice);
        if change.id == state_id {
            state.versions.insert(change.id.clone(), change.version);
            continue;
        }
        report.received += 1;
        if state.outbox.contains_key(&change.id) {
            let mine = state.pending_data(&change.id)?;
            let resolution = replica.resolve(&change.id, mine.as_deref(), data)?;
            report.resolved += 1;
            match resolution {
                Resolution::Mine => {}
                Resolution::Theirs => {
                    state.outbox.remove(&change.id);
                    replica.apply(&change.id, data)?;
                }
                Resolution::Merged(merged) => {
                    state.outbox.insert(change.id.clone(), merged.as_deref().map(encode));
                }
            }
        } else {
            replica.apply(&change.id, data)?;
        }
        state.known(&change.id, change.version, data);
    }
    if let Some(record) = claimed {
        state.generation = record.generation;
    }
    state.seq = space.seq;
    Ok(())
}

fn send<E: Endpoint>(
    session: &mut Session<E>,
    space: &mut Space,
    state: &mut SyncState,
    state_id: &str,
    batch: usize,
    report: &mut Report,
) -> Result<(), Error> {
    let ids: Vec<String> = state.outbox.keys().take(batch).cloned().collect();
    let mut after = state.hashes.clone();
    let mut writes = Vec::with_capacity(ids.len() + 1);
    let mut datas = Vec::with_capacity(ids.len());
    for id in &ids {
        let data = state.pending_data(id)?;
        match &data {
            Some(d) => after.insert(id.clone(), hash(d)),
            None => after.remove(id),
        };
        datas.push(data);
    }
    let record = StateRecord {
        format: STATE_FORMAT,
        generation: state.generation + 1,
        records: u64::try_from(after.len()).unwrap_or(u64::MAX),
        digest: digest(&after),
    };
    let record = serde_json::to_vec(&record).map_err(|e| Error::Refused(e.to_string()))?;
    for (id, data) in ids.iter().zip(&datas) {
        writes.push((id.clone(), state.versions.get(id).copied().unwrap_or(0), data.as_deref()));
    }
    writes.push((state_id.to_owned(), state.versions.get(state_id).copied().unwrap_or(0), Some(record.as_slice())));
    let committed = session.commit(space, &writes)?;
    for (id, data) in ids.iter().zip(&datas) {
        state.known(id, committed.seq, data.as_deref());
        state.outbox.remove(id);
    }
    state.versions.insert(state_id.to_owned(), committed.seq);
    state.generation += 1;
    // The state record's base matched, so nobody committed in between: this device is at the head.
    state.seq = committed.seq;
    report.sent += ids.len();
    Ok(())
}
