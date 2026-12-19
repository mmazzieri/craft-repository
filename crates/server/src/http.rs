//! HTTP in front of a `Service`: each worker thread has its own connection to the database and answers one request
//! at a time.

use std::io::Read;
use std::sync::Arc;
use std::thread::JoinHandle;

use craft_repository_protocol::{Endpoint, Limits, Method, Request, Response, code};
use craft_repository_service::{Failure, Service, Store};
use tiny_http::{Header, Server};

pub type Shared = Box<dyn Store + Send>;

/// Makes the service of a worker: a new connection to the database.
pub type Open = dyn Fn() -> Result<Service<Shared>, Failure> + Send + Sync;

/// The largest body any route reads: a blob, or a commit with its base64.
fn body_cap(limits: &Limits) -> u64 {
    limits.max_blob_bytes.max(limits.max_commit_bytes.saturating_mul(2).saturating_add(1 << 20))
}

fn method(method: &tiny_http::Method) -> Option<Method> {
    match method {
        tiny_http::Method::Get => Some(Method::Get),
        tiny_http::Method::Post => Some(Method::Post),
        tiny_http::Method::Put => Some(Method::Put),
        tiny_http::Method::Delete => Some(Method::Delete),
        _ => None,
    }
}

fn bearer(request: &tiny_http::Request) -> Option<String> {
    let header = request.headers().iter().find(|h| h.field.equiv("Authorization"))?;
    let value = header.value.as_str();
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_owned())
}

/// Reads the request; an answer instead if it cannot be passed on.
fn read(request: &mut tiny_http::Request, limits: &Limits) -> Result<Request, Response> {
    let Some(method) = method(request.method()) else {
        return Err(Response::error(405, code::METHOD_NOT_ALLOWED, "method not allowed"));
    };
    let cap = body_cap(limits);
    if request.body_length().is_some_and(|n| n as u64 > cap) {
        return Err(Response::error(413, code::TOO_LARGE, "body over the limits"));
    }
    let mut body = Vec::new();
    request
        .as_reader()
        .take(cap.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|_| Response::error(400, code::BAD_REQUEST, "the body could not be read"))?;
    if body.len() as u64 > cap {
        return Err(Response::error(413, code::TOO_LARGE, "body over the limits"));
    }
    Ok(Request { method, path: request.url().to_owned(), token: bearer(request), body })
}

fn unavailable() -> Response {
    Response::error(503, code::UNAVAILABLE, "the server cannot answer now; try again later")
}

fn answer(request: tiny_http::Request, response: Response) {
    let mut out = tiny_http::Response::from_data(response.body).with_status_code(response.status);
    if let Ok(header) = Header::from_bytes("Content-Type", response.content_type) {
        out = out.with_header(header);
    }
    // A client that went away is not an error of the server.
    let _ = request.respond(out);
}

fn work(server: &Server, open: &Open, limits: Limits) {
    let mut service = None;
    while let Ok(mut request) = server.recv() {
        let response = match read(&mut request, &limits) {
            Err(response) => response,
            Ok(protocol_request) => {
                if service.is_none() {
                    service = open().map_err(|f| eprintln!("craft-repository-server: {f}")).ok();
                }
                match service.as_mut() {
                    Some(service) => service.handle(protocol_request),
                    None => unavailable(),
                }
            }
        };
        answer(request, response);
    }
}

/// Starts `threads` workers on the server; they stop when the server is unblocked.
pub fn start(server: Arc<Server>, threads: usize, limits: Limits, open: Arc<Open>) -> Vec<JoinHandle<()>> {
    (0..threads.max(1))
        .map(|_| {
            let server = Arc::clone(&server);
            let open = Arc::clone(&open);
            std::thread::spawn(move || work(&server, &*open, limits))
        })
        .collect()
}
