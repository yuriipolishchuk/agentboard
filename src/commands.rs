use std::collections::HashMap;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};

use crate::board::{View, render, render_md, rows};
use crate::ctx::{Ctx, full_pr, pr_number};
use crate::github::{close_reason, item_prs, open_tickets, pr_label, pr_text, refresh, unlinked_prs};
use crate::state::{
    Cache, Obj, Res, clock, epoch, is_done, is_open, load_items, load_runs, now, save, strings, text, unique,
};
use crate::tmux::{capture, keep_name, send, sessions, sh, shell_join, tmux};
use crate::watch::terminal_size;
use crate::worker::{self, Status, has_status, is_live, last_reply, set, set_state};

fn save_runs(ctx: &Ctx, runs: &Obj) -> Res<()> {
    save(&ctx.runs, &Value::Object(runs.clone()))
}

fn is_item_id(s: &str) -> bool {
    s.strip_prefix('T').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn open_item(ctx: &Ctx, id: &str) -> Res<Value> {
    load_items(&ctx.todo)?
        .into_iter()
        .find(|i| text(i, "id") == id && is_open(i))
        .ok_or_else(|| format!("{id} is not an open todo item"))
}

fn jump_hint(run: &Value) -> String {
    format!("tmux switch-client -t '{}'", text(run, "window"))
}

pub fn tickets() -> Res<()> {
    let ctx = Ctx::load()?;
    println!("{}", open_tickets(&ctx, &load_items(&ctx.todo)?, &load_runs(&ctx.runs)?).join(" "));
    Ok(())
}

pub fn board(args: &[String]) -> Res<()> {
    let ctx = Ctx::load()?;
    let cache = Cache::load(&ctx.prs)?;
    if args.iter().any(|a| a == "--md") {
        if epoch() - cache.prs_at.min(cache.tickets_at) > 300.0 {
            let (prs, tickets) = (clock(cache.prs_at), clock(cache.tickets_at));
            return Err(format!("data is old (PRs {prs}, tickets {tickets}): run status first"));
        }
        let live = sessions()?;
        println!("{}", render_md(&ctx, &live, &cache, &rows(&ctx, &live, &cache)?));
        return Ok(());
    }
    let live = sessions()?;
    let view = View { width: terminal_size().map_or(160, |s| s.0), height: None, selected: None, ask: None };
    println!("{}", render(&ctx, &live, &cache, &rows(&ctx, &live, &cache)?, &view).text);
    Ok(())
}

pub fn park(args: &[String]) -> Res<()> {
    let ctx = Ctx::load()?;
    let mut runs = load_runs(&ctx.runs)?;
    let usage = "usage: briefing-tasks park T<n> WHO (with a worker)";
    let (id, who) = args.split_first().filter(|(_, who)| !who.is_empty()).ok_or(usage)?;
    let run = runs.get_mut(id).ok_or(usage)?;
    let cache = Cache::load(&ctx.prs)?;
    let item = load_items(&ctx.todo)?.into_iter().find(|i| text(i, "id") == id).unwrap_or(Value::Null);
    let waits = |p: &Value| text(p, "state") == "OPEN" && text(p, "review") == "REVIEW_REQUIRED";
    let tickets = ctx.item_tickets(&item, Some(run));
    if !tickets.iter().flat_map(|t| cache.ticket_prs(t)).any(|u| cache.pr(&u).is_some_and(waits)) {
        return Err(format!("{} has no open PR that waits for a review; run status first", text(run, "ticket")));
    }
    set(run, "parked", Some(json!(who.join(" "))));
    println!("parked {id} {}: waits for {}", text(run, "ticket"), who.join(" "));
    save_runs(&ctx, &runs)
}

pub fn close(args: &[String]) -> Res<()> {
    let ctx = Ctx::load()?;
    let mut runs = load_runs(&ctx.runs)?;
    let id = args.first().map(String::as_str).unwrap_or_default();
    let run = runs.get(id).ok_or("usage: briefing-tasks close T<n> (with a worker)")?;
    let ticket = text(run, "ticket").to_string();
    if !is_done(text(run, "ticket_status")) {
        return Err(format!("{ticket} is not done; close its window by hand if you mean it"));
    }
    tmux(&["kill-window", "-t", text(run, "window")]);
    runs.shift_remove(id);
    save_runs(&ctx, &runs)?;
    println!("closed {id} {ticket}");
    Ok(())
}

fn tab_label(words: &str) -> Res<String> {
    let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
    if !(1..=3).contains(&words.len()) {
        return Err(format!("a tab label is 1-3 words, got: {:?}", words.join(" ")));
    }
    Ok(words.join(" "))
}

pub fn label(args: &[String]) -> Res<()> {
    let [id, words] = args else { return Err("usage: briefing-tasks label T<n> \"1-3 words\"".into()) };
    let ctx = Ctx::load()?;
    let runs = load_runs(&ctx.runs)?;
    let run = runs.get(id).ok_or(format!("{id} has no worker"))?;
    let tab = format!("{} {}", text(run, "ticket").to_lowercase(), tab_label(words)?);
    if !tmux(&["rename-window", "-t", text(run, "window"), &tab]).ok {
        return Err(format!("tmux could not rename {}", text(run, "window")));
    }
    keep_name(text(run, "window"));
    println!("{id} tab is now '{tab}'");
    Ok(())
}

fn ensure_session(session: &str, dir: &Path) -> Res<()> {
    if tmux(&["has-session", "-t", &format!("={session}")]).ok {
        return Ok(());
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = shell_join(&[&me.to_string_lossy(), "watch"]);
    let out = tmux(&["new-session", "-d", "-s", session, "-n", "board", "-c", &dir.to_string_lossy(), &command]);
    if out.ok { Ok(()) } else { Err(format!("tmux new-session failed: {}", out.stderr)) }
}

fn take_option(args: &mut Vec<String>, name: &str) -> Res<Option<String>> {
    let Some(at) = args.iter().position(|a| a == name) else { return Ok(None) };
    if at + 1 >= args.len() {
        return Err(format!("{name} needs a value"));
    }
    args.remove(at);
    Ok(Some(args.remove(at)))
}

/// Where a worker starts: the git repo around --repo or the current directory, else that directory itself.
fn worker_dir(given: Option<String>) -> Res<PathBuf> {
    let given = given.unwrap_or(".".into());
    let dir = std::fs::canonicalize(&given).map_err(|e| format!("{given}: {e}"))?;
    let out = sh("git", &["-C", &dir.to_string_lossy(), "rev-parse", "--show-toplevel"]);
    Ok(if out.ok { out.stdout.trim().into() } else { dir })
}

pub fn start(args: &[String]) -> Res<()> {
    let usage = "usage: briefing-tasks start T<n> ABC-<n> --label \"1-3 words\" [--note TEXT] [--repo DIR] [--dry-run]";
    let mut args = args.to_vec();
    let note = take_option(&mut args, "--note")?.unwrap_or_default();
    let label = tab_label(&take_option(&mut args, "--label")?.ok_or(usage)?)?;
    let repo = take_option(&mut args, "--repo")?;
    let dry = args.iter().any(|a| a == "--dry-run");
    args.retain(|a| a != "--dry-run");
    let mut ctx = Ctx::load()?;
    let [id, ticket] = &args[..] else { return Err(usage.into()) };
    if !is_item_id(id) || !ctx.is_ticket(ticket) {
        return Err(usage.into());
    }
    if ctx.prefix.is_none() {
        ctx.prefix = ticket.split_once('-').map(|t| t.0.into());
    }
    let session = ctx.session();
    open_item(&ctx, id)?;
    let repo = worker_dir(repo)?;
    let (mut runs, live) = (load_runs(&ctx.runs)?, sessions()?);
    for (other, run) in &runs {
        if is_live(run, &live) && (other == id || text(run, "ticket") == ticket) {
            let (busy, window) = (text(run, "ticket"), text(run, "window"));
            return Err(format!("{busy} already runs for {other} in tmux window {window}"));
        }
    }
    let slug = ticket.to_lowercase();
    let same = Regex::new(&format!(r"\b{slug}\b")).unwrap();
    let clash: Vec<&str> =
        live.values().map(|s| text(s, "name")).filter(|n| same.is_match(&n.to_lowercase())).collect();
    if !clash.is_empty() {
        return Err(format!("a session for {ticket} is already open: {}", clash.join(", ")));
    }
    let active = runs.values().filter(|r| is_live(r, &live) && !is_done(text(r, "ticket_status"))).count();
    if active >= ctx.max_workers {
        let limit = ctx.max_workers;
        return Err(format!("{active} workers are open already (limit {limit}); finish or close one first"));
    }
    let note: Vec<&str> = note.split_whitespace().collect();
    let prompt =
        format!("{} {ticket} {} {}", ctx.worker_command(ticket), worker::launch_go_ahead(&ctx.user), note.join(" "));
    let (prompt, tab) = (prompt.trim_end(), format!("{slug} {label}"));
    if dry {
        println!("would open {session}:'{tab}' in {} with: {prompt}", repo.display());
        return Ok(());
    }

    ensure_session(&session, &repo)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let dir = repo.to_string_lossy();
    let mut words = vec!["claude", "--name", &slug, "--session-id", &session_id, prompt];
    // direnv gives the worker the same environment as a window opened by hand.
    if sh("direnv", &["version"]).ok {
        words.splice(0..0, ["direnv", "exec", &dir]);
    }
    let shell = std::env::var("SHELL").unwrap_or("/bin/sh".into());
    let command = format!("{}; exec {} -l", shell_join(&words), shell_join(&[&shell]));
    let format = "#{window_id} #{pane_id}";
    let target = format!("={session}:");
    let out = tmux(&["new-window", "-d", "-t", &target, "-n", &tab, "-c", &dir, "-P", "-F", format, &command]);
    let Some((window, pane)) = out.stdout.trim().split_once(' ').filter(|_| out.ok) else {
        return Err(format!("tmux new-window failed: {}", out.stderr));
    };
    keep_name(window);
    let run = json!({"session_id": session_id, "window": window, "pane": pane, "ticket": ticket,
                     "started_utc": now(), "state": "working"});
    worker::paint(&run, Status::Working);
    println!("{id} {ticket} started as tab '{tab}'. Open it: {}", jump_hint(&run));
    runs.insert(id.clone(), run);
    save_runs(&ctx, &runs)
}

struct Pane {
    pane: String,
    place: String,
    window: String,
    window_name: String,
    alone: bool,
    session_id: String,
    name: String,
    status: String,
    by_branch: bool,
    tickets: Vec<String>,
}

/// Every other Claude session that runs in a tmux pane, with the tickets its pane points at.
fn claude_panes(ctx: &Ctx) -> Res<Vec<Pane>> {
    let live = sessions()?;
    let parents: HashMap<u64, u64> = sh("ps", &["-A", "-o", "pid=,ppid="])
        .stdout
        .lines()
        .filter_map(|l| {
            let mut n = l.split_whitespace().map(|x| x.parse().ok());
            Some((n.next()??, n.next()??))
        })
        .collect();
    let ancestors = |pid: u64| std::iter::successors(Some(pid), |p| parents.get(p).copied()).take_while(|p| *p != 0);
    let me: Vec<u64> = ancestors(std::process::id().into()).collect();
    let format = "#{pane_pid}\t#{pane_id}\t#{session_name}:#{window_index}.#{pane_index}\t#{window_id}\t#{window_panes}\t#{window_name}";
    let listed = tmux(&["list-panes", "-a", "-F", format]).stdout;
    let panes: HashMap<u64, Vec<&str>> = listed
        .lines()
        .map(|l| l.splitn(6, '\t').collect::<Vec<_>>())
        .filter(|f| f.len() == 6)
        .filter_map(|f| Some((f[0].parse().ok()?, f)))
        .collect();
    let mut found = vec![];
    for session in live.values() {
        let Some(pid) = session["pid"].as_u64().filter(|p| !me.contains(p)) else { continue };
        let Some(f) = ancestors(pid).find_map(|p| panes.get(&p)) else { continue };
        let screen = capture(f[1], 300);
        let name = text(session, "name").to_string();
        let branches = ctx.branches(&format!("{screen} {name}"));
        let by_branch = !branches.is_empty();
        found.push(Pane {
            pane: f[1].into(),
            place: f[2].into(),
            window: f[3].into(),
            window_name: f[5].into(),
            alone: f[4] == "1",
            session_id: text(session, "sessionId").into(),
            name,
            status: text(session, "status").into(),
            by_branch,
            tickets: if by_branch { branches } else { main_mention(&ctx.mentions(&screen, true)) },
        });
    }
    Ok(found)
}

/// The one ticket a screen mentions at least 3 times and more than any other.
fn main_mention(mentions: &[String]) -> Vec<String> {
    let count = |t: &String| mentions.iter().filter(|m| *m == t).count();
    let names = unique(mentions.to_vec());
    let Some(top) = names.iter().map(count).max().filter(|n| *n >= 3) else { return vec![] };
    let leaders: Vec<String> = names.into_iter().filter(|t| count(t) == top).collect();
    if leaders.len() == 1 { leaders } else { vec![] }
}

/// True when an attached client shows this pane right now; moving it would pull it away from the user.
fn in_view(pane: &str) -> bool {
    let out = tmux(&["display-message", "-p", "-t", pane, "#{session_attached} #{window_active} #{pane_active}"]);
    let flags: Vec<&str> = out.stdout.split_whitespace().collect();
    matches!(flags[..], [attached, "1", "1"] if attached != "0")
}

pub fn scan(quiet: bool, auto: bool) -> Res<()> {
    let ctx = Ctx::load()?;
    let runs = load_runs(&ctx.runs)?;
    let items: Vec<Value> = load_items(&ctx.todo)?.into_iter().filter(is_open).collect();
    let session = format!("{}:", ctx.session());
    let mut lines: Vec<String> = vec![];
    for p in claude_panes(&ctx)? {
        let tracked = runs.values().any(|r| text(r, "session_id") == p.session_id);
        if p.place.starts_with(&session) || tracked || p.tickets.is_empty() {
            continue;
        }
        let mut matches: Vec<(String, &String)> = vec![];
        for ticket in &p.tickets {
            for item in &items {
                let id = text(item, "id");
                if ctx.item_tickets(item, runs.get(id)).contains(ticket) {
                    matches.push((id.into(), ticket));
                }
            }
        }
        let head = format!("{} ({}) {} [{}]", p.place, p.pane, p.name, p.status);
        if p.tickets.len() > 1 {
            if !matches.is_empty() || !quiet {
                let open: Vec<String> = matches.iter().map(|(id, t)| format!("{id} {t}")).collect();
                let open = if open.is_empty() { "".into() } else { format!(" (open items: {})", open.join(" ")) };
                lines.push(format!(
                    "AMBIGUOUS {head}: {}; adopt it with the ticket you mean{open}",
                    p.tickets.join(" ")
                ));
            }
        } else if let Some((id, ticket)) = matches.first() {
            if !auto || !p.by_branch {
                lines.push(format!("ADOPT? {id} {ticket} <- {head}: briefing-tasks adopt {id} {ticket} {}", p.pane));
            } else if in_view(&p.pane) {
                lines.push(format!("ADOPT LATER {id} {ticket} <- {head}: on screen now, next run"));
            } else {
                lines.push(match adopt(&[id.clone(), ticket.to_string(), p.pane.clone()]) {
                    Ok(()) => format!("AUTO-ADOPTED {id} {ticket} <- {head}"),
                    Err(refusal) => format!("ADOPT FAILED {id} {ticket} <- {head}: {refusal}"),
                });
            }
        } else if !quiet || (auto && p.by_branch) {
            let how = if p.by_branch { "" } else { " (mentions only)" };
            lines.push(format!("NO ITEM {head}: {}{how}", p.tickets[0]));
        }
    }
    if lines.is_empty() && !quiet {
        lines.push(format!("no Claude panes outside {} work on a ticket", ctx.session()));
    }
    lines.iter().for_each(|l| println!("{l}"));
    Ok(())
}

/// The pane's own tab name (its session name when it was one pane of a split), plus the ticket when absent.
fn adopted_name(base: &str, ticket: &str) -> String {
    let (base, slug) = (base.trim(), ticket.to_lowercase());
    let number = ticket.rsplit('-').next().unwrap_or_default();
    if base.is_empty() {
        slug
    } else if base.split(|c: char| !c.is_ascii_digit()).any(|n| n == number) {
        base.into()
    } else {
        format!("{base} {slug}")
    }
}

pub fn adopt(args: &[String]) -> Res<()> {
    let usage = "usage: briefing-tasks adopt T<n> ABC-<n> PANE (name:15.0 or %12)";
    let mut ctx = Ctx::load()?;
    let [id, ticket, target] = args else { return Err(usage.into()) };
    if !is_item_id(id) || !ctx.is_ticket(ticket) {
        return Err(usage.into());
    }
    if ctx.prefix.is_none() {
        ctx.prefix = ticket.split_once('-').map(|t| t.0.into());
    }
    open_item(&ctx, id)?;
    let mut runs = load_runs(&ctx.runs)?;
    if runs.contains_key(id) || runs.values().any(|r| text(r, "ticket") == ticket) {
        return Err(format!("{id} or {ticket} already has a worker"));
    }
    let pane = tmux(&["display-message", "-p", "-t", target, "#{pane_id}"]).stdout.trim().to_string();
    let p = claude_panes(&ctx)?
        .into_iter()
        .find(|p| p.pane == pane)
        .ok_or(format!("{target} is not a Claude session (or it is this one)"))?;
    let session = ctx.session();
    let in_place = p.place.starts_with(&format!("{session}:"));
    if in_place && runs.values().any(|r| text(r, "session_id") == p.session_id) {
        return Err(format!("{target} is a {session} worker already"));
    }
    if !p.tickets.is_empty() && !p.tickets.contains(ticket) {
        println!("note: the pane points at {}, not {ticket}; adopting as asked", p.tickets.join(" "));
    }
    ensure_session(&session, &std::env::current_dir().map_err(|e| e.to_string())?)?;
    let name = adopted_name(if p.alone { &p.window_name } else { &p.name }, ticket);
    let to = format!("={session}:");
    let mut window = p.window.clone();
    if !in_place {
        let out = if p.alone {
            tmux(&["move-window", "-d", "-s", &p.window, "-t", &to])
        } else {
            tmux(&["break-pane", "-d", "-s", &pane, "-t", &to, "-n", &name, "-P", "-F", "#{window_id}"])
        };
        if !out.ok {
            return Err(format!("tmux could not move {target}: {}", out.stderr));
        }
        if p.alone {
            tmux(&["rename-window", "-t", &window, &name]);
        } else {
            window = out.stdout.trim().into();
        }
    }
    let run = json!({"session_id": p.session_id, "window": window, "pane": pane, "ticket": ticket,
                     "started_utc": now(), "state": "working", "adopted_from": p.place});
    keep_name(&window);
    println!("{id} {ticket} adopted from {} ({}) as window '{name}'. Open it: {}", p.place, p.name, jump_hint(&run));
    runs.insert(id.clone(), run);
    save_runs(&ctx, &runs)
}

pub fn status(args: &[String]) -> Res<()> {
    let ctx = Ctx::load()?;
    let (mut runs, live, old) = (load_runs(&ctx.runs)?, sessions()?, Cache::load(&ctx.prs)?);
    let items = load_items(&ctx.todo)?;
    let mut given: HashMap<String, String> = HashMap::new();
    for arg in args {
        let (ticket, status) = arg.split_once('=').ok_or(format!("expected ABC-<n>=<status>, got {arg}"))?;
        given.insert(ticket.into(), status.to_lowercase());
    }
    let wanted = open_tickets(&ctx, &items, &runs);
    let missing: Vec<&str> = wanted.iter().filter(|t| !given.contains_key(*t)).map(String::as_str).collect();
    if !missing.is_empty() {
        let list = missing.join(" ");
        return Err(format!("look up these tickets first and pass them as ABC-<n>=<status>: {list}"));
    }
    for run in runs.values_mut() {
        if let Some(status) = given.get(text(run, "ticket")) {
            set(run, "ticket_status", Some(json!(status)));
        }
    }
    let (mut cache, urls, fresh) = refresh(&ctx, &items, &runs, &old);
    cache.ticket_status = wanted.iter().map(|t| (t.clone(), json!(given[t]))).collect();
    cache.tickets_at = epoch();

    println!("== tickets");
    for item in items.iter().filter(|i| is_open(i)) {
        for ticket in ctx.item_tickets(item, runs.get(text(item, "id"))) {
            let (before, after) = (old.ticket_status(&ticket).unwrap_or_default(), &given[&ticket]);
            if before != after {
                let mark = if before.is_empty() { "NEW" } else { "CHANGED" };
                println!("{mark} {} {ticket} {before} -> {after}", text(item, "id"));
            }
        }
    }
    println!("checked {} tickets", wanted.len());

    println!("== PRs");
    for item in items.iter().filter(|i| is_open(i)) {
        report_prs(&ctx, item, runs.get(text(item, "id")), &live, &old, &cache, &fresh);
    }
    println!("checked {} of {} PRs", fresh.len(), urls.len());

    let (blind, mine) = unlinked_prs(&ctx, &items, &runs, &cache);
    match mine {
        None => println!("FAILED your recent PRs could not be listed"),
        Some(prs) if !blind.is_empty() => {
            println!("== your recent PRs to match with {} (no ticket or PR linked)", blind.join(" "));
            let seen = |p: &Value| format!("{} {}", text(p, "url"), text(p, "state"));
            for pr in prs.iter().filter(|p| !old.seen.contains(&seen(p))) {
                println!("{} {} {}", text(pr, "state"), text(pr, "url"), text(pr, "title"));
            }
            cache.seen = prs.iter().map(seen).collect();
        }
        Some(_) => {}
    }

    println!("== workers");
    let mut closed = vec![];
    for (id, run) in runs.iter_mut() {
        let Some(item) = items.iter().find(|i| text(i, "id") == id) else { continue };
        if check_worker(&ctx, id, item, run, &live, &old, &cache, &fresh) {
            closed.push(id.clone());
        }
    }
    for id in &closed {
        runs.shift_remove(id);
    }
    let session = ctx.session();
    let listed = tmux(&["list-windows", "-t", &format!("={session}"), "-F", "#{window_id} #{window_name}"]).stdout;
    for (window, name) in listed.lines().filter_map(|l| l.split_once(' ')) {
        if name != "board" && !runs.values().any(|r| text(r, "window") == window) {
            println!("UNTRACKED window {session}:{name}, no todo item; close it by hand if it is finished");
        }
    }
    save_runs(&ctx, &runs)?;
    cache.save(&ctx.prs)?;
    println!("== other sessions");
    scan(true, true)?;
    println!("active workers: {}", runs.values().filter(|r| text(r, "state") != "done").count());
    Ok(())
}

fn report_prs(ctx: &Ctx, item: &Value, run: Option<&Value>, live: &Obj, old: &Cache, cache: &Cache, fresh: &Obj) {
    let id = text(item, "id");
    for url in item_prs(ctx, item, run, cache) {
        let label = pr_label(fresh.get(&url));
        if !fresh.contains_key(&url) {
            println!("FAILED {id} {url} could not be read");
        } else if !old.prs.contains_key(&url) {
            println!("NEW {id} {url} {label}");
        } else if pr_label(old.pr(&url)) != label {
            println!("CHANGED {id} {url} {} -> {label}", pr_label(old.pr(&url)));
        }
    }
    let Some(reason) = close_reason(ctx, item, fresh, cache) else { return };
    let title = text(item, "title");
    if let Some(run) = run.filter(|r| is_live(r, live) && !worker::signed_off(r, live)) {
        println!(
            "HOLD {id} {title}: {reason}, but its worker has not signed off (no SESSION COMPLETE as its last word); \
             keep the item open: {}",
            jump_hint(run)
        );
        return;
    }
    let own = |u: &String| text(item, "key").ends_with(&format!("#{}", pr_number(u)));
    let is_open_now = |u: &String| fresh.get(u).is_some_and(|p| text(p, "state") == "OPEN");
    let others: Vec<String> =
        item_prs(ctx, item, None, cache).into_iter().filter(|u| is_open_now(u) && !own(u)).collect();
    if others.is_empty() {
        println!("CLOSE {id} {title}: {reason}");
    } else {
        println!("CHECK {id} {title}: {reason}, but still open: {}", pr_text(&others, cache));
    }
}

/// Reports one worker and answers the gates a standing rule covers. True when its window was closed.
#[allow(clippy::too_many_arguments)]
fn check_worker(
    ctx: &Ctx,
    id: &str,
    item: &Value,
    run: &mut Value,
    live: &Obj,
    old: &Cache,
    cache: &Cache,
    fresh: &Obj,
) -> bool {
    let ticket = text(run, "ticket").to_string();
    let prs = unique(ctx.item_tickets(item, Some(run)).iter().flat_map(|t| cache.ticket_prs(t)));
    let checked: Vec<&Value> = prs.iter().filter_map(|u| fresh.get(u)).collect();
    let waits = |p: &&Value| text(p, "state") == "OPEN" && text(p, "review") == "REVIEW_REQUIRED";
    if has_status(run, live, "busy") || (!checked.is_empty() && !checked.iter().any(waits)) {
        set(run, "parked", None);
    }
    let done = is_done(text(run, "ticket_status"));
    let left = if done && is_open(item) && has_status(run, live, "idle") {
        worker::followups_left(ctx, run, cache)
    } else {
        vec![]
    };
    set(run, "followups", (!left.is_empty()).then(|| json!(left)));

    let before = run.get("state").and_then(Value::as_str).unwrap_or("None").to_string();
    let status = worker::status_of(ctx, item, Some(run), live, cache);
    set_state(run, status);
    worker::paint(run, status);
    let ticket_status = Some(text(run, "ticket_status")).filter(|s| !s.is_empty()).unwrap_or("?");
    let pr_list = Some(pr_text(&prs, cache)).filter(|s| !s.is_empty()).unwrap_or("none".into());
    println!(
        "{} {id} {ticket} {before} -> {} | ticket: {ticket_status} | PRs: {pr_list}",
        if status.name() == before { "same" } else { "CHANGED" },
        status.name()
    );
    if !left.is_empty() {
        let left = left.join(" ");
        println!("FOLLOW-UPS {id} {ticket} done, left: {left}; window kept to go on there: {}", jump_hint(run));
        return false;
    }
    if !is_live(run, live) && worker::window_idle(run) {
        tmux(&["kill-window", "-t", text(run, "window")]);
        println!("GONE {id} {ticket}: Claude session ended, tab closed; item stays open on its ticket status");
        return true;
    }
    if worker::finished(ctx, item, run, live, cache) {
        let Some((recap, path)) = worker::take_recap(ctx, id, run) else {
            println!(
                "KEPT {id} {ticket}: signed off, but no recap could be saved; window left open: {}",
                jump_hint(run)
            );
            return false;
        };
        tmux(&["kill-window", "-t", text(run, "window")]);
        println!(
            "CLOSED {id} {ticket}: ticket {ticket_status}, worker window closed",
            ticket_status = text(run, "ticket_status")
        );
        println!("    recap: {recap}\n    saved: {path}");
        return true;
    }

    let review = |p: Option<&Value>| p.map(|p| text(p, "review").to_string()).unwrap_or_default();
    let newly_approved = prs.iter().filter(|u| {
        fresh.get(*u).is_some_and(|p| text(p, "state") == "OPEN")
            && review(fresh.get(*u)) == "APPROVED"
            && review(old.pr(u)) != "APPROVED"
    });
    let still_open = |u: &String| cache.pr(u).is_some_and(|p| text(p, "state") == "OPEN");
    let pending: Vec<String> = unique(strings(run, "approved_pending").into_iter().chain(newly_approved.cloned()))
        .into_iter()
        .filter(still_open)
        .collect();
    set(run, "approved_pending", Some(json!(pending)));
    let reply = last_reply(run, live);
    let (pane, window) = (text(run, "pane").to_string(), text(run, "window").to_string());
    if !pending.is_empty() && reply.is_some() {
        let names = pending.iter().map(|u| full_pr(u)).collect::<Vec<_>>().join(", ");
        send(&pane, &worker::approved_note(&ctx.user, &names, pending.len()));
        set(run, "approved_pending", Some(json!([])));
        println!("PR APPROVED {id} {ticket}: told {window} that {names} is approved");
        return false;
    }
    if status == Status::NeedsYou {
        let reply = reply.unwrap_or_default();
        let answers = worker::answers(&reply, &ctx.user);
        let key = worker::answer_key(&answers, &reply);
        if !answers.is_empty() && text(run, "auto_answered") != key {
            send(&pane, &answers.iter().map(|a| a.2.as_str()).collect::<Vec<_>>().join(" "));
            set(run, "auto_answered", Some(json!(key)));
            for (label, question, _) in &answers {
                let question: String = question.chars().take(120).collect();
                println!("{label} {id} {ticket}: answered in {window}: {question}");
            }
            return false;
        }
        println!("    asks: {}", worker::asks(run, live).unwrap_or("nothing (session gone)".into()));
    }
    if matches!(status, Status::NeedsYou | Status::InReview) || done {
        worker::tail(run).iter().for_each(|l| println!("    {l}"));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adopted_tabs_carry_the_ticket_once() {
        assert_eq!(adopted_name("", "ABC-12"), "abc-12");
        assert_eq!(adopted_name("fix 12 login", "ABC-12"), "fix 12 login");
        assert_eq!(adopted_name("login 123", "ABC-12"), "login 123 abc-12");
    }

    #[test]
    fn a_tie_between_mentions_names_no_ticket() {
        let m = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(main_mention(&m("A-1 A-1 A-2 A-1")), ["A-1"]);
        assert!(main_mention(&m("A-1 A-1 A-1 A-2 A-2 A-2")).is_empty());
        assert!(main_mention(&m("A-1 A-1")).is_empty());
    }

    #[test]
    fn options_and_labels() {
        let mut args: Vec<String> = ["T1", "--note", "x y", "ABC-1"].map(String::from).to_vec();
        assert_eq!(take_option(&mut args, "--note").unwrap().unwrap(), "x y");
        assert_eq!(args, ["T1", "ABC-1"]);
        assert!(tab_label("one two three four").is_err());
        assert_eq!(tab_label(" Keda  Upgrade").unwrap(), "keda upgrade");
    }
}
