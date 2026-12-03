use crate::{unix_seconds, write_json, Result};
use reqwest::{
    blocking::{Client, Response},
    Url,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, io::Read, path::Path};

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    repos: BTreeMap<String, Cursor>,
}

#[derive(Default, Deserialize, Serialize)]
struct Cursor {
    etag: Option<String>,
    seen: Vec<String>,
    next_poll: u64,
    stars: Option<u64>,
    #[serde(default)]
    recent_activity: Vec<Value>,
}

#[derive(Deserialize)]
struct Event {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    actor: Actor,
    created_at: String,
    payload: Value,
}

#[derive(Deserialize)]
struct Actor {
    login: String,
}

pub(super) fn poll(home: &Path, client: &Client, repos: &[String]) -> Result<Value> {
    let mut unique = std::collections::BTreeSet::new();
    for repo in repos {
        let (owner, name) = repo.split_once('/').ok_or("expected OWNER/REPO")?;
        if !valid_segment(owner)
            || !valid_segment(name)
            || !unique.insert(repo.to_ascii_lowercase())
        {
            return Err(format!("invalid or repeated repo: {repo}").into());
        }
    }
    if repos.len() > 12 {
        return Err("watch up to 12 repositories per invocation".into());
    }
    let file = home.join("github-cursors.json");
    let mut saved: Saved = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Saved::default(),
        Err(error) => return Err(error.into()),
    };
    let token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let mut reports = Vec::new();
    for configured_repo in repos {
        let repo = configured_repo.to_ascii_lowercase();
        let cursor = saved.repos.entry(repo.clone()).or_default();
        if unix_seconds() < cursor.next_poll {
            reports.push(json!({
                "repo": repo, "status": "not_due", "stars": cursor.stars, "activity": [],
                "next_poll_unix": cursor.next_poll, "recent_activity": cursor.recent_activity
            }));
            continue;
        }

        let mut metadata = get(
            client,
            Url::parse(&format!("https://api.github.com/repos/{repo}"))?,
            token.as_deref(),
            None,
        )?;
        let meta: Value = json_body(&mut metadata)?;
        let stars = meta["stargazers_count"]
            .as_u64()
            .ok_or("missing GitHub star count")?;
        let star_delta = cursor.stars.map(|previous| stars as i64 - previous as i64);
        let mut events = get(
            client,
            Url::parse(&format!(
                "https://api.github.com/repos/{repo}/events?per_page=100"
            ))?,
            token.as_deref(),
            cursor.etag.as_deref(),
        )?;
        let baseline = cursor.stars.is_none();
        let status = if events.status().as_u16() == 304 {
            "unchanged"
        } else {
            "checked"
        };
        let delay = events
            .headers()
            .get("x-poll-interval")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60)
            .max(60);
        let mut activity = Vec::new();
        if status == "checked" {
            cursor.etag = events
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let events: Vec<Event> = json_body(&mut events)?;
            activity = changes(cursor, &repo, events);
            cursor.recent_activity.extend(activity.iter().cloned());
            cursor
                .recent_activity
                .sort_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()));
            if cursor.recent_activity.len() > 30 {
                cursor
                    .recent_activity
                    .drain(..cursor.recent_activity.len() - 30);
            }
        }
        cursor.stars = Some(stars);
        cursor.next_poll = unix_seconds().saturating_add(delay);
        reports.push(json!({
            "repo": repo, "status": status, "baseline": baseline,
            "stars": stars, "star_delta": star_delta,
            "activity": activity, "recent_activity": cursor.recent_activity
        }));
    }
    write_json(&file, &saved)?;
    Ok(json!({"repos": reports}))
}

fn valid_segment(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
}

fn get(client: &Client, url: Url, token: Option<&str>, etag: Option<&str>) -> Result<Response> {
    let mut request = client
        .get(url)
        .header("accept", "application/vnd.github+json");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(etag) = etag {
        request = request.header("if-none-match", etag);
    }
    let response = request.send().map_err(|error| error.without_url())?;
    if response.status().is_success() || response.status().as_u16() == 304 {
        Ok(response)
    } else {
        Err(format!("GitHub HTTP {}", response.status().as_u16()).into())
    }
}

fn json_body<T: serde::de::DeserializeOwned>(response: &mut Response) -> Result<T> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    response.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err("GitHub response exceeds 4 MiB".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn changes(cursor: &mut Cursor, repo: &str, events: Vec<Event>) -> Vec<Value> {
    let mut activity = Vec::new();
    for event in events.into_iter().rev() {
        if cursor.seen.contains(&event.id) {
            continue;
        }
        cursor.seen.push(event.id);
        let action = event.payload.get("action").and_then(Value::as_str);
        let (kind, item, comment) = match (event.kind.as_str(), action) {
            ("IssueCommentEvent", Some("created")) => ("comment", "issue", "comment"),
            ("PullRequestReviewCommentEvent", Some("created")) => {
                ("review_comment", "pull_request", "comment")
            }
            ("PullRequestEvent", Some("opened" | "reopened" | "closed")) => {
                ("pull_request", "pull_request", "pull_request")
            }
            ("WatchEvent", Some("started")) => ("star", "", ""),
            _ => continue,
        };
        let number = event.payload[item]["number"]
            .as_u64()
            .or_else(|| event.payload["number"].as_u64());
        let url = event.payload[comment]["html_url"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| match kind {
                "pull_request" | "review_comment" => {
                    number.map(|n| format!("https://github.com/{repo}/pull/{n}"))
                }
                "comment" => number.map(|n| format!("https://github.com/{repo}/issues/{n}")),
                "star" => Some(format!("https://github.com/{repo}")),
                _ => None,
            });
        activity.push(json!({
            "kind": kind, "actor": event.actor.login, "action": action,
            "at": event.created_at, "number": number, "url": url,
        }));
    }
    if cursor.seen.len() > 1000 {
        cursor.seen.drain(..cursor.seen.len() - 1000);
    }
    activity
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconstructs_relevant_activity_once_without_comment_bodies() {
        let event = || {
            serde_json::from_value(json!({
            "id":"123","type":"IssueCommentEvent","actor":{"login":"someone"},"created_at":"2026-12-03T09:00:00Z",
            "payload":{"action":"created","issue":{"number":4},"comment":{"html_url":"https://github.com/a/b/issues/4#issuecomment-1","body":"ignored"}}
        })).unwrap()
        };
        let mut cursor = Cursor::default();
        let first = changes(&mut cursor, "a/b", vec![event()]);
        assert_eq!(first[0]["kind"], "comment");
        assert_eq!(first[0]["number"], 4);
        assert!(!first[0].to_string().contains("ignored"));
        assert!(changes(&mut cursor, "a/b", vec![event()]).is_empty());
    }
}
