//! The conformance suite of the craft-repository protocol (`docs/protocol.md`). Every server passes it, through an
//! `Endpoint` that reaches it in memory or over the network.
//!
//! A `Fixture` gives a fresh server, or at least two fresh accounts, for each case: cases make their own spaces
//! with new ids, so a long-lived server can be checked too.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use craft_repository_protocol::{
    self as protocol, Changes, Commit, Committed, Endpoint, ErrorBody, Export, Info, Keys, KeysVersion, PutKeys,
    Record, Request, Response, SpaceList, Write, code,
};
use serde_json::json;

/// A server with two accounts that do not share anything.
pub struct Running {
    pub endpoint: Box<dyn Endpoint>,
    pub alice: String,
    pub bob: String,
}

pub trait Fixture {
    fn start(&mut self) -> Result<Running, String>;
}

/// The result of one case.
#[derive(Debug)]
pub struct Outcome {
    pub name: &'static str,
    pub result: Result<(), String>,
}

type Case = fn(&mut Running) -> Result<(), String>;

const CASES: &[(&str, Case)] = &[
    ("info needs no token and announces version 1", info),
    ("requests without a valid token are refused", tokens),
    ("spaces are made, listed and refused when taken", spaces),
    ("accounts do not see each other's spaces", isolation),
    ("a commit writes its records with one sequence", commit_writes),
    ("a commit with a stale base writes nothing", stale_commit),
    ("deleted records stay as tombstones and can be made again", tombstones),
    ("changes since a sequence give each record once, in its last state", changes_since),
    ("pages of changes never split a commit", paging),
    ("malformed commits are refused", malformed_commits),
    ("limits of info are enforced", limits),
    ("key slots are replaced only from their present version", keys),
    ("blobs are kept under the SHA-256 of their bytes", blobs),
    ("the export holds everything of the account", export),
    ("a deleted space is gone and its id is not given again", delete_space),
    ("a deleted account loses its tokens", delete_account),
    ("hostile requests get an error, never a server failure", hostile),
];

/// Runs every case, each on a fresh fixture.
pub fn run(fixture: &mut dyn Fixture) -> Vec<Outcome> {
    CASES
        .iter()
        .map(|(name, case)| Outcome { name, result: fixture.start().and_then(|mut running| case(&mut running)) })
        .collect()
}

fn ensure(condition: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if condition { Ok(()) } else { Err(message()) }
}

fn status(response: &Response, expected: u16, what: &str) -> Result<(), String> {
    ensure(response.status == expected, || {
        format!(
            "{what}: expected status {expected}, got {} with {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        )
    })
}

fn error_code(response: &Response, expected_status: u16, expected_code: &str, what: &str) -> Result<ErrorBody, String> {
    status(response, expected_status, what)?;
    let body: ErrorBody = response.parse().map_err(|e| format!("{what}: error body: {e}"))?;
    ensure(body.error == expected_code, || format!("{what}: expected error {expected_code}, got {}", body.error))?;
    Ok(body)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A new id of `digits` hexadecimal digits, different at every call and in every run.
fn new_id(digits: usize) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut id = protocol::blob_id(format!("{nanos}-{n}-{}", std::process::id()).as_bytes());
    id.truncate(digits);
    id
}

fn space_id() -> String {
    new_id(32)
}

fn record_id() -> String {
    new_id(64)
}

impl Running {
    fn call(&mut self, request: Request) -> Response {
        self.endpoint.handle(request)
    }

    fn as_alice(&mut self, request: Request) -> Response {
        let token = self.alice.clone();
        self.call(request.token(&token))
    }

    fn info(&mut self) -> Result<Info, String> {
        let response = self.call(Request::get("/v1/info"));
        status(&response, 200, "info")?;
        response.parse()
    }

    fn new_space(&mut self, app: &str) -> Result<String, String> {
        let id = space_id();
        let response = self.as_alice(Request::post("/v1/spaces").json(&json!({"id": id, "app": app})));
        status(&response, 201, "making a space")?;
        Ok(id)
    }

    fn commit(&mut self, space: &str, records: Vec<Write>) -> Response {
        self.as_alice(Request::post(format!("/v1/spaces/{space}/commit")).json(&Commit { records }))
    }

    fn committed(&mut self, space: &str, records: Vec<Write>) -> Result<Committed, String> {
        let response = self.commit(space, records);
        status(&response, 200, "commit")?;
        response.parse()
    }

    fn changes(&mut self, space: &str, since: u64) -> Result<Changes, String> {
        let response = self.as_alice(Request::get(format!("/v1/spaces/{space}/changes?since={since}")));
        status(&response, 200, "changes")?;
        response.parse()
    }

    /// Every record after `since`, following the pages.
    fn all_changes(&mut self, space: &str, since: u64, limit: u64) -> Result<(Vec<Vec<Record>>, u64), String> {
        let mut pages = Vec::new();
        let mut since = since;
        for _ in 0..10_000 {
            let response =
                self.as_alice(Request::get(format!("/v1/spaces/{space}/changes?since={since}&limit={limit}")));
            status(&response, 200, "changes")?;
            let page: Changes = response.parse()?;
            ensure(page.seq >= since, || "changes went back".to_owned())?;
            since = page.seq;
            let more = page.more;
            pages.push(page.records);
            if !more {
                return Ok((pages, since));
            }
        }
        Err("changes never ended".to_owned())
    }
}

fn put(id: &str, base: u64, data: &[u8]) -> Write {
    Write { id: id.to_owned(), base, data: Some(protocol::encode(data)), deleted: false }
}

fn remove(id: &str, base: u64) -> Write {
    Write { id: id.to_owned(), base, data: None, deleted: true }
}

fn info(r: &mut Running) -> Result<(), String> {
    let info = r.info()?;
    ensure(info.protocol == 1, || format!("protocol {}", info.protocol))?;
    let l = info.limits;
    ensure(l.max_record_bytes > 0 && l.max_commit_records > 0 && l.max_page_records > 0, || "a limit is 0".to_owned())?;
    ensure(l.max_commit_bytes >= l.max_record_bytes, || "a commit cannot hold one record".to_owned())
}

fn tokens(r: &mut Running) -> Result<(), String> {
    let response = r.call(Request::get("/v1/spaces"));
    error_code(&response, 401, code::UNAUTHORIZED, "no token")?;
    let response = r.call(Request::get("/v1/spaces").token("not-a-token-of-this-server"));
    error_code(&response, 401, code::UNAUTHORIZED, "unknown token")?;
    let response = r.call(Request::get("/v1/export"));
    error_code(&response, 401, code::UNAUTHORIZED, "export without token")?;
    Ok(())
}

fn spaces(r: &mut Running) -> Result<(), String> {
    let id = r.new_space("cashcraft")?;
    let list: SpaceList = r.as_alice(Request::get("/v1/spaces")).parse()?;
    let found = list.spaces.iter().find(|s| s.id == id).ok_or("the new space is not listed")?;
    ensure(found.app == "cashcraft" && found.seq == 0, || format!("listed as {found:?}"))?;
    let again = r.as_alice(Request::post("/v1/spaces").json(&json!({"id": id, "app": "cashcraft"})));
    error_code(&again, 409, code::CONFLICT, "the same id twice")?;
    for (id, app) in [("ABC", "cashcraft"), (&space_id().to_uppercase(), "cashcraft"), (&space_id(), "Cash Craft")] {
        let response = r.as_alice(Request::post("/v1/spaces").json(&json!({"id": id, "app": app})));
        error_code(&response, 400, code::BAD_REQUEST, "a bad id or app")?;
    }
    Ok(())
}

fn isolation(r: &mut Running) -> Result<(), String> {
    let id = r.new_space("diarycraft")?;
    let bob = r.bob.clone();
    let list: SpaceList = r.call(Request::get("/v1/spaces").token(&bob)).parse()?;
    ensure(list.spaces.iter().all(|s| s.id != id), || "bob sees alice's space".to_owned())?;
    let paths = [
        (Request::get(format!("/v1/spaces/{id}/changes")), "changes"),
        (
            Request::post(format!("/v1/spaces/{id}/commit"))
                .json(&Commit { records: vec![put(&record_id(), 0, b"x")] }),
            "commit",
        ),
        (Request::get(format!("/v1/spaces/{id}/keys")), "keys"),
        (Request::delete(format!("/v1/spaces/{id}")), "delete"),
    ];
    for (request, what) in paths {
        let response = r.call(request.token(&bob));
        error_code(&response, 404, code::NOT_FOUND, what)?;
    }
    let taken = r.call(Request::post("/v1/spaces").token(&bob).json(&json!({"id": id, "app": "diarycraft"})));
    error_code(&taken, 409, code::CONFLICT, "bob takes alice's id")?;
    ensure(r.changes(&id, 0)?.records.is_empty(), || "bob wrote into alice's space".to_owned())
}

fn commit_writes(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let (a, b) = (record_id(), record_id());
    let first = r.committed(&space, vec![put(&a, 0, b"one"), put(&b, 0, b"two")])?;
    ensure(first.records.iter().all(|w| w.version == first.seq), || "versions are not the sequence".to_owned())?;
    let second = r.committed(&space, vec![put(&a, first.seq, b"one again")])?;
    ensure(second.seq > first.seq, || "the sequence did not grow".to_owned())?;
    let changes = r.changes(&space, 0)?;
    ensure(changes.seq == second.seq && !changes.more, || format!("changes ended at {}", changes.seq))?;
    let a_now = changes.records.iter().find(|x| x.id == a).ok_or("record a missing")?;
    ensure(a_now.data.as_deref().and_then(protocol::decode).as_deref() == Some(b"one again"), || {
        "record a does not have its last data".to_owned()
    })?;
    let list: SpaceList = r.as_alice(Request::get("/v1/spaces")).parse()?;
    let listed = list.spaces.iter().find(|s| s.id == space).ok_or("space not listed")?;
    ensure(listed.seq == second.seq, || "the list does not show the last sequence".to_owned())
}

fn stale_commit(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let (a, b, c) = (record_id(), record_id(), record_id());
    let first = r.committed(&space, vec![put(&a, 0, b"a"), put(&b, 0, b"b")])?;
    r.committed(&space, vec![put(&a, first.seq, b"a2")])?;
    let response = r.commit(&space, vec![put(&a, first.seq, b"a3"), put(&b, first.seq, b"b2"), put(&c, 0, b"c")]);
    let error = error_code(&response, 409, code::CONFLICT, "stale base")?;
    ensure(error.conflicts.len() == 1 && error.conflicts.iter().all(|x| x.id == a && x.version > first.seq), || {
        format!("conflicts {:?}", error.conflicts)
    })?;
    let created_again = r.commit(&space, vec![put(&b, 0, b"b again")]);
    let error = error_code(&created_again, 409, code::CONFLICT, "base 0 on a record that exists")?;
    ensure(error.conflicts.iter().any(|x| x.id == b && x.version == first.seq), || "conflict of b".to_owned())?;
    let changes = r.changes(&space, 0)?;
    ensure(changes.records.iter().all(|x| x.id != c), || "a refused commit wrote c".to_owned())?;
    let b_now = changes.records.iter().find(|x| x.id == b).ok_or("record b missing")?;
    ensure(b_now.version == first.seq, || "a refused commit wrote b".to_owned())
}

fn tombstones(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("balancecraft")?;
    let a = record_id();
    let made = r.committed(&space, vec![put(&a, 0, b"a")])?;
    let gone = r.committed(&space, vec![remove(&a, made.seq)])?;
    let changes = r.changes(&space, made.seq)?;
    let tomb = changes.records.iter().find(|x| x.id == a).ok_or("no tombstone")?;
    ensure(tomb.deleted && tomb.data.is_none() && tomb.version == gone.seq, || format!("tombstone {tomb:?}"))?;
    let twice = r.commit(&space, vec![remove(&a, gone.seq)]);
    error_code(&twice, 409, code::CONFLICT, "deleting a tombstone")?;
    let missing = r.commit(&space, vec![remove(&record_id(), 0)]);
    error_code(&missing, 409, code::CONFLICT, "deleting what does not exist")?;
    let from_zero = r.commit(&space, vec![put(&a, 0, b"back")]);
    let error = error_code(&from_zero, 409, code::CONFLICT, "making a tombstone again from base 0")?;
    ensure(error.conflicts.iter().any(|x| x.id == a && x.deleted), || "the conflict does not say deleted".to_owned())?;
    let back = r.committed(&space, vec![put(&a, gone.seq, b"back")])?;
    ensure(back.seq > gone.seq, || "the record came back with an old version".to_owned())
}

fn changes_since(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("musiccraft")?;
    let (a, b) = (record_id(), record_id());
    let first = r.committed(&space, vec![put(&a, 0, b"a"), put(&b, 0, b"b")])?;
    let second = r.committed(&space, vec![put(&a, first.seq, b"a2")])?;
    let third = r.committed(&space, vec![put(&a, second.seq, b"a3")])?;
    let changes = r.changes(&space, first.seq)?;
    ensure(changes.records.len() == 1, || format!("{} records after the first commit", changes.records.len()))?;
    let only = changes.records.first().ok_or("no record")?;
    ensure(only.id == a && only.version == third.seq, || format!("{only:?}"))?;
    let none = r.changes(&space, third.seq)?;
    ensure(none.records.is_empty() && none.seq == third.seq && !none.more, || format!("{none:?}"))
}

fn paging(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let mut sizes = Vec::new();
    for size in [3usize, 1, 4, 2] {
        let records = (0..size).map(|_| put(&record_id(), 0, b"x")).collect();
        let done = r.committed(&space, records)?;
        sizes.push((done.seq, size));
    }
    let (pages, end) = r.all_changes(&space, 0, 2)?;
    ensure(end == sizes.last().map_or(0, |s| s.0), || "paging did not reach the last sequence".to_owned())?;
    let total: usize = pages.iter().map(Vec::len).sum();
    ensure(total == 10, || format!("{total} records over all pages"))?;
    for (seq, size) in sizes {
        let holding: Vec<_> = pages.iter().filter(|p| p.iter().any(|x| x.version == seq)).collect();
        ensure(holding.len() == 1, || format!("commit {seq} is split over {} pages", holding.len()))?;
        let count = holding.iter().flat_map(|p| p.iter()).filter(|x| x.version == seq).count();
        ensure(count == size, || format!("commit {seq} has {count} of {size} records"))?;
    }
    let pages_are_ordered =
        pages.iter().flatten().zip(pages.iter().flatten().skip(1)).all(|(x, y)| x.version <= y.version);
    ensure(pages_are_ordered, || "records are not oldest first".to_owned())
}

fn malformed_commits(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let id = record_id();
    let path = format!("/v1/spaces/{space}/commit");
    let bodies = [
        json!({"records": []}),
        json!({"records": [{"id": id, "base": 0, "data": "eA"}, {"id": id, "base": 0, "data": "eA"}]}),
        json!({"records": [{"id": "short", "base": 0, "data": "eA"}]}),
        json!({"records": [{"id": id, "base": 0, "data": "not base64!"}]}),
        json!({"records": [{"id": id, "base": 0}]}),
        json!({"records": [{"id": id, "base": 0, "data": "eA", "deleted": true}]}),
        json!({"records": [{"id": id, "base": -1, "data": "eA"}]}),
        json!({"nothing": true}),
    ];
    for body in bodies {
        let response = r.as_alice(Request::post(path.clone()).json(&body));
        error_code(&response, 400, code::BAD_REQUEST, &format!("commit {body}"))?;
    }
    let response = r.as_alice(Request::post(path).body(b"{not json".to_vec()));
    error_code(&response, 400, code::BAD_REQUEST, "commit that is not JSON")?;
    ensure(r.changes(&space, 0)?.records.is_empty(), || "a malformed commit wrote".to_owned())
}

fn limits(r: &mut Running) -> Result<(), String> {
    let limits = r.info()?.limits;
    let space = r.new_space("cashcraft")?;
    let big = vec![0u8; usize::try_from(limits.max_record_bytes + 1).map_err(|e| e.to_string())?];
    let response = r.commit(&space, vec![put(&record_id(), 0, &big)]);
    error_code(&response, 413, code::TOO_LARGE, "record over max_record_bytes")?;
    let count = usize::try_from(limits.max_commit_records + 1).map_err(|e| e.to_string())?;
    let many = (0..count).map(|_| put(&record_id(), 0, b"x")).collect();
    let response = r.commit(&space, many);
    error_code(&response, 413, code::TOO_LARGE, "commit over max_commit_records")?;
    let exact = vec![0u8; usize::try_from(limits.max_record_bytes).map_err(|e| e.to_string())?];
    r.committed(&space, vec![put(&record_id(), 0, &exact)]).map(|_| ())
}

fn check_keys(r: &mut Running, path: &str) -> Result<(), String> {
    let none = r.as_alice(Request::get(path));
    error_code(&none, 404, code::NOT_FOUND, "keys before the first put")?;
    let first = r.as_alice(Request::put(path).json(&PutKeys { base: 0, data: protocol::encode(b"slots 1") }));
    status(&first, 200, "first keys")?;
    let first: KeysVersion = first.parse()?;
    let stale = r.as_alice(Request::put(path).json(&PutKeys { base: 0, data: protocol::encode(b"other") }));
    let error = error_code(&stale, 409, code::CONFLICT, "keys from a stale base")?;
    ensure(error.version == Some(first.version), || "the conflict does not give the present version".to_owned())?;
    let second =
        r.as_alice(Request::put(path).json(&PutKeys { base: first.version, data: protocol::encode(b"slots 2") }));
    status(&second, 200, "second keys")?;
    let got: Keys = r.as_alice(Request::get(path)).parse()?;
    ensure(got.version > first.version && protocol::decode(&got.data).as_deref() == Some(b"slots 2"), || {
        format!("keys now {got:?}")
    })
}

fn keys(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    check_keys(r, &format!("/v1/spaces/{space}/keys"))?;
    // The account's slots of a fresh account start empty, so a server reused across runs uses fresh accounts here.
    check_keys(r, "/v1/keys")
}

fn blobs(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("diarycraft")?;
    let bytes = b"an encrypted attachment".to_vec();
    let id = protocol::blob_id(&bytes);
    let path = format!("/v1/spaces/{space}/blobs/{id}");
    let missing = r.as_alice(Request::get(path.clone()));
    error_code(&missing, 404, code::NOT_FOUND, "blob before put")?;
    let wrong = r.as_alice(Request::put(path.clone()).body(b"other bytes".to_vec()));
    error_code(&wrong, 400, code::BAD_REQUEST, "bytes that are not the id")?;
    status(&r.as_alice(Request::put(path.clone()).body(bytes.clone())), 201, "new blob")?;
    status(&r.as_alice(Request::put(path.clone()).body(bytes.clone())), 200, "blob again")?;
    let got = r.as_alice(Request::get(path.clone()));
    status(&got, 200, "get blob")?;
    ensure(got.body == bytes, || "the blob came back different".to_owned())?;
    status(&r.as_alice(Request::delete(path.clone())), 204, "delete blob")?;
    error_code(&r.as_alice(Request::get(path)), 404, code::NOT_FOUND, "deleted blob")?;
    Ok(())
}

fn export(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let (a, b) = (record_id(), record_id());
    let made = r.committed(&space, vec![put(&a, 0, b"a"), put(&b, 0, b"b")])?;
    r.committed(&space, vec![remove(&b, made.seq)])?;
    let keys_path = format!("/v1/spaces/{space}/keys");
    status(&r.as_alice(Request::put(keys_path).json(&PutKeys { base: 0, data: protocol::encode(b"k") })), 200, "keys")?;
    let blob = b"blob".to_vec();
    let blob_id = protocol::blob_id(&blob);
    status(&r.as_alice(Request::put(format!("/v1/spaces/{space}/blobs/{blob_id}")).body(blob)), 201, "blob")?;
    let response = r.as_alice(Request::get("/v1/export"));
    status(&response, 200, "export")?;
    let export: Export = response.parse()?;
    let s = export.spaces.iter().find(|s| s.id == space).ok_or("space not in the export")?;
    let live = s.records.iter().any(|x| x.id == a && !x.deleted && x.data.is_some());
    let tomb = s.records.iter().any(|x| x.id == b && x.deleted);
    ensure(live && tomb, || "records or tombstones missing from the export".to_owned())?;
    ensure(s.keys.is_some() && s.blobs.contains(&blob_id), || "keys or blobs missing from the export".to_owned())?;
    let bob = r.bob.clone();
    let theirs: Export = r.call(Request::get("/v1/export").token(&bob)).parse()?;
    ensure(theirs.spaces.iter().all(|x| x.id != space), || "bob's export has alice's space".to_owned())
}

fn delete_space(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    r.committed(&space, vec![put(&record_id(), 0, b"a")])?;
    status(&r.as_alice(Request::delete(format!("/v1/spaces/{space}"))), 204, "delete space")?;
    let gone = r.as_alice(Request::get(format!("/v1/spaces/{space}/changes")));
    error_code(&gone, 404, code::NOT_FOUND, "changes of a deleted space")?;
    let again = r.as_alice(Request::post("/v1/spaces").json(&json!({"id": space, "app": "cashcraft"})));
    error_code(&again, 409, code::CONFLICT, "the id of a deleted space")?;
    Ok(())
}

fn delete_account(r: &mut Running) -> Result<(), String> {
    r.new_space("cashcraft")?;
    status(&r.as_alice(Request::delete("/v1/account")), 204, "delete account")?;
    error_code(&r.as_alice(Request::get("/v1/spaces")), 401, code::UNAUTHORIZED, "token of a deleted account")?;
    let bob = r.bob.clone();
    status(&r.call(Request::get("/v1/spaces").token(&bob)), 200, "the other account")
}

fn hostile(r: &mut Running) -> Result<(), String> {
    let space = r.new_space("cashcraft")?;
    let paths = [
        "/".to_owned(),
        "/v1".to_owned(),
        "/v2/info".to_owned(),
        "/v1/spaces/../keys".to_owned(),
        format!("/v1/spaces/{space}/changes?since=-1"),
        format!("/v1/spaces/{space}/changes?since=99999999999999999999999"),
        format!("/v1/spaces/{space}/changes?limit=0&since=0"),
        format!("/v1/spaces/{space}/blobs/..%2f"),
        format!("/v1/spaces/{space}/commit/extra"),
        format!("/v1/spaces/{space}//commit"),
        "/v1/spaces/%00".to_owned(),
    ];
    let bodies: [&[u8]; 5] = [b"", b"\xff\xfe", b"[]", b"{\"records\": null}", b"{\"records\": [1, 2]}"];
    for path in &paths {
        for method in [protocol::Method::Get, protocol::Method::Post, protocol::Method::Put, protocol::Method::Delete] {
            for body in bodies {
                let response = r.as_alice(Request::new(method, path.clone()).body(body.to_vec()));
                ensure((200..500).contains(&response.status), || {
                    format!("{method:?} {path} gave {}", response.status)
                })?;
            }
        }
    }
    Ok(())
}
