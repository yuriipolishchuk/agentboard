//! Settings, all derived from the state files and git, so nothing has to be configured.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::state::{Obj, Res, load_items, load_runs, strings, text, unique};
use crate::tmux::{sh, tmux};

static TICKET_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(https?://\S+/)([A-Z][A-Z0-9]*)-\d+$").unwrap());
pub static PR_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"github\.com/([^/]+)/([^/]+)/pull/(\d+)").unwrap());

pub struct Ctx {
    pub todo: PathBuf,
    pub runs: PathBuf,
    pub prs: PathBuf,
    pub recaps: PathBuf,
    pub max_workers: usize,
    /// First name from git, used in the messages typed into workers.
    pub user: String,
    /// Ticket key prefix, `ABC` for `ABC-12`.
    pub prefix: Option<String>,
    ticket_base: Option<String>,
    /// GitHub owner of most linked PRs.
    pub owner: Option<String>,
    short_repos: HashMap<String, String>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn most_common(list: impl IntoIterator<Item = String>) -> Option<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for x in list {
        match counts.iter_mut().find(|(k, _)| *k == x) {
            Some((_, n)) => *n += 1,
            None => counts.push((x, 1)),
        }
    }
    let top = counts.iter().map(|(_, n)| *n).max()?;
    counts.into_iter().find(|(_, n)| *n == top).map(|(k, _)| k)
}

impl Ctx {
    pub fn load() -> Res<Ctx> {
        let home = PathBuf::from(env("HOME").ok_or("HOME is not set")?);
        let state = env("AGENTBOARD_STATE").map_or_else(|| home.join(".local/state/briefing"), PathBuf::from);
        let mut ctx = Ctx {
            todo: state.join("todo.json"),
            runs: state.join("runs.json"),
            prs: state.join("prs.json"),
            recaps: env("AGENTBOARD_RECAPS").map_or_else(|| home.join("briefings/recaps"), PathBuf::from),
            max_workers: env("AGENTBOARD_MAX_WORKERS").and_then(|v| v.parse().ok()).unwrap_or(6),
            user: sh("git", &["config", "user.name"]).stdout.split_whitespace().next().unwrap_or("the user").into(),
            prefix: None,
            ticket_base: None,
            owner: None,
            short_repos: HashMap::new(),
        };
        let (items, runs) = (load_items(&ctx.todo)?, load_runs(&ctx.runs)?);
        ctx.derive(&items, &runs);
        Ok(ctx)
    }

    pub fn derive(&mut self, items: &[Value], runs: &Obj) {
        let links: Vec<String> = items.iter().flat_map(|i| strings(i, "links")).collect();
        let tickets: Vec<(String, String)> = links
            .iter()
            .filter_map(|l| TICKET_LINK.captures(l))
            .map(|c| (c[1].to_string(), c[2].to_string()))
            .collect();
        let from_runs = runs.values().filter_map(|r| Some(text(r, "ticket").split_once('-')?.0.to_string()));
        self.prefix =
            most_common(from_runs).or_else(|| most_common(tickets.iter().map(|t| t.1.clone()))).or(self.prefix.take());
        self.ticket_base = most_common(tickets.into_iter().filter(|t| Some(&t.1) == self.prefix.as_ref()).map(|t| t.0));
        let repos: Vec<(String, String)> =
            links.iter().filter_map(|l| PR_URL.captures(l)).map(|c| (c[1].to_string(), c[2].to_string())).collect();
        self.owner = most_common(repos.iter().map(|r| r.0.clone()));
        let split: Vec<(String, String, String)> = unique(repos.into_iter().map(|r| r.1))
            .into_iter()
            .map(|repo| {
                let (word, rest) = repo.split_once('-').unwrap_or(("", &repo));
                (word.to_string(), rest.to_string(), repo.clone())
            })
            .collect();
        let once = |rest: &str| split.iter().filter(|s| s.1 == rest).count() == 1;
        let shared = |word: &str| !word.is_empty() && split.iter().filter(|s| s.0 == word).count() > 1;
        self.short_repos =
            split.iter().filter(|s| shared(&s.0) && once(&s.1)).map(|s| (s.2.clone(), s.1.clone())).collect();
    }

    /// The tmux session for workers: where the tracked ones are, else the current one, else `tasks`.
    pub fn session(&self, runs: &Obj) -> String {
        let name = |target: &str| {
            let out = tmux(&["display-message", "-p", "-t", target, "#{session_name}"]);
            Some(out.stdout.trim().to_string()).filter(|s| out.ok && !s.is_empty())
        };
        env("AGENTBOARD_TMUX")
            .or_else(|| most_common(runs.values().filter_map(|r| name(text(r, "window")))))
            .or_else(|| name(&env("TMUX_PANE")?))
            .unwrap_or("tasks".into())
    }

    /// The slash command a worker runs: `/abc-task` for `ABC-12` tickets.
    pub fn worker_command(&self, ticket: &str) -> String {
        env("AGENTBOARD_COMMAND")
            .unwrap_or_else(|| format!("/{}-task", ticket.split('-').next().unwrap_or_default().to_lowercase()))
    }

    pub fn ticket_url(&self, ticket: &str) -> Option<String> {
        self.ticket_base.as_ref().map(|b| format!("{b}{ticket}"))
    }

    /// Tickets linked by an item, its worker's ticket first.
    pub fn item_tickets(&self, item: &Value, run: Option<&Value>) -> Vec<String> {
        let linked = strings(item, "links").into_iter().filter_map(|l| {
            let c = TICKET_LINK.captures(&l)?;
            (Some(&c[2]) == self.prefix.as_deref()).then(|| l[c[1].len()..].to_string())
        });
        unique(run.map(|r| text(r, "ticket").to_string()).into_iter().chain(linked))
    }

    pub fn is_ticket(&self, s: &str) -> bool {
        s.split_once('-').is_some_and(|(p, n)| {
            !n.is_empty()
                && n.chars().all(|c| c.is_ascii_digit())
                && match &self.prefix {
                    Some(own) => own == p,
                    None => !p.is_empty() && p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
                }
        })
    }

    /// Ticket keys mentioned in a text, in order, repeats included.
    pub fn mentions(&self, body: &str, any_case: bool) -> Vec<String> {
        let Some(p) = &self.prefix else { return vec![] };
        let flag = if any_case { "(?i)" } else { "" };
        let re = Regex::new(&format!(r"{flag}\b{p}-(\d+)\b")).unwrap();
        re.captures_iter(body).map(|c| format!("{p}-{}", &c[1])).collect()
    }

    /// Ticket keys that a branch or worktree name (`abc-12-some-words`) in a text points at.
    pub fn branches(&self, body: &str) -> Vec<String> {
        let Some(p) = &self.prefix else { return vec![] };
        let re = Regex::new(&format!(r"\b{}-(\d+)-[a-z0-9-]+", p.to_lowercase())).unwrap();
        let mut found = unique(re.captures_iter(body).map(|c| format!("{p}-{}", &c[1])));
        found.sort();
        found
    }

    /// `repo#12`, without a leading word that several repos share, unless that makes two repos look the same.
    pub fn short_pr(&self, url: &str) -> String {
        let Some(c) = PR_URL.captures(url) else { return url.into() };
        format!("{}#{}", self.short_repos.get(&c[2]).map_or(&c[2], |s| s), &c[3])
    }
}

pub fn full_pr(url: &str) -> String {
    PR_URL.captures(url).map_or(url.into(), |c| format!("{}#{}", &c[2], &c[3]))
}

pub fn pr_number(url: &str) -> String {
    PR_URL.captures(url).map(|c| c[3].to_string()).unwrap_or_default()
}

pub fn is_pr(url: &str) -> bool {
    PR_URL.is_match(url)
}

#[cfg(test)]
pub fn test_ctx(items: &[Value], runs: &Obj) -> Ctx {
    let mut ctx = Ctx {
        todo: PathBuf::new(),
        runs: PathBuf::new(),
        prs: PathBuf::new(),
        recaps: PathBuf::new(),
        max_workers: 6,
        user: "Sam".into(),
        prefix: None,
        ticket_base: None,
        owner: None,
        short_repos: HashMap::new(),
    };
    ctx.derive(items, runs);
    ctx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Vec<Value> {
        vec![
            json!({"links": ["https://tracker.example/t/9/ABC-12", "https://github.com/acme/web-api/pull/3"]}),
            json!({"links": ["https://tracker.example/t/9/ABC-7", "https://tracker.example/t/9/XY-1",
                             "https://github.com/acme/web-ui/pull/4", "https://github.com/other/lib/pull/5"]}),
        ]
    }

    #[test]
    fn everything_comes_from_the_links() {
        let ctx = test_ctx(&sample(), &Obj::new());
        assert_eq!(ctx.prefix.as_deref(), Some("ABC"));
        assert_eq!(ctx.owner.as_deref(), Some("acme"));
        assert_eq!(ctx.ticket_url("ABC-9").as_deref(), Some("https://tracker.example/t/9/ABC-9"));
        assert_eq!(ctx.item_tickets(&sample()[1], None), ["ABC-7"]);
        assert_eq!(ctx.worker_command("ABC-7"), "/abc-task");
        assert_eq!(ctx.short_pr("https://github.com/acme/web-api/pull/3"), "api#3");
        assert_eq!(ctx.short_pr("https://github.com/other/lib/pull/5"), "lib#5");
    }

    #[test]
    fn repos_that_would_look_the_same_keep_their_name() {
        let links = ["web-api", "web-ui", "core-api", "core-db"].map(|r| format!("https://github.com/acme/{r}/pull/3"));
        let ctx = test_ctx(&[json!({"links": links})], &Obj::new());
        assert_eq!(links.map(|l| ctx.short_pr(&l)), ["web-api#3", "ui#3", "core-api#3", "db#3"]);
    }

    #[test]
    fn running_workers_decide_the_prefix() {
        let runs = json!({"T1": {"ticket": "XY-1"}});
        let ctx = test_ctx(&sample(), runs.as_object().unwrap());
        assert_eq!(ctx.prefix.as_deref(), Some("XY"));
        assert!(ctx.is_ticket("XY-4") && !ctx.is_ticket("ABC-4") && !ctx.is_ticket("XY-"));
    }

    #[test]
    fn branch_names_and_mentions() {
        let ctx = test_ctx(&sample(), &Obj::new());
        assert_eq!(ctx.branches("feat/abc-12-add-x abc-12-add-x abc-9 (ABC-3)"), ["ABC-12"]);
        assert_eq!(ctx.mentions("ABC-3 abc-3 ABC-34", true), ["ABC-3", "ABC-3", "ABC-34"]);
        assert_eq!(ctx.mentions("ABC-3 abc-3", false), ["ABC-3"]);
    }
}
