use rusqlite::{params, Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    error::Error,
    fs::{DirBuilder, OpenOptions},
    io::Read,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tiny_http::{Header, Method, Request, Response, Server};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const HELP: &str = "Usage: seen claim NAMESPACE KEY [LEASE_SECONDS]
       seen complete NAMESPACE KEY LEASE_TOKEN
       seen release NAMESPACE KEY LEASE_TOKEN
       seen serve [LOOPBACK_IP:PORT]";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    namespace: String,
    key: String,
    lease_seconds: Option<u32>,
    token: Option<String>,
}

#[derive(Clone, Copy)]
enum Action {
    Claim,
    Complete,
    Release,
}

impl Action {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "claim" => Some(Self::Claim),
            "complete" => Some(Self::Complete),
            "release" => Some(Self::Release),
            _ => None,
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("seen: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.is_empty() || args == ["--help"] || args == ["-h"] {
        println!("{HELP}");
        return Ok(());
    }
    match args.as_slice() {
        [command, options @ ..] if command == "serve" && options.len() <= 1 => serve(
            options
                .first()
                .map_or("127.0.0.1:8789", String::as_str)
                .parse()?,
        ),
        [command, namespace, key, extra @ ..] if extra.len() <= 1 => {
            let action = Action::parse(command).ok_or(HELP)?;
            let (lease_seconds, token) = match action {
                Action::Claim => (
                    extra.first().map(|seconds| seconds.parse()).transpose()?,
                    None,
                ),
                _ => (None, extra.first().cloned()),
            };
            let item = Item {
                namespace: namespace.clone(),
                key: key.clone(),
                lease_seconds,
                token,
            };
            validate(action, &item)?;
            println!("{}", apply(&mut open_db()?, action, item)?);
            Ok(())
        }
        _ => Err(HELP.into()),
    }
}

fn open_db() -> Result<Connection> {
    let db = match env::var_os("SEEN_DB") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").ok_or("set HOME or SEEN_DB")?)
            .join(".local/state/seen/seen.db"),
    };
    if let Some(parent) = db.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&db)?;
    let conn = Connection::open(db)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS items (
            namespace TEXT NOT NULL, item_key TEXT NOT NULL, token TEXT, expires INTEGER NOT NULL,
            PRIMARY KEY (namespace, item_key)
        ) WITHOUT ROWID;",
    )?;
    Ok(conn)
}

fn validate(action: Action, item: &Item) -> Result<()> {
    if item.namespace.is_empty()
        || item.namespace.len() > 128
        || item.key.is_empty()
        || item.key.len() > 1024
        || item.namespace.chars().any(char::is_control)
        || item.key.chars().any(char::is_control)
    {
        return Err("namespace and key must contain 1–128 and 1–1024 bytes respectively, without control characters".into());
    }
    match action {
        Action::Claim
            if item.token.is_none()
                && (1..=86_400).contains(&item.lease_seconds.unwrap_or(300)) =>
        {
            Ok(())
        }
        Action::Claim => Err("claim takes a lease of 1–86400 seconds".into()),
        _ if item.lease_seconds.is_none()
            && item.token.as_ref().is_some_and(|token| {
                token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) =>
        {
            Ok(())
        }
        _ => Err("complete and release require the claim's token".into()),
    }
}

fn apply(conn: &mut Connection, action: Action, item: Item) -> Result<Value> {
    let txn = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now: i64 = txn.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
    let response = match action {
        Action::Claim => {
            let expires = now + i64::from(item.lease_seconds.unwrap_or(300));
            let changed = txn.execute(
                "INSERT INTO items (namespace, item_key, token, expires)
                 VALUES (?1, ?2, lower(hex(randomblob(16))), ?3)
                 ON CONFLICT (namespace, item_key) DO UPDATE
                 SET token = excluded.token, expires = excluded.expires
                 WHERE items.token IS NOT NULL AND items.expires <= ?4",
                params![item.namespace, item.key, expires, now],
            )?;
            let (token, expires): (Option<String>, i64) = txn.query_row(
                "SELECT token, expires FROM items WHERE namespace = ?1 AND item_key = ?2",
                params![item.namespace, item.key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            match token {
                None => json!({"status": "already_done"}),
                Some(token) if changed == 1 => {
                    json!({"status": "claimed", "token": token, "expires_at": expires})
                }
                Some(_) => json!({"status": "in_progress", "expires_at": expires}),
            }
        }
        Action::Complete | Action::Release => {
            let complete = matches!(action, Action::Complete);
            let updated = txn.execute(
                "UPDATE items SET token = CASE WHEN ?5 THEN NULL ELSE token END, expires = 0
                 WHERE namespace = ?1 AND item_key = ?2 AND token = ?3 AND expires > ?4",
                params![item.namespace, item.key, item.token, now, complete],
            )?;
            let status = match (updated, complete) {
                (1, true) => "completed",
                (1, false) => "released",
                _ => "stale_lease",
            };
            json!({"status": status})
        }
    };
    txn.commit()?;
    Ok(response)
}

fn serve(address: SocketAddr) -> Result<()> {
    if !address.ip().is_loopback() {
        return Err("seen serve requires a loopback address".into());
    }
    let token = env::var("SEEN_TOKEN").map_err(|_| "set SEEN_TOKEN")?;
    if token.len() < 24 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(
            "SEEN_TOKEN must contain at least 24 printable non-space ASCII characters".into(),
        );
    }
    let expected = format!("Bearer {token}");
    let mut db = open_db()?;
    let server = Server::http(address)?;
    eprintln!("seen listening on {}", server.server_addr());
    for mut request in server.incoming_requests() {
        let (code, body) = http(&mut request, &expected, &mut db);
        let header = Header::from_bytes("Content-Type", "application/json").expect("valid header");
        let response = Response::from_string(body.to_string())
            .with_status_code(code)
            .with_header(header);
        let _ = request.respond(response);
    }
    Ok(())
}

fn http(request: &mut Request, expected: &str, db: &mut Connection) -> (u16, Value) {
    let mut authorization = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv("Authorization"))
        .map(|header| header.value.as_str().as_bytes());
    let authorized = authorization
        .next()
        .is_some_and(|value| bool::from(value.ct_eq(expected.as_bytes())))
        && authorization.next().is_none();
    if !authorized {
        return (401, json!({"error": "unauthorized"}));
    }
    if request.method() != &Method::Post {
        return (405, json!({"error": "use POST"}));
    }
    let Some(action) = request.url().strip_prefix("/").and_then(Action::parse) else {
        return (404, json!({"error": "unknown action"}));
    };
    const MAX_BODY: usize = 8192;
    match request.body_length() {
        Some(length) if length > MAX_BODY => {
            return (413, json!({"error": "request body too large"}))
        }
        None => return (411, json!({"error": "Content-Length required"})),
        _ => {}
    }
    let mut body = Vec::new();
    if request
        .as_reader()
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        return (400, json!({"error": "could not read request"}));
    }
    let Ok(item) = serde_json::from_slice(&body) else {
        return (400, json!({"error": "invalid JSON request"}));
    };
    if let Err(error) = validate(action, &item) {
        return (400, json!({"error": error.to_string()}));
    }
    match apply(db, action, item) {
        Ok(result) => (200, result),
        Err(error) => {
            eprintln!("seen: database operation failed: {error}");
            (503, json!({"error": "database unavailable"}))
        }
    }
}
