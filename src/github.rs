use chrono::{Duration, Local};
use regex::Regex;
use serde_json::{Value, json};

use crate::ctx::{Ctx, PR_URL, is_pr, pr_number};
use crate::state::{Cache, Obj, epoch, is_done, is_open, strings, text, unique};
use crate::tmux::sh;

fn graphql(parts: &[String]) -> Value {
    let out = sh("gh", &["api", "graphql", "-f", &format!("query={{{}}}", parts.join(" "))]);
    serde_json::from_str::<Value>(&out.stdout).map_or(Value::Null, |mut v| v["data"].take())
}

pub fn open_tickets(ctx: &Ctx, items: &[Value], runs: &Obj) -> Vec<String> {
    unique(items.iter().filter(|i| is_open(i)).flat_map(|i| ctx.item_tickets(i, runs.get(text(i, "id")))))
}

/// Ticket -> PRs with `[ABC-n]` in the title. Known PRs stay, so a merge is still noticed.
fn find_ticket_prs(ctx: &Ctx, items: &[Value], runs: &Obj, known: &Cache) -> Obj {
    let tickets = open_tickets(ctx, items, runs);
    let mut data = Value::Null;
    if let (Some(owner), false) = (&ctx.owner, tickets.is_empty()) {
        let parts: Vec<String> = tickets
            .iter()
            .enumerate()
            .map(|(n, t)| {
                let has_worker = runs.values().any(|r| text(r, "ticket") == t);
                let scope = if has_worker { "" } else { "is:open " };
                let query = json!(format!(r#"user:{owner} is:pr {scope}in:title "[{t}]""#));
                format!("t{n}:search(query:{query},type:ISSUE,first:20){{nodes{{... on PullRequest{{url title}}}}}}")
            })
            .collect();
        data = graphql(&parts);
    }
    let found = |n: usize, t: &str| -> Vec<String> {
        let nodes = data[format!("t{n}")]["nodes"].as_array().cloned().unwrap_or_default();
        nodes
            .iter()
            .filter(|p| text(p, "title").contains(&format!("[{t}]")))
            .map(|p| text(p, "url").to_string())
            .collect()
    };
    tickets
        .iter()
        .enumerate()
        .map(|(n, t)| (t.clone(), json!(unique(known.ticket_prs(t).into_iter().chain(found(n, t))))))
        .collect()
}

pub fn item_prs(ctx: &Ctx, item: &Value, run: Option<&Value>, cache: &Cache) -> Vec<String> {
    let linked = strings(item, "links").into_iter().filter(|l| is_pr(l));
    unique(linked.chain(ctx.item_tickets(item, run).iter().flat_map(|t| cache.ticket_prs(t))))
}

/// Current state of every PR in one call; PRs that cannot be read are left out.
fn fetch_prs(urls: &[String]) -> Obj {
    if urls.is_empty() {
        return Obj::new();
    }
    let fields = "state isDraft reviewDecision mergeable viewerLatestReview{state} viewerLatestReviewRequest{id} \
                  commits(last:1){nodes{commit{statusCheckRollup{state}}}}";
    let parts: Vec<String> = urls
        .iter()
        .enumerate()
        .filter_map(|(i, url)| {
            let c = PR_URL.captures(url)?;
            Some(format!(
                r#"p{i}:repository(owner:"{}",name:"{}"){{pullRequest(number:{}){{{fields}}}}}"#,
                &c[1], &c[2], &c[3]
            ))
        })
        .collect();
    let data = graphql(&parts);
    let mut prs = Obj::new();
    for (i, url) in urls.iter().enumerate() {
        let pr = &data[format!("p{i}")]["pullRequest"];
        if !pr.is_object() {
            continue;
        }
        let conflict = match text(pr, "mergeable") {
            "CONFLICTING" => json!(true),
            "MERGEABLE" => json!(false),
            _ => Value::Null,
        };
        let mine = text(&pr["viewerLatestReview"], "state");
        let reviewed = !matches!(mine, "" | "PENDING") && pr["viewerLatestReviewRequest"].is_null();
        prs.insert(
            url.clone(),
            json!({"state": pr["state"], "draft": pr["isDraft"], "review": pr["reviewDecision"],
                   "conflict": conflict,
                   "checks": pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"],
                   "reviewed_by_me": reviewed}),
        );
    }
    prs
}

/// Find and read every PR of the open items: the new cache, the PR urls, and the PRs read now.
pub fn refresh(ctx: &Ctx, items: &[Value], runs: &Obj, old: &Cache) -> (Cache, Vec<String>, Obj) {
    let mut cache = old.clone();
    cache.tickets = find_ticket_prs(ctx, items, runs, old);
    cache.prs_at = epoch();
    let urls =
        unique(items.iter().filter(|i| is_open(i)).flat_map(|i| item_prs(ctx, i, runs.get(text(i, "id")), &cache)));
    let mut fresh = fetch_prs(&urls);
    // GitHub computes mergeability lazily and answers UNKNOWN first; keep the last known value then.
    for (url, pr) in fresh.iter_mut() {
        if pr["conflict"].is_null() {
            pr["conflict"] = old.pr(url).map_or(Value::Null, |p| p["conflict"].clone());
        }
    }
    cache.prs = urls.iter().filter_map(|u| Some((u.clone(), fresh.get(u).or_else(|| old.pr(u))?.clone()))).collect();
    (cache, urls, fresh)
}

pub fn pr_label(pr: Option<&Value>) -> String {
    let Some(pr) = pr else { return "not checked".into() };
    if text(pr, "state") != "OPEN" {
        return text(pr, "state").to_lowercase();
    }
    let review = match text(pr, "review") {
        "APPROVED" => "approved",
        "CHANGES_REQUESTED" => "changes requested",
        "REVIEW_REQUIRED" => "needs review",
        _ => "open",
    };
    let checks = match text(pr, "checks") {
        "SUCCESS" => "CI green",
        "FAILURE" | "ERROR" => "CI red",
        "PENDING" | "EXPECTED" => "CI running",
        _ => "no CI",
    };
    let yes = |k: &str| pr[k] == json!(true);
    let mut parts = vec![if yes("draft") { "draft" } else { review }, checks];
    if yes("conflict") {
        parts.push("conflicts");
    }
    parts.join(", ")
}

/// Open PRs first; merged ones only when nothing is open.
pub fn shown_prs(urls: &[String], cache: &Cache) -> Vec<String> {
    let open: Vec<String> = urls.iter().filter(|u| cache.pr_open(u)).cloned().collect();
    if open.is_empty() { urls.to_vec() } else { open }
}

pub fn pr_text(urls: &[String], cache: &Cache) -> String {
    let parts: Vec<String> =
        shown_prs(urls, cache).iter().map(|u| format!("#{} {}", pr_number(u), pr_label(cache.pr(u)))).collect();
    parts.join("; ")
}

/// Why the item's own close rule is met.
pub fn close_reason(ctx: &Ctx, item: &Value, fresh: &Obj, cache: &Cache) -> Option<String> {
    let rule = text(item, "close_when");
    if rule == "ticket-done" {
        let tickets = ctx.item_tickets(item, None);
        let done = |t: &String| cache.ticket_status(t).is_some_and(is_done);
        return (!tickets.is_empty() && tickets.iter().all(done)).then(|| format!("{} done", tickets.join(", ")));
    }
    if !matches!(rule, "my-review" | "pr-merged") {
        return None;
    }
    let key = Regex::new(r"^pr:([^#]+)#(\d+)$").unwrap();
    let c = key.captures(text(item, "key"))?;
    let tail = format!("/{}/pull/{}", &c[1], &c[2]);
    let pr = fresh.iter().find(|(u, _)| u.ends_with(&tail))?.1;
    if text(pr, "state") != "OPEN" {
        return Some(format!("PR {}", text(pr, "state").to_lowercase()));
    }
    (rule == "my-review" && pr["reviewed_by_me"] == json!(true)).then(|| "you reviewed it".into())
}

/// My PRs of the last 3 days that no item links, when some open item has no ticket or PR to track it by.
/// The list is None when GitHub could not be asked.
pub fn unlinked_prs(ctx: &Ctx, items: &[Value], runs: &Obj, cache: &Cache) -> (Vec<String>, Option<Vec<Value>>) {
    let blind: Vec<String> = items
        .iter()
        .filter(|i| is_open(i) && text(i, "blocked_on").is_empty())
        .filter(|i| {
            let run = runs.get(text(i, "id"));
            ctx.item_tickets(i, run).is_empty() && item_prs(ctx, i, run, cache).is_empty()
        })
        .map(|i| text(i, "id").to_string())
        .collect();
    let (Some(owner), false) = (&ctx.owner, blind.is_empty()) else { return (vec![], Some(vec![])) };
    let since = (Local::now() - Duration::days(3)).format(">=%Y-%m-%d").to_string();
    let out = sh(
        "gh",
        &[
            "search",
            "prs",
            "--owner",
            owner,
            "--author",
            "@me",
            "--created",
            &since,
            "--limit",
            "100",
            "--json",
            "url,title,state",
        ],
    );
    let found = serde_json::from_str::<Vec<Value>>(&out.stdout).ok().filter(|_| out.ok);
    let linked: Vec<String> = items.iter().flat_map(|i| strings(i, "links")).collect();
    let is_new = |p: &Value| !linked.iter().any(|l| l == text(p, "url")) && !cache.prs.contains_key(text(p, "url"));
    (blind, found.map(|prs| prs.into_iter().filter(is_new).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_ctx;

    #[test]
    fn labels() {
        assert_eq!(pr_label(None), "not checked");
        assert_eq!(pr_label(Some(&json!({"state": "MERGED"}))), "merged");
        let pr = json!({"state": "OPEN", "draft": false, "review": "APPROVED", "checks": "ERROR", "conflict": true});
        assert_eq!(pr_label(Some(&pr)), "approved, CI red, conflicts");
    }

    #[test]
    fn close_rules() {
        let review = json!({"key": "pr:api#3", "close_when": "my-review"});
        let ticket =
            json!({"close_when": "ticket-done", "links": ["https://t.example/ABC-1", "https://t.example/ABC-2"]});
        let ctx = test_ctx(std::slice::from_ref(&ticket), &Obj::new());
        let mut cache = Cache::default();
        let prs = |v: Value| -> Obj { [("https://github.com/acme/api/pull/3".to_string(), v)].into_iter().collect() };
        let reason = |fresh: Value| close_reason(&ctx, &review, &prs(fresh), &Cache::default());
        assert_eq!(reason(json!({"state": "OPEN", "reviewed_by_me": false})), None);
        assert_eq!(reason(json!({"state": "OPEN", "reviewed_by_me": true})).unwrap(), "you reviewed it");
        assert_eq!(reason(json!({"state": "MERGED"})).unwrap(), "PR merged");
        cache.ticket_status.insert("ABC-1".into(), json!("done"));
        assert_eq!(close_reason(&ctx, &ticket, &Obj::new(), &cache), None);
        cache.ticket_status.insert("ABC-2".into(), json!("closed"));
        assert_eq!(close_reason(&ctx, &ticket, &Obj::new(), &cache).unwrap(), "ABC-1, ABC-2 done");
    }
}
