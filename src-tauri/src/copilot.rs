//! Reports active GitHub Copilot CLI/agent chats to a local ActivityWatch server as heartbeats, one bucket (`chat_1`, `chat_2`, ...) per concurrently active chat.
//! A chat counts as active while its event log was written within `ACTIVE_WINDOW`, so it stays active as long as
//! you or the agent keep the conversation going.

use crate::activity::Bucket;
use reqwest::blocking::Client;
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
};

const POLL: Duration = Duration::from_secs(5);
const ACTIVE_WINDOW: Duration = Duration::from_secs(5 * 60);

fn sessions_dir() -> Option<PathBuf> {
    env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")).map(|h| PathBuf::from(h).join(".copilot").join("session-state"))
}

fn yaml_value(yaml: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    let line = yaml.lines().find_map(|l| l.strip_prefix(&prefix))?;
    Some(line.trim().trim_matches(|c| c == '"' || c == '\'').to_owned()).filter(|v| !v.is_empty())
}

struct Chat {
    title: String,
    repository: Option<String>,
    branch: Option<String>,
}

fn read_chat(dir: &Path) -> Chat {
    let yaml = fs::read_to_string(dir.join("workspace.yaml")).unwrap_or_default();
    let folder = yaml_value(&yaml, "cwd").and_then(|c| Path::new(&c).file_name().map(|n| n.to_string_lossy().into_owned()));
    let title = yaml_value(&yaml, "name").or_else(|| yaml_value(&yaml, "summary")).or(folder)
        .unwrap_or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    Chat { title, repository: yaml_value(&yaml, "repository"), branch: yaml_value(&yaml, "branch") }
}

fn is_active(dir: &Path, now: SystemTime) -> bool {
    fs::metadata(dir.join("events.jsonl")).and_then(|m| m.modified()).ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age <= ACTIVE_WINDOW)
}

pub fn spawn() {
    let Some(root) = sessions_dir() else { return };
    thread::spawn(move || {
        let client = Client::builder().timeout(Duration::from_secs(3)).build().expect("http client");
        let host = env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
        // Lane `n` reports to bucket `chat_n`; a chat keeps its lane while active so its heartbeats merge.
        let mut lanes: Vec<(Option<String>, Bucket)> = Vec::new();
        loop {
            let now = SystemTime::now();
            let active: Vec<(String, PathBuf)> = fs::read_dir(&root).into_iter().flatten().flatten()
                .filter(|e| e.path().is_dir() && is_active(&e.path(), now))
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect();
            for (owner, _) in lanes.iter_mut() {
                if owner.as_ref().is_some_and(|id| !active.iter().any(|(a, _)| a == id)) { *owner = None; }
            }
            for (id, dir) in &active {
                let lane = match lanes.iter().position(|(owner, _)| owner.as_ref() == Some(id)) {
                    Some(lane) => lane,
                    None => {
                        let free = lanes.iter().position(|(owner, _)| owner.is_none()).unwrap_or_else(|| {
                            lanes.push((None, Bucket::with_id(format!("aw-copilot-chat_{}_{host}", lanes.len() + 1), "copilot.chat")));
                            lanes.len() - 1
                        });
                        lanes[free].0 = Some(id.clone());
                        free
                    }
                };
                let chat = read_chat(dir);
                lanes[lane].1.heartbeat(&client, json!({ "status": "active", "title": chat.title, "repository": chat.repository, "branch": chat.branch, "session": id }));
            }
            thread::sleep(POLL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::yaml_value;

    #[test]
    fn reads_plain_and_quoted_values() {
        let yaml = "id: x\nname: \"My chat\"\nbranch: master\nsummary:\n";
        assert_eq!(yaml_value(yaml, "name").as_deref(), Some("My chat"));
        assert_eq!(yaml_value(yaml, "branch").as_deref(), Some("master"));
        assert_eq!(yaml_value(yaml, "summary"), None);
    }
}
