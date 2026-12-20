//! The server on SQLite and PostgreSQL, through the service and over HTTP.
//!
//! PostgreSQL tests run when `CRAFT_REPOSITORY_TEST_POSTGRES` names a database (`postgres://user:pass@host/db`), each
//! in a schema of its own; without it they say so and pass over.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use craft_repository_conformance::{Fixture, Running, run};
use craft_repository_protocol::{
    Changes, Commit, Committed, Endpoint, ErrorBody, Limits, Request, Response, Write, decode, encode,
};
use craft_repository_server::{Database, Postgres, SCHEMA_VERSION, Sqlite, add_token};
use craft_repository_service::{Failure, Service, Store};

mod over_http;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique() -> String {
    format!("{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A SQLite file in a fresh directory, removed at the end of the test.
struct TempFile(PathBuf);

impl TempFile {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("craft-repository-test-{}", unique()));
        // A directory that cannot be made fails the test at the opening of the file.
        let _ = std::fs::create_dir_all(&dir);
        Self(dir.join("data.sqlite"))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A fresh schema of the test database, or `None` without one.
fn postgres() -> Result<Option<String>, postgres::Error> {
    let Ok(base) = std::env::var("CRAFT_REPOSITORY_TEST_POSTGRES") else {
        eprintln!("PostgreSQL not tested: set CRAFT_REPOSITORY_TEST_POSTGRES");
        return Ok(None);
    };
    let schema = format!("test_{}", unique());
    let mut client = postgres::Client::connect(&base, postgres::NoTls)?;
    client.batch_execute(&format!("CREATE SCHEMA {schema}"))?;
    let join = if base.contains('?') { '&' } else { '?' };
    Ok(Some(format!("{base}{join}options=-csearch_path%3D{schema}")))
}

/// A database to test on: a SQLite file, or a schema of PostgreSQL.
enum Db {
    Sqlite(TempFile),
    Postgres(String),
}

impl Db {
    fn all() -> Result<Vec<Db>, postgres::Error> {
        let mut all = vec![Db::Sqlite(TempFile::new())];
        all.extend(postgres()?.map(Db::Postgres));
        Ok(all)
    }

    fn database(&self) -> Database {
        match self {
            Db::Sqlite(file) => Database::Sqlite(file.0.clone()),
            Db::Postgres(url) => Database::Postgres(url.clone()),
        }
    }

    fn open(&self) -> Result<Box<dyn Store + Send>, Failure> {
        self.database().open()
    }
}

/// Every case of the suite on a database, with two new accounts each.
struct OnDb<'a>(&'a Db);

fn accounts(store: &mut dyn Store) -> Result<(String, String), String> {
    let mut one = || -> Result<String, Failure> {
        let account = store.add_account()?;
        add_token(store, account)
    };
    Ok((one().map_err(|f| f.0)?, one().map_err(|f| f.0)?))
}

impl Fixture for OnDb<'_> {
    fn start(&mut self) -> Result<Running, String> {
        let mut store = self.0.database().open().map_err(|f| f.0)?;
        let (alice, bob) = accounts(&mut store)?;
        Ok(Running { endpoint: Box::new(Service::new(store, Limits::default())), alice, bob })
    }
}

fn passes(fixture: &mut dyn Fixture) {
    let failures: Vec<String> =
        run(fixture).into_iter().filter_map(|o| o.result.err().map(|e| format!("{}: {e}", o.name))).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn sqlite_passes_the_conformance_suite() {
    passes(&mut OnDb(&Db::Sqlite(TempFile::new())));
}

#[test]
fn postgres_passes_the_conformance_suite() {
    if let Some(url) = postgres().unwrap() {
        passes(&mut OnDb(&Db::Postgres(url)));
    }
}

fn record(n: u64) -> String {
    format!("{n:064x}")
}

fn call(service: &mut Service<Box<dyn Store + Send>>, token: &str, request: Request) -> Response {
    service.handle(request.token(token))
}

fn new_space(service: &mut Service<Box<dyn Store + Send>>, token: &str) -> String {
    let space =
        format!("{:032x}", u128::from(NEXT.fetch_add(1, Ordering::Relaxed)) + (u128::from(std::process::id()) << 64));
    let made = call(service, token, Request::post("/v1/spaces").json(&serde_json::json!({"id": space, "app": "test"})));
    assert_eq!(made.status, 201, "{}", String::from_utf8_lossy(&made.body));
    space
}

fn commit(service: &mut Service<Box<dyn Store + Send>>, token: &str, space: &str, writes: Vec<Write>) -> Response {
    call(service, token, Request::post(format!("/v1/spaces/{space}/commit")).json(&Commit { records: writes }))
}

fn put(n: u64, base: u64, data: &[u8]) -> Write {
    Write { id: record(n), base, data: Some(encode(data)), deleted: false }
}

fn all_changes(service: &mut Service<Box<dyn Store + Send>>, token: &str, space: &str) -> Result<Changes, String> {
    call(service, token, Request::get(format!("/v1/spaces/{space}/changes?since=0"))).parse()
}

/// Devices committing at once to one space: every commit gets its own sequence, none is lost, and a record that all
/// of them update from what they read counts every update that succeeded.
#[test]
fn concurrent_commits_take_one_sequence_each_and_lose_no_update() {
    const THREADS: u64 = 6;
    const ROUNDS: u64 = 15;
    for db in Db::all().unwrap() {
        let mut setup = Service::new(db.open().unwrap(), Limits::default());
        let (token, _) = accounts(setup.store()).unwrap();
        let space = new_space(&mut setup, &token);
        assert_eq!(commit(&mut setup, &token, &space, vec![put(0, 0, &0u64.to_be_bytes())]).status, 200);
        let barrier = Arc::new(Barrier::new(THREADS as usize));
        let workers: Vec<_> = (0..THREADS)
            .map(|t| {
                let (database, token, space, barrier) =
                    (db.database(), token.clone(), space.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    let mut service = Service::new(database.open().unwrap(), Limits::default());
                    let mut seqs = Vec::new();
                    let mut counted = 0u64;
                    barrier.wait();
                    for round in 0..ROUNDS {
                        // A record of this thread alone: never in conflict.
                        let own = commit(&mut service, &token, &space, vec![put(1 + t * ROUNDS + round, 0, b"own")]);
                        assert_eq!(own.status, 200, "{}", String::from_utf8_lossy(&own.body));
                        seqs.push(own.parse::<Committed>().unwrap().seq);
                        // The shared counter, from the state just read.
                        let now = all_changes(&mut service, &token, &space).unwrap();
                        let counter = now.records.iter().find(|r| r.id == record(0)).unwrap();
                        let value =
                            u64::from_be_bytes(decode(counter.data.as_deref().unwrap()).unwrap().try_into().unwrap());
                        let next = (value + 1).to_be_bytes();
                        let shared = commit(&mut service, &token, &space, vec![put(0, counter.version, &next)]);
                        match shared.status {
                            200 => {
                                seqs.push(shared.parse::<Committed>().unwrap().seq);
                                counted += 1;
                            }
                            409 => {}
                            other => panic!("shared commit gave {other}"),
                        }
                    }
                    (seqs, counted)
                })
            })
            .collect();
        let mut seqs = vec![1];
        let mut counted = 0;
        for worker in workers {
            let (s, c) = worker.join().unwrap();
            seqs.extend(s);
            counted += c;
        }
        seqs.sort_unstable();
        let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
        assert_eq!(seqs, expected, "sequences were given twice or skipped");
        let end = all_changes(&mut setup, &token, &space).unwrap();
        assert_eq!(end.seq, seqs.len() as u64);
        let counter = end.records.iter().find(|r| r.id == record(0)).unwrap();
        let value = u64::from_be_bytes(decode(counter.data.as_deref().unwrap()).unwrap().try_into().unwrap());
        assert_eq!(value, counted, "an update of the shared record was lost");
        assert!(counted > 0);
    }
}

fn day(n: i64) -> i64 {
    n * 86_400
}

/// A tombstone older than the retention is forgotten and moves the horizon; a newer one stays.
#[test]
fn old_tombstones_are_purged_and_move_the_horizon() {
    for db in Db::all().unwrap() {
        // Tombstones made on day 1.
        let mut early = Service::new(db.open().unwrap(), Limits::default()).with_clock(|| day(1));
        let (token, _) = accounts(early.store()).unwrap();
        let space = new_space(&mut early, &token);
        assert_eq!(
            commit(&mut early, &token, &space, vec![put(1, 0, b"a"), put(2, 0, b"b"), put(3, 0, b"c")]).status,
            200
        );
        let delete = |n| Write { id: record(n), base: 1, data: None, deleted: true };
        assert_eq!(commit(&mut early, &token, &space, vec![delete(1)]).status, 200);
        // One more on day 40.
        let mut late = Service::new(db.open().unwrap(), Limits::default()).with_clock(|| day(40));
        assert_eq!(commit(&mut late, &token, &space, vec![delete(2)]).status, 200);

        assert_eq!(late.purge().unwrap(), 1);

        let all = all_changes(&mut late, &token, &space).unwrap();
        let ids: Vec<_> = all.records.iter().map(|r| (r.id.clone(), r.deleted)).collect();
        assert!(!ids.contains(&(record(1), true)), "the old tombstone stayed");
        assert!(ids.contains(&(record(2), true)), "the recent tombstone went");
        let old = call(&mut late, &token, Request::get(format!("/v1/spaces/{space}/changes?since=1")));
        assert_eq!(old.status, 410);
        let horizon = old.parse::<ErrorBody>().unwrap().horizon.unwrap();
        assert!(horizon > 1 && horizon < all.seq);
        // The purged record is made again from base 0.
        assert_eq!(commit(&mut late, &token, &space, vec![put(1, 0, b"again")]).status, 200);
    }
}

#[test]
fn a_database_of_a_newer_schema_is_refused_and_left_alone() {
    let file = TempFile::new();
    drop(Sqlite::open(&file.0).unwrap());
    let raised = SCHEMA_VERSION + 1;
    rusqlite::Connection::open(&file.0).unwrap().execute_batch(&format!("PRAGMA user_version = {raised}")).unwrap();
    assert!(Sqlite::open(&file.0).is_err());
    let version: i64 =
        rusqlite::Connection::open(&file.0).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, raised);

    if let Some(url) = postgres().unwrap() {
        drop(Postgres::open(&url).unwrap());
        let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        client.execute("UPDATE craft_repository_schema SET version = version + 1", &[]).unwrap();
        assert!(Postgres::open(&url).is_err());
        let row = client.query_one("SELECT version FROM craft_repository_schema", &[]).unwrap();
        assert_eq!(i64::from(row.get::<_, i32>(0)), raised);
    }
}

#[test]
fn tokens_are_kept_only_as_hashes() {
    let file = TempFile::new();
    let mut store = Sqlite::open(&file.0).unwrap();
    let account = store.add_account().unwrap();
    let token = add_token(&mut store, account).unwrap();
    let bytes = std::fs::read(&file.0).unwrap_or_default();
    let wal = std::fs::read(file.0.with_extension("sqlite-wal")).unwrap_or_default();
    let found = |haystack: &[u8]| haystack.windows(token.len()).any(|w| w == token.as_bytes());
    assert!(!found(&bytes) && !found(&wal), "the token is in the database");
    assert_eq!(store.account(&craft_repository_service::token_hash(&token)).unwrap(), Some(account));
}
