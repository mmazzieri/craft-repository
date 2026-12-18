use craft_repository_conformance::{Fixture, Running, run};
use craft_repository_protocol::{Changes, Commit, Endpoint, ErrorBody, Method, Request, Write, encode};
use craft_repository_reference::Reference;

struct Fresh;

impl Fixture for Fresh {
    fn start(&mut self) -> Result<Running, String> {
        let mut server = Reference::default();
        let alice = server.add_account();
        let bob = server.add_account();
        Ok(Running { endpoint: Box::new(server), alice, bob })
    }
}

#[test]
fn the_reference_server_passes_the_conformance_suite() {
    let failures: Vec<String> =
        run(&mut Fresh).into_iter().filter_map(|o| o.result.err().map(|e| format!("{}: {e}", o.name))).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const SPACE: &str = "0123456789abcdef0123456789abcdef";

fn record(n: u8) -> String {
    format!("{:064x}", n)
}

#[test]
fn changes_from_before_the_horizon_are_refused_and_from_zero_still_answered() {
    let mut server = Reference::default();
    let token = server.add_account();
    let call = |server: &mut Reference, r: Request| server.handle(r.token(&token));
    let made =
        call(&mut server, Request::post("/v1/spaces").json(&serde_json::json!({"id": SPACE, "app": "cashcraft"})));
    assert_eq!(made.status, 201);
    let commit = |records| Request::post(format!("/v1/spaces/{SPACE}/commit")).json(&Commit { records });
    let put = |n, base| Write { id: record(n), base, data: Some(encode(b"x")), deleted: false };
    assert_eq!(call(&mut server, commit(vec![put(1, 0), put(2, 0)])).status, 200);
    let del = Write { id: record(2), base: 1, data: None, deleted: true };
    assert_eq!(call(&mut server, commit(vec![del])).status, 200);
    assert_eq!(call(&mut server, commit(vec![put(3, 0)])).status, 200);

    server.purge(SPACE, 2);

    let old = call(&mut server, Request::get(format!("/v1/spaces/{SPACE}/changes?since=1")));
    assert_eq!(old.status, 410);
    let body: ErrorBody = old.parse().unwrap();
    assert!(body.horizon.is_some_and(|h| h > 1));
    let all: Changes = call(&mut server, Request::get(format!("/v1/spaces/{SPACE}/changes?since=0"))).parse().unwrap();
    assert!(all.records.iter().all(|r| !r.deleted), "a purged tombstone came back");
    assert!(all.records.iter().any(|r| r.id == record(3)));
    // The purged record can be made again from base 0, with a version above everything before.
    let again = call(&mut server, commit(vec![put(2, 0)]));
    assert_eq!(again.status, 200);
}

/// Random paths and bodies, from a fixed seed: every answer is an error or a success, never a failure of the server.
#[test]
fn hostile_sweep() {
    let mut server = Reference::default();
    let token = server.add_account();
    server.handle(Request::post("/v1/spaces").token(&token).json(&serde_json::json!({"id": SPACE, "app": "a"})));
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let pieces =
        ["v1", "spaces", SPACE, "changes", "commit", "keys", "blobs", "export", "account", "info", "..", "", "%"];
    let methods = [Method::Get, Method::Post, Method::Put, Method::Delete];
    for _ in 0..5000 {
        let parts = (next() % 6) as usize;
        let mut path = String::new();
        for _ in 0..parts {
            path.push('/');
            path.push_str(pieces[(next() % pieces.len() as u64) as usize]);
        }
        if next() % 3 == 0 {
            path.push_str(&format!("?since={}&limit={}", next() % 7, next()));
        }
        let len = (next() % 64) as usize;
        let body: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        let method = methods[(next() % 4) as usize];
        let response = server.handle(Request::new(method, path.clone()).token(&token).body(body));
        assert!((200..500).contains(&response.status), "{method:?} {path}: {}", response.status);
    }
}
