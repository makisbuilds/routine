#[path = "beat_github/mod.rs"]
mod github;

use reqwest::{blocking::Client, redirect::Policy, Url};
use routine_tools::{stop_child_group, wait_until};
use serde_json::{json, Value};
use std::{
    env,
    error::Error,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        io::AsRawFd,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HELP: &str = "Usage:
  beat github OWNER/REPO [OWNER/REPO ...]
  beat run NAME TIMEOUT_SECONDS -- COMMAND [ARGS ...]
  beat status NAME

BEAT_HOME sets the state directory. BEAT_PUSH_URL optionally sends Kuma heartbeats.";
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("beat: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.is_empty() || args == ["--help"] || args == ["-h"] {
        println!("{HELP}");
        return Ok(0);
    }
    let home = state_home()?;
    match args.as_slice() {
        [verb, name] if verb == "status" => {
            validate_name(name)?;
            let state = fs::read_to_string(home.join(format!("{name}-status.json")))?;
            let value: Value = serde_json::from_str(&state)?;
            println!("{value}");
            Ok(0)
        }
        [verb, repos @ ..] if verb == "github" && !repos.is_empty() => {
            let client = http_client()?;
            run_job(&home, "github", || {
                let report = github::poll(&home, &client, repos)?;
                println!("{report}");
                let due = report["repos"]
                    .as_array()
                    .is_some_and(|repos| repos.iter().any(|repo| repo["status"] != "not_due"));
                Ok((
                    true,
                    if due { "checked" } else { "not_due" },
                    json!({"github": report}),
                ))
            })
        }
        [verb, name, seconds, delimiter, executable, args @ ..]
            if verb == "run" && delimiter == "--" =>
        {
            validate_name(name)?;
            if name == "github" {
                return Err("github is reserved for the built-in watcher".into());
            }
            let seconds: u64 = seconds.parse()?;
            if !(1..=3600).contains(&seconds) {
                return Err("timeout must be between 1 and 3600 seconds".into());
            }
            run_job(&home, name, || execute(executable, args, seconds))
        }
        _ => Err(HELP.into()),
    }
}

fn execute(executable: &str, args: &[String], seconds: u64) -> Result<(bool, &'static str, Value)> {
    let mut child = Command::new(executable)
        .args(args)
        .env_remove("BEAT_PUSH_URL")
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    match wait_until(&mut child, Instant::now() + Duration::from_secs(seconds)) {
        Ok(status) => Ok((
            status.success(),
            if status.success() {
                "completed"
            } else {
                "nonzero_exit"
            },
            json!({"exit_code": status.code()}),
        )),
        Err(error) => {
            stop_child_group(&mut child);
            if error.kind() == io::ErrorKind::TimedOut {
                Ok((false, "timeout", json!({})))
            } else {
                Err(error.into())
            }
        }
    }
}

fn run_job(
    home: &Path,
    name: &str,
    action: impl FnOnce() -> Result<(bool, &'static str, Value)>,
) -> Result<u8> {
    let Some(_lock) = lock(home.join(format!("{name}.lock")))? else {
        eprintln!("beat: skipped overlapping run for {name}");
        return Ok(3);
    };
    let monitor = env::var("BEAT_PUSH_URL")
        .ok()
        .map(|raw| {
            let url = Url::parse(&raw).map_err(|_| "invalid BEAT_PUSH_URL")?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("invalid BEAT_PUSH_URL");
            }
            Ok(url)
        })
        .transpose()?;
    let started = unix_seconds();
    let status_path = home.join(format!("{name}-status.json"));
    let result = action();
    if matches!(&result, Ok((_, "not_due", _))) {
        return Ok(3);
    }
    let (healthy, reason, details) = match &result {
        Ok((healthy, reason, details)) => (*healthy, *reason, details.clone()),
        Err(_) => (false, "job_error", json!({})),
    };
    let mut report = json!({
        "name": name, "healthy": healthy, "reason": reason, "started_unix": started,
        "finished_unix": unix_seconds(), "details": details, "monitor": "disabled",
    });
    // Persist the local status before reporting success to the remote monitor.
    write_json(&status_path, &report)?;
    if let Some(monitor) = monitor {
        match push(monitor, healthy, reason) {
            Ok(()) => report["monitor"] = json!("sent"),
            Err(_) => {
                report["monitor"] = json!("failed");
                write_json(&status_path, &report)?;
                if let Err(error) = result {
                    eprintln!("beat: {error}");
                }
                return Err("heartbeat delivery failed; job outcome saved".into());
            }
        }
        write_json(&status_path, &report)?;
    }
    result?;
    Ok(u8::from(!healthy))
}

fn push(mut url: Url, healthy: bool, reason: &str) -> Result<()> {
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "status" && key != "msg")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    url.query_pairs_mut()
        .extend_pairs(retained)
        .append_pair("status", if healthy { "up" } else { "down" })
        .append_pair("msg", reason);
    let response = http_client()?
        .get(url)
        .send()
        .map_err(|error| error.without_url())?;
    if !response.status().is_success() {
        return Err("heartbeat endpoint rejected the push".into());
    }
    // Kuma can report a failed push in an HTTP 200 JSON body.
    let response: Value = response.json().map_err(|error| error.without_url())?;
    if response["ok"] != true {
        return Err("Kuma did not confirm the push".into());
    }
    Ok(())
}

pub(crate) fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent("routine-beat/0.1")
        .timeout(Duration::from_secs(12))
        .connect_timeout(Duration::from_secs(4))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .build()?)
}

fn state_home() -> Result<PathBuf> {
    let path = if let Some(path) = env::var_os("BEAT_HOME") {
        PathBuf::from(path)
    } else {
        PathBuf::from(env::var_os("HOME").ok_or("set BEAT_HOME or HOME")?).join(".local/state/beat")
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    Ok(path)
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 80
        || !name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
    {
        return Err("job name must use letters, digits, underscores, or hyphens".into());
    }
    Ok(())
}

fn lock(path: PathBuf) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    // SAFETY: file remains alive for the duration of the nonblocking call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error.into())
    }
}

pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
