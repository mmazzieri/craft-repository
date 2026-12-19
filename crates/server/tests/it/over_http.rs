//! The server over HTTP, as the apps reach it.

use std::io::Read;
use std::sync::Arc;

use craft_repository_conformance::{Fixture, Running};
use craft_repository_protocol::{Endpoint, ErrorBody, JSON, Limits, Method, OCTETS, Request, Response, code};
use craft_repository_server::http::{self, Open};
use craft_repository_service::{Failure, Service};
use tiny_http::Server;

use super::{Db, accounts, passes};

/// A client of the protocol over HTTP.
struct Http {
    base: String,
    agent: ureq::Agent,
}

impl Http {
    fn new(base: String) -> Self {
        let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        Self { base, agent }
    }
}

impl Endpoint for Http {
    fn handle(&mut self, request: Request) -> Response {
        let url = format!("{}{}", self.base, request.path);
        let auth = request.token.as_ref().map(|t| format!("Bearer {t}"));
        let sent = match request.method {
            Method::Get | Method::Delete => {
                let mut builder =
                    if request.method == Method::Get { self.agent.get(&url) } else { self.agent.delete(&url) };
                if let Some(auth) = &auth {
                    builder = builder.header("Authorization", auth);
                }
                builder.call()
            }
            Method::Post | Method::Put => {
                let mut builder =
                    if request.method == Method::Post { self.agent.post(&url) } else { self.agent.put(&url) };
                if let Some(auth) = &auth {
                    builder = builder.header("Authorization", auth);
                }
                builder.send(&request.body[..])
            }
        };
        match sent {
            Ok(mut answer) => {
                let status = answer.status().as_u16();
                let octets = answer.headers().get("content-type").is_some_and(|v| v.as_bytes() == OCTETS.as_bytes());
                let body = answer.body_mut().with_config().limit(1 << 30).read_to_vec().unwrap_or_default();
                Response { status, content_type: if octets { OCTETS } else { JSON }, body }
            }
            // Not a status any server gives: the suite reports it.
            Err(e) => Response::error(599, "transport", &e.to_string()),
        }
    }
}

/// A server on a port of this computer, stopped at the end of the test.
struct Listening {
    server: Arc<Server>,
    base: String,
}

impl Listening {
    fn start(open: Arc<Open>) -> Result<Self, String> {
        let server = Arc::new(Server::http("127.0.0.1:0").map_err(|e| e.to_string())?);
        let port = server.server_addr().to_ip().ok_or("not an IP address")?.port();
        http::start(Arc::clone(&server), 4, Limits::default(), open);
        Ok(Self { server, base: format!("http://127.0.0.1:{port}") })
    }

    fn on(db: &Db) -> Result<Self, String> {
        let database = db.database();
        Self::start(Arc::new(move || Ok(Service::new(database.open()?, Limits::default()))))
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

struct OverHttp<'a> {
    db: &'a Db,
    listening: Listening,
}

impl Fixture for OverHttp<'_> {
    fn start(&mut self) -> Result<Running, String> {
        let mut store = self.db.database().open().map_err(|f| f.0)?;
        let (alice, bob) = accounts(&mut store)?;
        Ok(Running { endpoint: Box::new(Http::new(self.listening.base.clone())), alice, bob })
    }
}

#[test]
fn the_server_passes_the_conformance_suite_over_http() {
    for db in Db::all().unwrap() {
        let listening = Listening::on(&db).unwrap();
        passes(&mut OverHttp { db: &db, listening });
    }
}

/// A database out of reach gives 503 `unavailable`, without its error, which can name the database.
#[test]
fn a_failing_database_answers_unavailable_without_its_error() {
    let listening =
        Listening::start(Arc::new(|| Err(Failure("connection to db.internal:5432 refused".to_owned())))).unwrap();
    let response = Http::new(listening.base.clone()).handle(Request::get("/v1/spaces").token("t"));
    assert_eq!(response.status, 503);
    let body: ErrorBody = response.parse().unwrap();
    assert_eq!(body.error, code::UNAVAILABLE);
    assert!(!String::from_utf8_lossy(&response.body).contains("db.internal"));
}

#[test]
fn bodies_over_the_limits_and_other_methods_are_refused() {
    let db = Db::Sqlite(super::TempFile::new());
    let listening = Listening::on(&db).unwrap();
    let limits = Limits::default();
    let cap = limits.max_blob_bytes.max(limits.max_commit_bytes * 2 + (1 << 20));
    let huge = vec![b'x'; usize::try_from(cap).unwrap() + 1];
    let response = Http::new(listening.base.clone()).handle(Request::post("/v1/spaces").token("t").body(huge));
    assert_eq!(response.status, 413);

    let mut patched = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent()
        .run(ureq::http::Request::patch(format!("{}/v1/info", listening.base)).body(()).unwrap())
        .unwrap();
    assert_eq!(patched.status().as_u16(), 405);
    let mut text = String::new();
    patched.body_mut().as_reader().read_to_string(&mut text).unwrap();
    assert!(text.contains(code::METHOD_NOT_ALLOWED));
}
