# Routine tools

Run the checks in code. Ask a model about the exceptions.

One local Rust project builds four independent commands for Linux and macOS:

- **`beat`** runs a monitored job or checks GitHub for comments, pull requests, and stars.
- **`seen`** deduplicates work across CLI or HTTP callers using a local SQLite file.
- **`routine`** runs an operator-reviewed JSON recipe and emits an exception report. It makes no model calls.
- **`askai`** reads a UTF-8 stream, submits one request to an OpenAI-compatible Chat Completions endpoint, and prints one JSON object.

## Install

Use Rust 1.94 or later on Linux or macOS. Install only the GitHub watcher:

```sh
cargo install --locked --git https://github.com/makisbuilds/routine --tag v0.1.0 --bin beat
```

Clone the repo and run `cargo build --release --locked` to build all four tools.

The executables are `beat`, `seen`, `routine`, and `askai` under `target/release/`. Use their paths directly or add them to your PATH.

## Watch GitHub or wrap a scheduled job

```sh
beat github makisbuilds/park-work makisbuilds/agent-ssh
beat status github
```

The first GitHub check shows available recent activity. Later checks report new events and star count changes and retain up to 30 relevant recent events per repository in the status report. It checks the latest 100 entries of GitHub's Events feed, which can lag by hours. Public repos work without a token. Pass up to 12 explicit repositories and rerun the same list on each tick.

Install a single crontab line on Linux using the binary's absolute path.

```cron
*/15 * * * * /path/to/beat github owner/repo owner/another-repo
```

`beat` keeps a local status file and skips overlapping runs. `beat run` stops the command's process group after the chosen timeout. Commands that create a separate process group need their own timeout. When wrapping Routine, allow enough time for the recipe's per-check timeouts. State defaults to `~/.local/state/beat` and can be set with `BEAT_HOME`. Exit codes are 0 for success, 1 for job failure, 2 for a CLI or delivery error, and 3 for a skipped run.

For a dead-man alert, configure a Uptime Kuma Push monitor on a separate host. Set its expiry comfortably above the job interval and give the job its push URL through `BEAT_PUSH_URL`. Completed jobs push `up` and failed jobs push `down`. A stopped scheduler or unreachable runner sends no heartbeat, so Kuma raises the missed-heartbeat alert.

## Deduplicate a workflow

```sh
seen claim gmail/account-a/inbox MESSAGE_ID
seen complete gmail/account-a/inbox MESSAGE_ID LEASE_TOKEN
```

Process only a `claimed` result and carry its token into `complete`. Skip `in_progress` and `already_done`. Call `release` with the token on a recoverable failure, or let the lease expire. Leases default to 300 seconds. Completed IDs stay in the local SQLite file at `~/.local/state/seen/seen.db`, overridable with `SEEN_DB`. Use Gmail's immutable message ID and a namespace that identifies the account and workflow. If a worker crashes after an external action but before completion, a retry may repeat that action. Use the same idempotency key at the destination when supported.

For n8n on the same machine, start `seen serve` with a random `SEEN_TOKEN` of at least 24 characters and use an HTTP Request node. The default listener is `127.0.0.1:8789`. Send JSON `{"namespace":"gmail/account-a/inbox","key":"MESSAGE_ID"}` to `POST /claim` with a bearer credential. Send the same fields plus `token` to `POST /complete` or `POST /release`. For a separate n8n host or container, put an authenticated TLS proxy in front of the loopback listener.

## Run a recipe

```sh
target/release/routine run examples/checks.json
```

The fixture has one healthy check and one exception. A recipe is an object with a `steps` array. Each step has an `id` and an `argv` array. Steps run sequentially from the directory containing the recipe. The optional `timeout_seconds` defaults to 30 seconds. A successful check can also require an output substring. Use a JSON Pointer when the command returns JSON:

```json
{
  "id": "api-service",
  "argv": ["agent-ssh", "call", "/path/to/agent.sock", "service.status"],
  "expect": {"pointer": "/result/stdout", "contains": "ActiveState=active\n"}
}
```

The report has `total`, `passed`, and `exceptions` fields. Successful check output is omitted. Exceptions include the step ID, reason, exit code if known, and up to 4 KiB of each output stream, with truncation markers. Routine returns 0 for a clean run, 1 when it found exceptions, or 2 for invalid input or another CLI error.

A recipe runs commands with the invoking user's permissions. Review it before running it and use an isolated environment for work that needs a permission boundary. Routine passes command arguments directly. Shell behavior is available if you explicitly select a shell as the executable.

## Ask about a log

Set `OPENAI_API_KEY` and `OPENAI_MODEL` for OpenAI, or pass a model with `--model`. For a compatible provider, set `OPENAI_BASE_URL` to its API base and use `ASKAI_API_KEY` if it needs a key. The cloud key is used for the OpenAI host only. Local plain HTTP is available on a numeric loopback address.

```sh
tail -n 120 backup.log |
  askai --triage --usage --prompt 'Notify me about failed, incomplete, or skipped backups. Summarise the evidence.'
```

`--triage` requires exactly three fields: a boolean `notify` and the strings `subject` and `summary`. `--usage` prints the provider's usage counters to stderr when available. Input is limited to 64 KiB, and invalid, refused, or incomplete responses exit 2 with a diagnostic on stderr. Stdout contains the JSON result on success. Choose a model that supports Chat Completions JSON mode and the completion-token limit. Send only input you intend to share with the configured provider.

## Ask a yes/no question

```sh
tail -n 120 backup.log | askai decide 'Did the backup fail?'
```

The result contains `decision` and `evidence`. Branch on `yes`, `no`, or `unknown`. Route `unknown` for review when a decision matters. API and schema errors exit 2 and produce no decision. A model can still misread the evidence.

## Notify only when needed

This Bash example requires `jq` and a configured `sendmail`. Set the recipient yourself. The email subject and recipient come from the operator, and the model supplies the body.

```bash
set -euo pipefail
recipient='ops@example.com'
triage=$(tail -n 120 backup.log | askai --triage --prompt \
  'Notify me about failed, incomplete, or skipped backups. Summarise the evidence.')
if jq -e '.notify == true' <<<"$triage" >/dev/null; then
  {
    printf 'Subject: Backup needs attention\n\n'
    jq -r '.summary' <<<"$triage"
  } | sendmail -i "$recipient"
fi
```

For deterministic checks, write the Routine report to a file, accept exit 1 as an exception report, and call `askai` only if `.exceptions | length > 0`. Clean runs need zero model calls. With exceptions, the model sees the report instead of every successful check's output.

## Verify

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The tests cover exception filtering, timeouts, concurrent deduplication, decision validation, and loopback fixtures for model and monitor requests. They require no model API key or email service.

## License

[MIT](LICENSE).
