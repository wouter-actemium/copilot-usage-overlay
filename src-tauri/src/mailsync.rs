//! Two-way sync between flagged Outlook mails and Notion, without Microsoft Graph:
//!
//! * a Power Automate flow appends every flagged mail to a table in `FlaggedMailList.xlsx` on OneDrive;
//!   each new row becomes a Notion to-do whose body holds the mail text;
//! * when such a to-do is completed in Notion, its mail id is written to `CompletedMails.xlsx`; a second
//!   flow (triggered by that file changing) marks the mail as complete in Outlook.
//!
//! Needs `NOTION_TOKEN` and `NOTION_DATABASE_ID`. `FLAGGED_MAILS_XLSX` and `MAIL_COMPLETIONS_XLSX`
//! override the default locations inside the OneDrive Documents folder.

use calamine::{open_workbook_auto, Reader};
use chrono::Local;
use reqwest::{blocking::Client, Method};
use rusqlite::{params, Connection};
use rust_xlsxwriter::{Table, TableColumn, Workbook};
use serde_json::{json, Value};
use std::{collections::HashMap, env, fs, path::PathBuf, thread, time::Duration};
use tauri::AppHandle;

const TICK: Duration = Duration::from_secs(60);
/// A completion stays in the file long enough for the flow to run, then is dropped on the next write.
const COMPLETION_TTL_MS: i64 = 60 * 60 * 1000;
/// Notion rejects rich text above 2000 characters and more than 100 children per request.
const MAX_TEXT: usize = 1900;
const MAX_BLOCKS: usize = 95;
const PRIORITY: &str = "Nieuw";

const PENDING: i64 = 0;
const COMPLETED: i64 = 1;
const ABANDONED: i64 = 2;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS mail_sync (
    mail_id TEXT PRIMARY KEY, page_id TEXT NOT NULL, state INTEGER NOT NULL DEFAULT 0, completed_at INTEGER);";

struct Config {
    token: String,
    database: String,
    flagged: PathBuf,
    completions: PathBuf,
}

fn env_var(name: &str) -> Option<String> {
    env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

impl Config {
    fn load() -> Option<Self> {
        let documents = env_var("OneDriveCommercial").or_else(|| env_var("OneDrive")).map(|d| PathBuf::from(d).join("Documents"));
        let path = |name: &str, default: &str| env_var(name).map(PathBuf::from).or_else(|| documents.as_ref().map(|d| d.join(default)));
        Some(Self {
            token: env_var("NOTION_TOKEN")?,
            database: env_var("NOTION_DATABASE_ID")?,
            flagged: path("FLAGGED_MAILS_XLSX", "FlaggedMailList.xlsx")?,
            completions: path("MAIL_COMPLETIONS_XLSX", r"MailCompletions\CompletedMails.xlsx")?,
        })
    }
}

struct FlaggedMail {
    id: String,
    subject: String,
    from: String,
    received: String,
    link: String,
    body: String,
}

/// Reads a copy of the file, so OneDrive or Excel holding it open never matters.
fn read_flagged(path: &PathBuf) -> Result<Vec<FlaggedMail>, String> {
    let copy = env::temp_dir().join("copilot-overlay-flagged-mails.xlsx");
    fs::copy(path, &copy).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut workbook = open_workbook_auto(&copy).map_err(|e| e.to_string())?;
    let range = workbook.worksheet_range_at(0).ok_or("workbook has no sheets")?.map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&copy);

    let mut rows = range.rows();
    let headers: HashMap<String, usize> = rows.next().ok_or("empty sheet")?.iter().enumerate().map(|(i, c)| (c.to_string().to_lowercase(), i)).collect();
    let column = |name: &str| headers.get(name).copied();
    let id_column = column("id").ok_or("the table needs an Id column")?;
    let cell = |row: &[calamine::Data], index: Option<usize>| index.and_then(|i| row.get(i)).map(|c| c.to_string().trim().to_owned()).unwrap_or_default();
    Ok(rows.map(|row| FlaggedMail {
        id: cell(row, Some(id_column)),
        subject: cell(row, column("subject")),
        from: cell(row, column("from")),
        received: cell(row, column("received")),
        link: cell(row, column("link")),
        body: row.get(column("body").unwrap_or(usize::MAX)).map(|c| c.to_string()).unwrap_or_default(),
    }).filter(|m| !m.id.is_empty()).collect())
}

fn paragraph(text: &str, link: Option<&str>) -> Value {
    let mut content = json!({ "content": text });
    if let Some(url) = link { content["link"] = json!({ "url": url }); }
    json!({ "object": "block", "type": "paragraph", "paragraph": { "rich_text": [{ "text": content }] } })
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Splits mail text into paragraphs that fit a Notion text block.
fn body_blocks(body: &str) -> Vec<Value> {
    let mut blocks = Vec::new();
    let text = if body.contains('<') {
        html2text::from_read(body.as_bytes(), 100).unwrap_or_else(|_| body.to_string())
    } else {
        body.to_string()
    };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let chars: Vec<char> = line.chars().collect();
        for chunk in chars.chunks(MAX_TEXT) {
            blocks.push(paragraph(&chunk.iter().collect::<String>(), None));
        }
    }
    blocks
}

/// How the Notion database expresses "done".
enum Completion {
    Status { property: String, done: Vec<String> },
    Checkbox { property: String },
}

struct Notion {
    client: Client,
    token: String,
    database: String,
}

impl Notion {
    fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut request = self.client.request(method, format!("https://api.notion.com/v1/{path}"))
            .bearer_auth(&self.token).header("Notion-Version", "2022-06-28");
        if let Some(body) = body { request = request.json(&body); }
        let response = request.send().map_err(|e| format!("Notion: {e}"))?;
        let status = response.status();
        let value: Value = response.json().map_err(|e| format!("Notion: unexpected response ({e})"))?;
        if status.is_success() { Ok(value) } else { Err(format!("Notion {status}: {}", value["message"].as_str().unwrap_or("request failed"))) }
    }

    fn schema(&self) -> Result<(String, Completion, Option<(String, Value)>), String> {
        let database = self.call(Method::GET, &format!("databases/{}", self.database), None)?;
        let properties = database["properties"].as_object().ok_or("Notion: database has no properties")?;
        let is_priority = |name: &str| name.eq_ignore_ascii_case("priority");
        let named = |kind: &str| properties.iter().filter(|(n, p)| p["type"] == kind && !is_priority(n)).map(|(name, p)| (name.clone(), p.clone())).collect::<Vec<_>>();
        let title = named("title").into_iter().next().ok_or("Notion: database has no title property")?.0;
        let priority = properties.iter().find(|(n, _)| is_priority(n)).and_then(|(name, p)| {
            let kind = p["type"].as_str()?;
            let option = json!({ "name": PRIORITY });
            let value = match kind {
                "select" | "status" => json!({ kind: option }),
                "multi_select" => json!({ kind: [option] }),
                _ => return None,
            };
            Some((name.clone(), value))
        });

        if let Some(name) = properties.iter().find(|(n, p)| n.eq_ignore_ascii_case("status") && matches!(p["type"].as_str(), Some("status" | "select"))).map(|(n, _)| n.clone()) {
            return Ok((title, Completion::Status { property: name, done: vec!["done".into(), "archived".into()] }, priority));
        }
        if let Some((property, status)) = named("status").into_iter().next() {
            let done_group = status["status"]["groups"].as_array().into_iter().flatten()
                .find(|g| matches!(g["name"].as_str().map(str::to_lowercase).as_deref(), Some("complete" | "completed" | "done")));
            let done_ids: Vec<&str> = done_group.map(|g| g["option_ids"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()).unwrap_or_default();
            let done = status["status"]["options"].as_array().into_iter().flatten()
                .filter(|o| o["id"].as_str().is_some_and(|id| done_ids.contains(&id))).filter_map(|o| o["name"].as_str().map(str::to_owned)).collect();
            return Ok((title, Completion::Status { property, done }, priority));
        }
        let checkboxes = named("checkbox");
        let preferred = checkboxes.iter().find(|(n, _)| ["done", "complete", "checked", "klaar", "afgewerkt"].iter().any(|k| n.to_lowercase().contains(k)));
        let (property, _) = preferred.or(checkboxes.first()).ok_or("Notion: database needs a status or checkbox property to track completion")?;
        Ok((title, Completion::Checkbox { property: property.clone() }, priority))
    }

    fn create_page(&self, title_property: &str, priority: Option<&(String, Value)>, mail: &FlaggedMail) -> Result<String, String> {
        let received = if mail.received.is_empty() { String::new() } else { format!(" · received {}", mail.received) };
        let mut children = vec![paragraph(&format!("From {}{received}", mail.from), None)];
        if mail.link.starts_with("https://") { children.push(paragraph("Open in Outlook", Some(&mail.link))); }
        children.extend(body_blocks(&mail.body));
        children.truncate(MAX_BLOCKS);
        let mut properties = json!({ title_property: { "title": [{ "text": { "content": truncate(&mail.subject, MAX_TEXT) } }] } });
        if let Some((name, value)) = priority { properties[name] = value.clone(); }
        let page = self.call(Method::POST, "pages", Some(json!({
            "parent": { "database_id": self.database },
            "properties": properties,
            "children": children,
        })))?;
        page["id"].as_str().map(str::to_owned).ok_or_else(|| "Notion: created page has no id".into())
    }
}

fn is_done(page: &Value, completion: &Completion) -> bool {
    match completion {
        Completion::Status { property, done } => {
            let value = &page["properties"][property];
            let name = value["status"]["name"].as_str().or_else(|| value["select"]["name"].as_str());
            name.is_some_and(|n| done.iter().any(|d| d.eq_ignore_ascii_case(n)))
        }
        Completion::Checkbox { property } => page["properties"][property]["checkbox"].as_bool().unwrap_or(false),
    }
}

/// Rewrites the file the Outlook flow listens to; it is owned by this app, so it never conflicts with the flow.
fn write_completions(path: &PathBuf, ids: &[String]) -> Result<(), String> {
    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("Completed").map_err(|e| e.to_string())?;
    for (row, id) in ids.iter().enumerate() {
        sheet.write_string(row as u32 + 1, 0, id).map_err(|e| e.to_string())?;
    }
    let table = Table::new().set_name("CompletedMails").set_columns(&[TableColumn::new().set_header("Id")]);
    sheet.add_table(0, 0, ids.len() as u32, 0, &table).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    workbook.save(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn cycle(conn: &Connection, config: &Config, notion: &Notion, last_written: &mut Vec<String>) -> Result<(), String> {
    let now = Local::now().timestamp_millis();
    let (title_property, completion, priority) = notion.schema()?;

    for mail in read_flagged(&config.flagged)? {
        let known: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM mail_sync WHERE mail_id=?1)", params![mail.id], |r| r.get(0)).map_err(|e| e.to_string())?;
        if known { continue; }
        let page_id = notion.create_page(&title_property, priority.as_ref(), &mail)?;
        conn.execute("INSERT INTO mail_sync (mail_id, page_id, state) VALUES (?1, ?2, ?3)", params![mail.id, page_id, PENDING]).map_err(|e| e.to_string())?;
    }

    let pending = conn.prepare("SELECT mail_id, page_id FROM mail_sync WHERE state=?1").map_err(|e| e.to_string())?
        .query_map(params![PENDING], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    for (mail_id, page_id) in pending {
        let page = notion.call(Method::GET, &format!("pages/{page_id}"), None)?;
        let state = if page["archived"] == true || page["in_trash"] == true { ABANDONED } else if is_done(&page, &completion) { COMPLETED } else { continue };
        conn.execute("UPDATE mail_sync SET state=?2, completed_at=?3 WHERE mail_id=?1", params![mail_id, state, now]).map_err(|e| e.to_string())?;
    }

    let mut ids = conn.prepare("SELECT mail_id FROM mail_sync WHERE state=?1 AND completed_at>?2 ORDER BY completed_at").map_err(|e| e.to_string())?
        .query_map(params![COMPLETED, now - COMPLETION_TTL_MS], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    // A table needs at least one row, so an empty set leaves the file untouched; the flow only runs when it changes.
    if !ids.is_empty() && ids != *last_written {
        write_completions(&config.completions, &ids)?;
        *last_written = std::mem::take(&mut ids);
    }
    Ok(())
}

pub fn spawn(app: AppHandle) {
    thread::spawn(move || {
        let Some(config) = Config::load() else { return };
        let notion = Notion { client: Client::new(), token: config.token.clone(), database: config.database.clone() };
        let mut last_written = Vec::new();
        let mut last_error = String::new();
        loop {
            let result = crate::open_db(&app).and_then(|conn| {
                conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
                cycle(&conn, &config, &notion, &mut last_written)
            });
            // Log a failure once, not every minute.
            match result {
                Ok(()) => last_error.clear(),
                Err(e) if e != last_error => { eprintln!("mail sync: {e}"); last_error = e; }
                Err(_) => {}
            }
            thread::sleep(TICK);
        }
    });
}
