use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "routine-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn recipe(&self, steps: Vec<Value>) -> PathBuf {
        let path = self.0.join("recipe.json");
        fs::write(&path, json!({"steps": steps}).to_string()).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn routine_sends_only_exceptions_forward() {
    let scratch = Scratch::new();
    let steps = (0..100).map(|index| {
        let state = if index == 41 { "inactive" } else { "active" };
        json!({
            "id": format!("service-{index}"),
            "argv": ["printf", "%s", json!({"result":{"stdout":format!("ActiveState={state}\n")}}).to_string()],
            "expect": {"pointer":"/result/stdout","contains":"ActiveState=active\n"},
        })
    }).collect();
    let path = scratch.recipe(steps);
    let output = Command::new(env!("CARGO_BIN_EXE_routine"))
        .arg("run")
        .arg(path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total"], 100);
    assert_eq!(report["passed"], 99);
    assert_eq!(report["exceptions"].as_array().unwrap().len(), 1);
    assert_eq!(report["exceptions"][0]["id"], "service-41");
    assert_eq!(report["exceptions"][0]["reason"], "expectation_failed");
    assert!(output.stdout.len() < 500);
}

#[test]
fn routine_bounds_a_timed_out_command_and_runs_the_next_check() {
    let scratch = Scratch::new();
    let path = scratch.recipe(vec![
        json!({"id":"slow","argv":["sleep","30"],"timeout_seconds":1}),
        json!({"id":"fast","argv":["true"]}),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_routine"))
        .arg("run")
        .arg(path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["passed"], 1);
    assert_eq!(report["exceptions"][0]["reason"], "timeout");
}

#[test]
fn askai_makes_one_call_keeps_cloud_credentials_local_and_prints_json() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut input = BufReader::new(&mut stream);
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "));
        let mut length = None;
        loop {
            line.clear();
            input.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            let normal = line.to_ascii_lowercase();
            assert!(!normal.starts_with("authorization:"));
            if let Some(value) = normal.strip_prefix("content-length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        input.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], "fixture-model");
        assert_eq!(
            request["messages"][1]["content"],
            "backup: failed to finish\n"
        );
        assert_eq!(request["response_format"]["type"], "json_object");
        let result = json!({
            "notify":true, "subject":"Backup failed", "summary":"The backup did not finish."
        });
        let response = json!({
            "choices":[{"finish_reason":"stop","message":{"content": result.to_string()}}],
            "usage":{"prompt_tokens":50,"completion_tokens":20,"total_tokens":70}
        })
        .to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_askai"))
        .args([
            "--model",
            "fixture-model",
            "--prompt",
            "Check the backup",
            "--triage",
            "--usage",
        ])
        .env("OPENAI_BASE_URL", format!("http://{address}/v1"))
        .env("OPENAI_API_KEY", "mock-cloud-credential")
        .env_remove("ASKAI_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"backup: failed to finish\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    server.join().unwrap();
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["notify"], true);
    let usage: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(usage["usage"]["total_tokens"], 70);
}

#[test]
fn seen_allows_one_concurrent_claim_and_remembers_completion() {
    let scratch = Scratch::new();
    let invoke = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_seen"));
        command.env("SEEN_DB", scratch.0.join("seen.db"));
        command
    };
    let workers: Vec<_> = (0..8)
        .map(|_| {
            invoke()
                .args(["claim", "gmail/inbox", "message-id"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outcomes: Vec<Value> = workers
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            serde_json::from_slice(&output.stdout).unwrap()
        })
        .collect();
    let mut claims = outcomes.iter().filter(|row| row["status"] == "claimed");
    let token = claims.next().unwrap()["token"].as_str().unwrap();
    assert_eq!(claims.count(), 0);
    assert_eq!(
        outcomes
            .iter()
            .filter(|row| row["status"] == "in_progress")
            .count(),
        7
    );
    let execute = |args: &[&str]| {
        let output = invoke().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(
        execute(&["release", "gmail/inbox", "message-id", token])["status"],
        "released"
    );
    let new_claim = execute(&["claim", "gmail/inbox", "message-id"]);
    assert_eq!(new_claim["status"], "claimed");
    assert_eq!(
        execute(&["complete", "gmail/inbox", "message-id", token])["status"],
        "stale_lease"
    );
    let new_token = new_claim["token"].as_str().unwrap();
    assert_eq!(
        execute(&["complete", "gmail/inbox", "message-id", new_token])["status"],
        "completed"
    );
    assert_eq!(
        execute(&["claim", "gmail/inbox", "message-id"])["status"],
        "already_done"
    );
}

#[test]
fn beat_reports_healthy_and_failed_runs_to_a_push_monitor() {
    let scratch = Scratch::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for (status, reason) in [("up", "completed"), ("down", "nonzero_exit")] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            assert_eq!(
                line,
                format!("GET /api/push/fixture?status={status}&msg={reason} HTTP/1.1\r\n")
            );
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{{\"ok\":true}}").unwrap();
        }
    });
    let beat = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_beat"));
        command.env("BEAT_HOME", &scratch.0).env(
            "BEAT_PUSH_URL",
            format!("http://{address}/api/push/fixture"),
        );
        command
    };
    for (program, code) in [("true", 0), ("false", 1)] {
        let run = beat()
            .args([
                "run",
                "test",
                "3",
                "--",
                "sh",
                "-c",
                "test -z \"${BEAT_PUSH_URL+x}\" || exit 9; exec \"$1\"",
                "sh",
                program,
            ])
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(code), "{run:?}");
        let status = beat().args(["status", "test"]).output().unwrap();
        let body: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(body["monitor"], "sent");
        assert_eq!(body["details"]["exit_code"], code);
        assert_eq!(body["healthy"], code == 0);
    }
    server.join().unwrap();
}
