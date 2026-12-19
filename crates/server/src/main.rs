//! `craft-repository-server`: serves the protocol, and makes accounts and tokens.
#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use craft_repository_protocol::Limits;
use craft_repository_server::{Database, add_token, http};
use craft_repository_service::{Failure, Service};

const USAGE: &str = "usage:
  craft-repository-server serve [--listen ADDRESS] [--threads N]
  craft-repository-server account add
  craft-repository-server token add ACCOUNT

The database is CRAFT_REPOSITORY_DATABASE or --database: postgres://… or the path of a SQLite file.
serve listens on 127.0.0.1:8080 by default, in plain HTTP: put a reverse proxy with TLS in front of it.";

/// How often tombstones past the retention are forgotten.
const PURGE_EVERY: Duration = Duration::from_secs(3600);

struct Args {
    words: Vec<String>,
    database: Option<String>,
    listen: String,
    threads: usize,
}

fn parse(mut raw: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        words: Vec::new(),
        database: std::env::var("CRAFT_REPOSITORY_DATABASE").ok(),
        listen: "127.0.0.1:8080".to_owned(),
        threads: 8,
    };
    while let Some(arg) = raw.next() {
        let mut value = || raw.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--database" => args.database = Some(value()?),
            "--listen" => args.listen = value()?,
            "--threads" => {
                args.threads = value()?.parse().map_err(|_| "--threads is a whole number".to_owned())?;
            }
            "-h" | "--help" => return Err(String::new()),
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg}")),
            _ => args.words.push(arg),
        }
    }
    Ok(args)
}

fn report(failure: &Failure) {
    eprintln!("craft-repository-server: {failure}");
}

fn serve(database: Database, listen: &str, threads: usize) -> Result<(), String> {
    let limits = Limits::default();
    // Opening once makes or migrates the tables, and stops here if the database is out of reach.
    database.open().map_err(|f| f.to_string())?;
    let server = tiny_http::Server::http(listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    eprintln!("craft-repository-server: {database:?}, listening on http://{listen}");
    let opener = database.clone();
    let open: Arc<http::Open> = Arc::new(move || Ok(Service::new(opener.open()?, limits).on_failure(report)));
    let workers = http::start(Arc::new(server), threads, limits, Arc::clone(&open));
    std::thread::spawn(move || {
        loop {
            match open().and_then(|mut s| s.purge()) {
                Ok(0) => {}
                Ok(n) => eprintln!("craft-repository-server: forgot {n} tombstones past the retention"),
                Err(f) => report(&f),
            }
            std::thread::sleep(PURGE_EVERY);
        }
    });
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    let database = || {
        args.database
            .as_deref()
            .map(Database::parse)
            .ok_or_else(|| "no database: set CRAFT_REPOSITORY_DATABASE or pass --database".to_owned())
    };
    match words.as_slice() {
        ["serve"] => serve(database()?, &args.listen, args.threads),
        ["account", "add"] => {
            let mut store = database()?.open().map_err(|f| f.to_string())?;
            let account = store.add_account().map_err(|f| f.to_string())?;
            let token = add_token(&mut *store, account).map_err(|f| f.to_string())?;
            println!("account {account}\ntoken {token}");
            Ok(())
        }
        ["token", "add", account] => {
            let account = account.parse().map_err(|_| "ACCOUNT is the number given by account add".to_owned())?;
            let mut store = database()?.open().map_err(|f| f.to_string())?;
            let token = add_token(&mut *store, account).map_err(|f| f.to_string())?;
            println!("token {token}");
            Ok(())
        }
        _ => Err(String::new()),
    }
}

fn main() -> ExitCode {
    match parse(std::env::args().skip(1)).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            if message.is_empty() {
                eprintln!("{USAGE}");
            } else {
                eprintln!("craft-repository-server: {message}\n\n{USAGE}");
            }
            ExitCode::FAILURE
        }
    }
}
