use std::path::Path;

use chrono::{DateTime, Local, NaiveDateTime, Utc};
use serde_json::{Map, Value, json};

pub type Obj = Map<String, Value>;
pub type Res<T> = Result<T, String>;

pub fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

pub fn unique(list: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in list {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

pub fn load(path: &Path, default: Value) -> Res<Value> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(default),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn save(path: &Path, data: &Value) -> Res<()> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

pub fn load_items(path: &Path) -> Res<Vec<Value>> {
    let todo = load(path, json!({"items": []}))?;
    todo.get("items").and_then(Value::as_array).cloned().ok_or_else(|| format!("{}: no items list", path.display()))
}

pub fn load_runs(path: &Path) -> Res<Obj> {
    match load(path, json!({}))? {
        Value::Object(o) => Ok(o),
        _ => Err(format!("{}: not an object", path.display())),
    }
}

pub fn close_item(path: &Path, id: &str, status: &str) -> Res<()> {
    let mut todo = load(path, json!({"items": []}))?;
    let Some(items) = todo.get_mut("items").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let Some(item) = items.iter_mut().find(|i| text(i, "id") == id && is_open(i)) else {
        return Ok(());
    };
    item["status"] = json!(status);
    item["closed_utc"] = json!(now());
    item["closed_by"] = json!("user");
    save(path, &todo)
}

pub fn is_open(item: &Value) -> bool {
    text(item, "status") == "open"
}

pub fn is_done(ticket_status: &str) -> bool {
    matches!(ticket_status.to_lowercase().as_str(), "done" | "closed")
}

/// Last seen PRs and ticket statuses.
#[derive(Clone, Default)]
pub struct Cache {
    pub prs: Obj,
    pub tickets: Obj,
    pub ticket_status: Obj,
    pub seen: Vec<String>,
    pub prs_at: f64,
    pub tickets_at: f64,
}

impl Cache {
    pub fn load(path: &Path) -> Res<Cache> {
        let v = load(path, json!({}))?;
        let obj = |k: &str| v.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
        let num = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        Ok(Cache {
            prs: obj("prs"),
            tickets: obj("tickets"),
            ticket_status: obj("ticket_status"),
            seen: strings(&v, "seen"),
            prs_at: num("prs_at"),
            tickets_at: num("tickets_at"),
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        save(
            path,
            &json!({"prs": self.prs, "tickets": self.tickets, "ticket_status": self.ticket_status,
                    "seen": self.seen, "prs_at": self.prs_at, "tickets_at": self.tickets_at}),
        )
    }

    pub fn ticket_status(&self, ticket: &str) -> Option<&str> {
        self.ticket_status.get(ticket).and_then(Value::as_str)
    }

    pub fn ticket_done(&self, ticket: &str) -> bool {
        self.ticket_status(ticket).is_some_and(is_done)
    }

    pub fn ticket_prs(&self, ticket: &str) -> Vec<String> {
        self.tickets.get(ticket).map_or(vec![], |v| {
            v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect()
        })
    }

    pub fn pr(&self, url: &str) -> Option<&Value> {
        self.prs.get(url).filter(|p| p.is_object())
    }

    /// A PR that was never read counts as open.
    pub fn pr_open(&self, url: &str) -> bool {
        self.pr(url).is_none_or(|p| text(p, "state") == "OPEN")
    }
}

pub fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn epoch() -> f64 {
    Utc::now().timestamp_millis() as f64 / 1000.0
}

pub fn clock(at: f64) -> String {
    match DateTime::from_timestamp(at as i64, 0) {
        Some(t) if at > 0.0 => t.with_timezone(&Local).format("%H:%M").to_string(),
        _ => "never".into(),
    }
}

pub fn age(item: &Value) -> String {
    let opened = NaiveDateTime::parse_from_str(text(item, "opened_utc"), "%Y-%m-%dT%H:%M:%SZ");
    match opened.map(|t| (Utc::now() - t.and_utc()).num_days()) {
        Ok(days) if days > 0 => format!("{days}d"),
        Ok(_) => "new".into(),
        Err(_) => "?".into(),
    }
}

/// Waits on a date or a person: `blocked_until` (local YYYY-MM-DD) still ahead, or a bare `blocked_on`.
pub fn blocked(item: &Value) -> bool {
    match text(item, "blocked_until") {
        "" => !text(item, "blocked_on").is_empty(),
        until => Local::now().format("%Y-%m-%d").to_string().as_str() < until,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_item_changes_only_the_open_item_asked_for() {
        let dir = std::env::temp_dir().join(format!("briefing-tasks-{}", uuid::Uuid::new_v4()));
        let path = dir.join("todo.json");
        let todo = json!({"next_id": 4, "items": [
            {"id": "T1", "status": "open"}, {"id": "T2", "status": "open"},
            {"id": "T3", "status": "done", "closed_by": "auto"}]});
        save(&path, &todo).unwrap();
        close_item(&path, "T2", "dropped").unwrap();
        close_item(&path, "T3", "dropped").unwrap();
        let after = load(&path, Value::Null).unwrap();
        assert_eq!(after["next_id"], 4);
        assert_eq!(after["items"][0], todo["items"][0]);
        assert_eq!(after["items"][2], todo["items"][2]);
        assert_eq!(after["items"][1]["status"], "dropped");
        assert_eq!(after["items"][1]["closed_by"], "user");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wait_ends_on_its_date() {
        assert!(blocked(&json!({"blocked_on": "a reviewer"})));
        assert!(blocked(&json!({"blocked_on": "x", "blocked_until": "2999-01-01"})));
        assert!(!blocked(&json!({"blocked_on": "x", "blocked_until": "2000-01-01"})));
        assert!(!blocked(&json!({"blocked_on": null})));
    }
}
