use routine_tools::{stop_child_group, wait_until};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    env,
    error::Error,
    fs::File,
    io::{self, Read},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, ExitCode, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const HELP: &str =
    "Usage: routine run RECIPE.json\nRuns a trusted recipe and reports exceptions as JSON.";
const RECIPE_CAP: u64 = 256 * 1024;
const OUTPUT_CAP: usize = 4096;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    id: String,
    argv: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
    expect: Option<Expectation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expectation {
    #[serde(default)]
    pointer: Option<String>,
    contains: String,
}

#[derive(Serialize)]
struct Report {
    total: usize,
    passed: usize,
    exceptions: Vec<Exception>,
}

#[derive(Serialize)]
struct Exception {
    id: String,
    reason: &'static str,
    exit_code: Option<i32>,
    stdout: Capture,
    stderr: Capture,
}

#[derive(Default, Serialize)]
struct Capture {
    text: String,
    truncated: bool,
}

fn default_timeout() -> u64 {
    30
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("routine: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let path = match args.as_slice() {
        [] => {
            println!("{HELP}");
            return Ok(0);
        }
        [option] if option == "--help" || option == "-h" => {
            println!("{HELP}");
            return Ok(0);
        }
        [verb, path] if verb == "run" => std::fs::canonicalize(path)?,
        _ => return Err(HELP.into()),
    };

    let mut input = Vec::new();
    File::open(&path)?
        .take(RECIPE_CAP + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > RECIPE_CAP {
        return Err("recipe exceeds 256 KiB".into());
    }
    let recipe: Recipe = serde_json::from_slice(&input)?;
    recipe.validate()?;
    let directory = path.parent().expect("canonical recipe directory");
    let mut report = Report {
        total: recipe.steps.len(),
        passed: 0,
        exceptions: Vec::new(),
    };
    for step in recipe.steps {
        if let Some(exception) = execute(step, directory) {
            report.exceptions.push(exception);
        } else {
            report.passed += 1;
        }
    }
    println!("{}", serde_json::to_string(&report)?);
    Ok(u8::from(!report.exceptions.is_empty()))
}

impl Recipe {
    fn validate(&self) -> Result<()> {
        if !(1..=1000).contains(&self.steps.len()) {
            return Err("recipe must contain 1 to 1000 steps".into());
        }
        let mut ids = HashSet::new();
        for step in &self.steps {
            if step.id.is_empty()
                || step.id.len() > 128
                || step.id.chars().any(char::is_control)
                || !ids.insert(&step.id)
            {
                return Err("step IDs must be distinct, nonempty and at most 128 bytes".into());
            }
            if step.argv.is_empty()
                || step.argv[0].is_empty()
                || step.argv.iter().any(|arg| arg.contains('\0'))
            {
                return Err(format!(
                    "step {} must have a valid executable and arguments",
                    step.id
                )
                .into());
            }
            if !(1..=900).contains(&step.timeout_seconds) {
                return Err(
                    format!("step {} timeout must be between 1 and 900 seconds", step.id).into(),
                );
            }
            if let Some(expect) = &step.expect {
                if expect.contains.is_empty()
                    || expect
                        .pointer
                        .as_ref()
                        .is_some_and(|p| !p.is_empty() && !p.starts_with('/'))
                {
                    return Err(format!("step {} has an invalid expectation", step.id).into());
                }
            }
        }
        Ok(())
    }
}

fn execute(step: Step, directory: &Path) -> Option<Exception> {
    let outcome = |reason, code, stdout, stderr| {
        Some(Exception {
            id: step.id.clone(),
            reason,
            exit_code: code,
            stdout,
            stderr,
        })
    };
    let executable = Path::new(&step.argv[0]);
    let executable = if executable.is_relative() && step.argv[0].contains('/') {
        directory.join(executable)
    } else {
        executable.to_owned()
    };
    let mut child = match Command::new(executable)
        .args(&step.argv[1..])
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return outcome(
                "spawn_failed",
                None,
                Capture::default(),
                Capture {
                    text: error.to_string(),
                    truncated: false,
                },
            )
        }
    };
    let deadline = Instant::now() + Duration::from_secs(step.timeout_seconds);
    let stdout = capture(child.stdout.take().expect("piped stdout"));
    let stderr = capture(child.stderr.take().expect("piped stderr"));
    let status = wait_until(&mut child, deadline);
    let status_code = status.as_ref().ok().and_then(|exit| exit.code());
    let stdout = receive(&stdout, deadline);
    let stderr = receive(&stderr, deadline);
    if status.is_err() || stdout.is_err() || stderr.is_err() {
        if status.is_err() {
            // The live child started a new Unix process group. Terminate it
            // and its descendants before reaping the child.
            stop_child_group(&mut child);
        }
        let reason = if Instant::now() >= deadline {
            "timeout"
        } else {
            "capture_failed"
        };
        return outcome(
            reason,
            status_code,
            stdout.unwrap_or_default(),
            stderr.unwrap_or_default(),
        );
    }
    let stdout = stdout.ok()?;
    let stderr = stderr.ok()?;
    if !status.is_ok_and(|value| value.success()) {
        return outcome("nonzero_exit", status_code, stdout, stderr);
    }
    if let Some(expect) = &step.expect {
        let reason = if stdout.truncated {
            Some("output_limit")
        } else {
            let matches = if let Some(pointer) = &expect.pointer {
                serde_json::from_str::<Value>(&stdout.text)
                    .ok()
                    .is_some_and(|value| {
                        value
                            .pointer(pointer)
                            .and_then(Value::as_str)
                            .is_some_and(|value| value.contains(&expect.contains))
                    })
            } else {
                stdout.text.contains(&expect.contains)
            };
            (!matches).then_some("expectation_failed")
        };
        if let Some(reason) = reason {
            return outcome(reason, status_code, stdout, stderr);
        }
    }
    None
}

fn capture(mut reader: impl Read + Send + 'static) -> Receiver<io::Result<Capture>> {
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = send.send((|| {
            let mut result = Capture::default();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    result.text = String::from_utf8_lossy(&bytes).into_owned();
                    return Ok(result);
                }
                let keep = count.min(OUTPUT_CAP - bytes.len());
                bytes.extend_from_slice(&buffer[..keep]);
                result.truncated |= keep < count;
            }
        })());
    });
    receive
}

fn receive(capture: &Receiver<io::Result<Capture>>, deadline: Instant) -> io::Result<Capture> {
    capture
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(io::Error::other)?
}
