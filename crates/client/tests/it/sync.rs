use std::collections::BTreeMap;

use craft_repository_client::{AccountKey, Error, Replica, Resolution, Session, Space, SpaceKeys, SyncState, sync};
use craft_repository_protocol::{Changes, Endpoint, Limits, Request, Response};

use crate::{CHEAP, Server};

/// An app's copy of its records, with a rule for conflicts.
#[derive(Default)]
struct Copy {
    items: BTreeMap<String, Vec<u8>>,
    rule: Option<Resolution>,
    conflicts: Vec<String>,
}

impl Replica for Copy {
    fn apply(&mut self, id: &str, data: Option<&[u8]>) -> Result<(), Error> {
        match data {
            Some(d) => self.items.insert(id.to_owned(), d.to_vec()),
            None => self.items.remove(id),
        };
        Ok(())
    }

    fn resolve(&mut self, id: &str, _mine: Option<&[u8]>, _theirs: Option<&[u8]>) -> Result<Resolution, Error> {
        self.conflicts.push(id.to_owned());
        let rule = self.rule.clone().unwrap_or(Resolution::Mine);
        if let Resolution::Merged(data) = &rule {
            self.apply(id, data.as_deref())?;
        }
        Ok(rule)
    }
}

/// A device: its session, its open space, its sync state and its copy.
struct Device {
    session: Session<Server>,
    space: Space,
    state: SyncState,
    copy: Copy,
}

impl Device {
    fn edit(&mut self, id: &str, data: Option<&[u8]>) -> Result<(), Error> {
        self.copy.apply(id, data)?;
        self.state.stage(id, data)
    }

    fn sync(&mut self) -> Result<craft_repository_client::Report, Error> {
        sync(&mut self.session, &mut self.space, &mut self.state, &mut self.copy)
    }
}

fn two_devices(server: &Server, token: &str) -> Result<(Device, Device, AccountKey), Error> {
    let mut first = Session::new(server.clone(), token);
    let (account, _) = first.create_account("p", CHEAP)?;
    let space = first.create_space(&account, "balancecraft")?;
    let id = space.keys.space().to_owned();
    let mut second = Session::new(server.clone(), token);
    let account2 = second.unlock("p")?;
    let space2 = second.open_space(&account2, &id)?;
    let a = Device { session: first, space, state: SyncState::default(), copy: Copy::default() };
    let b = Device { session: second, space: space2, state: SyncState::default(), copy: Copy::default() };
    Ok((a, b, account))
}

fn id() -> Result<String, Error> {
    SpaceKeys::new_record_id()
}

#[test]
fn two_devices_end_with_the_same_records() {
    let (server, token) = Server::new();
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    let (x, y, z) = (id().unwrap(), id().unwrap(), id().unwrap());
    a.edit(&x, Some(b"from a")).unwrap();
    a.edit(&z, Some(b"to delete")).unwrap();
    a.sync().unwrap();
    b.edit(&y, Some(b"from b")).unwrap();
    b.sync().unwrap();
    a.edit(&z, None).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    assert_eq!(a.copy.items, b.copy.items);
    assert!(a.copy.items.contains_key(&x) && a.copy.items.contains_key(&y) && !b.copy.items.contains_key(&z));
    assert_eq!(a.state.pending() + b.state.pending(), 0);
}

#[test]
fn a_record_changed_on_both_devices_is_left_to_the_app() {
    let (server, token) = Server::new();
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    let x = id().unwrap();
    a.edit(&x, Some(b"first")).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    a.edit(&x, Some(b"a's change")).unwrap();
    b.edit(&x, Some(b"b's change")).unwrap();
    a.sync().unwrap();
    b.copy.rule = Some(Resolution::Theirs);
    b.sync().unwrap();
    assert_eq!(b.copy.conflicts, vec![x.clone()]);
    assert_eq!(b.copy.items.get(&x).map(Vec::as_slice), Some(&b"a's change"[..]));

    a.edit(&x, Some(b"a again")).unwrap();
    b.edit(&x, Some(b"b again")).unwrap();
    a.sync().unwrap();
    b.copy.rule = Some(Resolution::Mine);
    b.sync().unwrap();
    a.sync().unwrap();
    assert_eq!(a.copy.items.get(&x).map(Vec::as_slice), Some(&b"b again"[..]), "b's change did not win");
    assert!(a.copy.conflicts.is_empty(), "a saw a conflict it did not have");
}

#[test]
fn a_device_that_wrote_while_another_did_reads_first() {
    let (server, token) = Server::new();
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    let (x, y) = (id().unwrap(), id().unwrap());
    a.edit(&x, Some(b"x")).unwrap();
    b.edit(&y, Some(b"y")).unwrap();
    a.sync().unwrap();
    // b's commit is based on a state without x: the state record makes it read x before writing y.
    let report = b.sync().unwrap();
    assert!(report.received >= 1 && report.sent == 1);
    a.sync().unwrap();
    assert_eq!(a.copy.items, b.copy.items);
}

#[test]
fn a_long_queue_goes_in_several_commits() {
    let limits = Limits { max_commit_records: 4, ..Limits::default() };
    let (server, token) = Server::with_limits(limits);
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    for n in 0..11u8 {
        a.edit(&id().unwrap(), Some(&[n])).unwrap();
    }
    assert_eq!(a.sync().unwrap().sent, 11);
    b.sync().unwrap();
    assert_eq!(a.copy.items, b.copy.items);
}

#[test]
fn the_sync_state_survives_a_restart() {
    let (server, token) = Server::new();
    let (mut a, mut b, account) = two_devices(&server, &token).unwrap();
    a.edit(&id().unwrap(), Some(b"before")).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    let saved = serde_json::to_string(&b.state).unwrap();
    a.edit(&id().unwrap(), Some(b"after")).unwrap();
    a.sync().unwrap();
    let mut session = Session::new(server.clone(), &token);
    let space = session.open_space(&account, a.space.keys.space()).unwrap();
    let mut again = Device { session, space, state: serde_json::from_str(&saved).unwrap(), copy: b.copy };
    let report = again.sync().unwrap();
    assert_eq!(report.received, 1, "a restarted device read again what it had");
    assert_eq!(again.copy.items, a.copy.items);
}

#[test]
fn a_server_that_leaves_out_a_record_is_caught() {
    let (server, token) = Server::new();
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    let (x, y) = (id().unwrap(), id().unwrap());
    a.edit(&x, Some(b"x")).unwrap();
    a.edit(&y, Some(b"y")).unwrap();
    a.sync().unwrap();
    let hidden = y.clone();
    server.tamper(move |request, response| {
        if request.path.contains("/changes") && response.status == 200 {
            let mut changes: Changes = response.parse().unwrap();
            changes.records.retain(|r| r.id != hidden);
            *response = Response::json(200, &changes);
        }
    });
    assert!(matches!(b.sync(), Err(Error::Tampered(_))));
}

#[test]
fn a_server_that_gives_an_older_version_is_caught() {
    let (server, token) = Server::new();
    let (mut a, mut b, _) = two_devices(&server, &token).unwrap();
    let x = id().unwrap();
    a.edit(&x, Some(b"old")).unwrap();
    a.sync().unwrap();
    // The server keeps what it gave for the old version of x.
    let old = server
        .inner
        .borrow_mut()
        .handle(Request::get(format!("/v1/spaces/{}/changes?since=0", a.space.keys.space())).token(&token));
    let old: Changes = old.parse().unwrap();
    let old_x = old.records.into_iter().find(|r| r.id == x).unwrap();
    a.edit(&x, Some(b"new")).unwrap();
    a.sync().unwrap();
    server.tamper(move |request, response| {
        if request.path.contains("/changes") && response.status == 200 {
            let mut changes: Changes = response.parse().unwrap();
            for r in changes.records.iter_mut().filter(|r| r.id == old_x.id) {
                r.data = old_x.data.clone();
            }
            *response = Response::json(200, &changes);
        }
    });
    assert!(matches!(b.sync(), Err(Error::Tampered(_))));
    assert!(b.copy.items.get(&x).is_none_or(|d| d != b"old"), "the old version was taken without a word");
}

#[test]
fn deleting_what_was_never_sent_sends_nothing() {
    let (server, token) = Server::new();
    let (mut a, _, _) = two_devices(&server, &token).unwrap();
    let x = id().unwrap();
    a.edit(&x, Some(b"draft")).unwrap();
    a.edit(&x, None).unwrap();
    let report = a.sync().unwrap();
    assert_eq!(report.sent, 0);
    assert_eq!(a.state.pending(), 0);
}

#[test]
fn ids_that_are_not_record_ids_are_refused() {
    let mut state = SyncState::default();
    assert!(state.stage("../x", Some(b"x")).is_err());
}
