use std::cell::RefCell;
use std::rc::Rc;

use craft_repository_client::{Error, KdfParams, KeyRing, RecoveryKey, Session, SpaceKeys, open_record, seal_record};
use craft_repository_protocol::{Changes, Endpoint, Request, Response, encode};
use craft_repository_reference::Reference;

mod sync;

type Hook = Box<dyn FnMut(&Request, &mut Response)>;

/// One server shared by several devices, with a hook that lets a test play a dishonest server.
#[derive(Clone)]
pub(crate) struct Server {
    inner: Rc<RefCell<Reference>>,
    hook: Rc<RefCell<Option<Hook>>>,
}

impl Server {
    fn new() -> (Self, String) {
        Self::with_limits(craft_repository_protocol::Limits::default())
    }

    fn with_limits(limits: craft_repository_protocol::Limits) -> (Self, String) {
        let mut reference = Reference::new(limits);
        let token = reference.add_account();
        (Self { inner: Rc::new(RefCell::new(reference)), hook: Rc::new(RefCell::new(None)) }, token)
    }

    fn tamper(&self, hook: impl FnMut(&Request, &mut Response) + 'static) {
        *self.hook.borrow_mut() = Some(Box::new(hook));
    }
}

impl Endpoint for Server {
    fn handle(&mut self, request: Request) -> Response {
        let mut response = self.inner.borrow_mut().handle(request.clone());
        if let Some(hook) = self.hook.borrow_mut().as_mut() {
            hook(&request, &mut response);
        }
        response
    }
}

pub(crate) const CHEAP: KdfParams = KdfParams::LEAST;

#[test]
fn a_second_device_reads_what_the_first_wrote_with_the_passphrase_alone() {
    let (server, token) = Server::new();
    let mut first = Session::new(server.clone(), &token);
    let (account, _recovery) = first.create_account("correct horse", CHEAP).unwrap();
    let space = first.create_space(&account, "diarycraft").unwrap();
    let day = space.keys.record_id(b"2026-12-19").unwrap();
    let other = SpaceKeys::new_record_id().unwrap();
    first.commit(&space, &[(day.clone(), 0, Some(b"Dear diary")), (other.clone(), 0, Some(b"x"))]).unwrap();

    let mut second = Session::new(server.clone(), &token);
    let account = second.unlock("correct horse").unwrap();
    let (id, app) = second.spaces().unwrap().pop().unwrap();
    assert_eq!(app, "diarycraft");
    let mut space = second.open_space(&account, &id).unwrap();
    assert_eq!(space.keys.record_id(b"2026-12-19").unwrap(), day, "opaque ids differ between devices");
    let changes = second.pull(&mut space).unwrap();
    let text = changes.iter().find(|c| c.id == day).and_then(|c| c.data.as_ref()).unwrap();
    assert_eq!(text.as_slice(), b"Dear diary");
    assert!(second.pull(&mut space).unwrap().is_empty(), "a second pull gave the same records again");

    // The server holds no plaintext.
    let export = server.inner.borrow_mut().handle(Request::get("/v1/export").token(&token));
    let raw = String::from_utf8_lossy(&export.body).to_string();
    assert!(!raw.contains("Dear diary") && !raw.contains("2026-12-19") && !raw.contains("correct horse"));
}

#[test]
fn the_recovery_key_opens_the_account_and_sets_a_new_passphrase() {
    let (server, token) = Server::new();
    let mut device = Session::new(server, &token);
    let (_, recovery) = device.create_account("forgotten", CHEAP).unwrap();
    assert_eq!(device.unlock("not it").err(), Some(Error::WrongKey));
    let typed = RecoveryKey::parse(&recovery.to_string()).unwrap();
    let account = device.unlock_with_recovery(&typed).unwrap();
    device.change_passphrase(&account, "remembered", CHEAP).unwrap();
    assert!(device.unlock("remembered").is_ok());
    assert_eq!(device.unlock("forgotten").err(), Some(Error::WrongKey));
    assert!(device.unlock_with_recovery(&typed).is_ok(), "the recovery key stopped working");
}

#[test]
fn a_stale_write_is_refused_with_the_records_that_changed() {
    let (server, token) = Server::new();
    let mut a = Session::new(server.clone(), &token);
    let (account, _) = a.create_account("p", CHEAP).unwrap();
    let space = a.create_space(&account, "cashcraft").unwrap();
    let id = SpaceKeys::new_record_id().unwrap();
    let first = a.commit(&space, &[(id.clone(), 0, Some(b"v1"))]).unwrap();
    a.commit(&space, &[(id.clone(), first.seq, Some(b"v2"))]).unwrap();
    match a.commit(&space, &[(id.clone(), first.seq, Some(b"v3"))]) {
        Err(Error::Conflict(c)) => assert!(c.iter().any(|x| x.id == id && x.version > first.seq)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn records_reveal_only_their_padded_size() {
    let account = KeyRing::create("p", CHEAP).unwrap().1;
    let keys = account.new_space(&"0".repeat(32)).unwrap().0;
    let short = seal_record(&keys, "a", b"12").unwrap();
    let long = seal_record(&keys, "a", &[7; 200]).unwrap();
    assert_eq!(short.len(), long.len());
    assert_ne!(seal_record(&keys, "a", b"12").unwrap(), short, "the same record sealed twice looks the same");
}

/// A dishonest server: every change it makes to what it gives back is caught, never taken as data.
#[test]
fn what_a_server_changes_is_refused() {
    let (server, token) = Server::new();
    let mut device = Session::new(server.clone(), &token);
    let (account, _) = device.create_account("p", CHEAP).unwrap();
    let mut space = device.create_space(&account, "cashcraft").unwrap();
    let (a, b) = (SpaceKeys::new_record_id().unwrap(), SpaceKeys::new_record_id().unwrap());
    device.commit(&space, &[(a.clone(), 0, Some(b"100.00 to Alice")), (b.clone(), 0, Some(b"5.00 to Bob"))]).unwrap();

    // A flipped byte.
    server.tamper(|request, response| {
        if request.path.contains("/changes") {
            let mut changes: Changes = response.parse().unwrap();
            let r = &mut changes.records[0];
            let mut sealed = craft_repository_protocol::decode(r.data.as_ref().unwrap()).unwrap();
            sealed[30] ^= 1;
            r.data = Some(encode(&sealed));
            *response = Response::json(200, &changes);
        }
    });
    assert!(matches!(device.pull(&mut space), Err(Error::Tampered(_))));
    assert_eq!(space.seq, 0, "a refused pull moved on");

    // Two records with their data swapped.
    server.tamper(|request, response| {
        if request.path.contains("/changes") {
            let mut changes: Changes = response.parse().unwrap();
            let first = changes.records[0].data.take();
            changes.records[0].data = changes.records[1].data.take();
            changes.records[1].data = first;
            *response = Response::json(200, &changes);
        }
    });
    assert!(matches!(device.pull(&mut space), Err(Error::Tampered(_))));

    // The slot of another space given for this one.
    let other = device.create_space(&account, "cashcraft").unwrap();
    let other_slot =
        server.inner.borrow_mut().handle(Request::get(format!("/v1/spaces/{}/keys", other.keys.space())).token(&token));
    server.tamper(move |request, response| {
        if request.path.ends_with("/keys") && !request.path.contains(other.keys.space()) && request.path != "/v1/keys" {
            *response = other_slot.clone();
        }
    });
    assert!(device.open_space(&account, space.keys.space()).is_err());

    // Key slots that ask for more memory than a device can give are refused before deriving anything.
    server.tamper(|request, response| {
        if request.path == "/v1/keys" && request.method == craft_repository_protocol::Method::Get {
            let text = String::from_utf8(response.body.clone()).unwrap();
            let keys: craft_repository_protocol::Keys = serde_json::from_str(&text).unwrap();
            let ring = String::from_utf8(craft_repository_protocol::decode(&keys.data).unwrap()).unwrap();
            let ring = ring.replace("\"m\":8192", "\"m\":4294967295");
            let keys = craft_repository_protocol::Keys { version: keys.version, data: encode(ring.as_bytes()) };
            *response = Response::json(200, &keys);
        }
    });
    assert!(matches!(device.unlock("p"), Err(Error::Refused(_))));
}

#[test]
fn a_key_slot_of_another_account_does_not_open() {
    let mine = KeyRing::create("p", CHEAP).unwrap().1;
    let theirs = KeyRing::create("p", CHEAP).unwrap().1;
    let space = "0".repeat(32);
    let (keys, slot) = theirs.new_space(&space).unwrap();
    assert!(mine.open_space(&space, &slot).is_err());
    let sealed = seal_record(&keys, "id", b"theirs").unwrap();
    let my_keys = mine.new_space(&space).unwrap().0;
    assert!(open_record(&my_keys, "id", &sealed).is_err());
}

/// Hostile key slots and records: errors, never a panic.
#[test]
fn hostile_sweep() {
    let account = KeyRing::create("p", CHEAP).unwrap().1;
    let keys = account.new_space(&"0".repeat(32)).unwrap().0;
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let samples: [&[u8]; 6] = [b"", b"{}", b"{\"format\":1,\"slots\":[]}", b"{\"format\":2}", b"[1,2,3]", b"\x01"];
    for bytes in samples {
        let _ = KeyRing::from_bytes(bytes).map(|r| r.open_with_passphrase("p"));
        let _ = account.open_space("x", bytes);
        let _ = open_record(&keys, "x", bytes);
        let _ = RecoveryKey::parse(&String::from_utf8_lossy(bytes));
    }
    for _ in 0..2000 {
        let len = (next() % 128) as usize;
        let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        let _ = KeyRing::from_bytes(&bytes);
        let _ = account.open_space("x", &bytes);
        let _ = open_record(&keys, "x", &bytes);
        let _ = RecoveryKey::parse(&String::from_utf8_lossy(&bytes));
    }
}
