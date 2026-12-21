//! What a worker is doing, read from its Claude session and its tmux pane.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chrono::Local;
use regex::Regex;
use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::state::{Cache, Obj, blocked, is_done, is_open, text, unique};
use crate::tmux::{capture, send, tmux};

macro_rules! re {
    ($name:ident, $($pattern:expr),+) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!($($pattern),+)).unwrap());
    };
}

re!(TURN_END, r"^\s*✻ .*\bdone\b");
re!(SEVERITY_ROW, r"^\s*[|│]\s*\d+\s*[|│]\s*(P[123])\s*[|│]");
re!(GO_AHEAD, r"(?i)go-?ahead");
re!(PR_GATE, r"(?i)(go-?ahead|approv\w*|ok to|shall I|should I|may I|can I)");
re!(PR_ACTION, r"(?i)\b(push|pushing|(open|create|raise)\b.{0,25}\b(PRs?|pull requests?)|gh pr create)\b");
re!(
    PR_NOT,
    r"(?i)\b(merg\w*|apply|applies|destroy|delet\w*|reset\w*|discard\w*|drop\w*|revert\w*|forc\w*|",
    r"rebas\w*|amend\w*)\b"
);
re!(
    REVIEW_ASK,
    r"(?i)`?approve`?.{0,60}\b(table|rows?|findings|proposals?|override)\b",
    r"|\b(table|findings)\b.{0,60}`?approve`?"
);
re!(
    YES_ASK,
    r"(?i)^\W*(\d+\.\s*)?(should|shall|may|can) i\b|^\W*(do you )?want me to\b|^\W*ok(ay)? to\b",
    r"|^\W*(go ahead|proceed)\b|\bwant (it|them|both|these|this)\b"
);
re!(YES_ALT, r"(?i)\bor\b|\bwhich\b|\bwhether\b|\beither\b|/");
re!(
    YES_NOT,
    r"(?i)\b(appl(y|ies|ied)|destroy\w*|delet\w*|remov\w*|drop\w*|merg\w*|sync\w*|deploy\w*|roll\s?out|",
    r"rollback|restart\w*|scal(e|ing)|rotat\w*|revok\w*|terminat\w*|purg\w*|prun\w*|wip\w*|forc\w*|",
    r"kubectl|helm|tofu|terraform|state|import|taint|drain|cordon|failover|promot\w*|downgrad\w*|",
    r"upgrad\w*|disabl\w*|enabl\w*|shut\w*|stop\w*|kill\w*|reset\w*|truncat\w*|migrat\w*|",
    r"prod\w*|cluster|console|upstream|teams|channel|slack|email|publish\w*|release|clos\w*|re-?scop\w*|",
    r"cancel\w*|archiv\w*|assign\w*|reassign\w*|reject\w*|supersed\w*)\b"
);
re!(YES_DESIGN, r"(?i)\boptions?\b|recommend\w*|trade-?offs?|alternatives?|\bvs\.?\b|\bdesign\b");
re!(TABLE_RULE, r"^\s*\|[\s:|-]+\|\s*$");
re!(FOLLOW_UPS, r"(?i)follow-?ups?|downstream");
re!(CHROME, r"^\s*[─❯⏵]");
re!(RECAP_TRAILER, r"\s*\(turn off recaps in /config\)\s*$");

pub const PR_WAIT: &str = " Once the PR is open, wait for its approval without asking about it; /briefing tells you here when it is approved.";

pub fn launch_go_ahead(user: &str) -> String {
    format!(
        "Standing go-ahead from {user} for this ticket: push the branch and open the PR as soon as the commits are in \
         place and the review is settled, without asking; merges, applies and every other approval still wait for \
         {user}.{PR_WAIT}"
    )
}

pub fn approved_note(user: &str, names: &str, count: usize) -> String {
    let subject = if count == 1 { format!("PR {names} is") } else { format!("PRs {names} are") };
    format!(
        "{subject} approved (sent by /briefing). Go on with the next step that needs no approval from {user}, such as \
         a read-only plan; merging, applying and every other approval still wait for {user}."
    )
}

fn review_reply(user: &str) -> String {
    format!(
        "approve - {user}'s standing rule, sent by /briefing: the findings table has no P1 row, so every row keeps its \
         Proposed value. This answers the table only; every other question in your last message still waits for {user}."
    )
}

fn pr_reply(user: &str) -> String {
    format!(
        "Go-ahead from {user} (sent by /briefing): push and open the PR(s) now, running first any review the skill \
         still requires. This covers the push and the PR only; merges, applies, review-finding decisions and every \
         other approval still wait for {user}.{PR_WAIT}"
    )
}

fn yes_reply(user: &str, question: &str) -> String {
    format!(
        "yes - {user}'s standing rule, sent by /briefing for a single yes/no question that changes no infra: go ahead \
         with exactly what you asked: \"{}\". Anything that applies, merges, deletes or changes live infrastructure \
         still waits for {user}.",
        question.replace('"', "'")
    )
}

fn session<'a>(run: &Value, live: &'a Obj) -> Option<&'a Value> {
    live.get(text(run, "session_id"))
}

pub fn is_live(run: &Value, live: &Obj) -> bool {
    session(run, live).is_some()
}

pub fn has_status(run: &Value, live: &Obj, status: &str) -> bool {
    session(run, live).is_some_and(|s| text(s, "status") == status)
}

/// What an open worker that is not busy waits for.
pub fn asks(run: &Value, live: &Obj) -> Option<String> {
    let s = session(run, live)?;
    if text(s, "status") == "waiting" || text(s, "state") == "blocked" {
        let what = text(s, "waitingFor");
        return Some(if what.is_empty() { "your input" } else { what }.into());
    }
    (text(s, "status") == "idle").then(|| "your reply (turn ended)".into())
}

/// The last reply on a captured screen, when its input box is empty.
fn parse_reply(screen: &str) -> Option<Vec<String>> {
    let raw: Vec<&str> = screen.lines().collect();
    let prompt = raw.iter().rev().find(|l| l.trim_start().starts_with('❯'))?;
    if prompt.replace('\u{a0}', " ").trim() != "❯" {
        return None;
    }
    let ends: Vec<usize> = (0..raw.len()).filter(|&i| TURN_END.is_match(raw[i])).collect();
    let end = *ends.last()?;
    let start = if ends.len() > 1 { ends[ends.len() - 2] + 1 } else { 0 };
    Some(raw[start..end].iter().filter(|l| !l.trim().is_empty()).map(|l| l.trim_end().to_string()).collect())
}

/// The lines of an idle worker's last reply, when its input box is empty.
pub fn last_reply(run: &Value, live: &Obj) -> Option<Vec<String>> {
    if !has_status(run, live, "idle") {
        return None;
    }
    parse_reply(&capture(text(run, "pane"), 400))
}

fn last(lines: &[String], n: usize) -> &[String] {
    &lines[lines.len().saturating_sub(n)..]
}

fn asks_question(line: &str) -> bool {
    line.trim_end().ends_with('?')
}

/// The asking line, when the reply holds a findings table with no P1 row and asks to approve it.
fn review_gate(reply: &[String]) -> Option<String> {
    let severities: Vec<String> =
        reply.iter().filter_map(|l| SEVERITY_ROW.captures(l)).map(|c| c[1].to_string()).collect();
    if severities.is_empty() || severities.iter().any(|s| s == "P1") {
        return None;
    }
    let ask = last(reply, 12).iter().rev().find(|l| REVIEW_ASK.is_match(l) && !PR_NOT.is_match(l))?;
    Some(ask.trim().into())
}

/// The asking line, when one line asks only for the push or PR go-ahead. The go-ahead word and the action must
/// share that line: anything looser matches design questions that merely mention a PR.
fn pr_gate(reply: &[String]) -> Option<String> {
    let asking = |l: &&String| {
        (asks_question(l) || GO_AHEAD.is_match(l))
            && PR_GATE.is_match(l)
            && PR_ACTION.is_match(l)
            && !PR_NOT.is_match(l)
    };
    last(reply, 12).iter().rev().find(asking).map(|l| l.trim().into())
}

/// The question, when the reply asks exactly one yes/no "should I go on" question that changes no infra.
fn yes_gate(reply: &[String]) -> Option<String> {
    if reply.iter().any(|l| SEVERITY_ROW.is_match(l) || YES_DESIGN.is_match(l)) {
        return None;
    }
    let end = last(reply, 10);
    let mut questions = end.iter().filter(|l| asks_question(l));
    let (question, marks) = (questions.next()?.trim(), end.iter().map(|l| l.matches('?').count()).sum::<usize>());
    let allowed = YES_ASK.is_match(question) && !YES_ALT.is_match(question) && !YES_NOT.is_match(question);
    (questions.next().is_none() && marks == 1 && allowed).then(|| question.into())
}

/// (label, question, reply) for every gate of the last reply that a standing rule answers.
pub fn answers(reply: &[String], user: &str) -> Vec<(&'static str, String, String)> {
    let mut found = vec![];
    if let Some(q) = review_gate(reply) {
        found.push(("REVIEW APPROVED", q, review_reply(user)));
    }
    if let Some(q) = pr_gate(reply) {
        found.push(("PR GO-AHEAD", q, pr_reply(user)));
    }
    if found.is_empty()
        && let Some(q) = yes_gate(reply)
    {
        let text = yes_reply(user, &q);
        found.push(("YES", q, text));
    }
    found
}

/// The worker's last word is SESSION COMPLETE. No verdict, or a question after it, means it still waits for the
/// user, and closing it would lose that question.
fn reply_signed_off(reply: &[String]) -> bool {
    let verdict = reply.iter().rposition(|l| l.contains("SESSION COMPLETE"));
    !reply.iter().any(|l| l.contains("SESSION INCOMPLETE"))
        && verdict.is_some_and(|i| !reply[i + 1..].iter().any(|l| asks_question(l)))
}

pub fn signed_off(run: &Value, live: &Obj) -> bool {
    last_reply(run, live).is_some_and(|r| reply_signed_off(&r))
}

fn other_tickets_open(ctx: &Ctx, item: &Value, run: &Value, cache: &Cache) -> bool {
    ctx.item_tickets(item, Some(run)).iter().any(|t| t != text(run, "ticket") && !cache.ticket_done(t))
}

pub fn finished(ctx: &Ctx, item: &Value, run: &Value, live: &Obj, cache: &Cache) -> bool {
    is_done(text(run, "ticket_status")) && !other_tickets_open(ctx, item, run, cache) && signed_off(run, live)
}

/// Open PRs of the item's tickets that still wait for an approval.
pub fn awaiting_approval(ctx: &Ctx, item: &Value, run: &Value, cache: &Cache) -> Vec<String> {
    let waits = |u: &String| {
        cache.pr(u).is_some_and(|p| {
            text(p, "state") == "OPEN" && !matches!(text(p, "review"), "APPROVED" | "CHANGES_REQUESTED")
        })
    };
    ctx.item_tickets(item, Some(run)).iter().flat_map(|t| cache.ticket_prs(t)).filter(waits).collect()
}

fn asks_at_end(run: &Value, live: &Obj) -> bool {
    last_reply(run, live).is_some_and(|r| last(&r, 10).iter().any(|l| asks_question(l)))
}

pub fn has_followups(run: &Value) -> bool {
    run["followups"].as_array().is_some_and(|a| !a.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    NeedsYou,
    ToDo,
    InReview,
    Working,
    Waiting,
    Done,
}

impl Status {
    pub const ALL: [Status; 6] =
        [Status::NeedsYou, Status::ToDo, Status::InReview, Status::Working, Status::Waiting, Status::Done];

    pub fn name(self) -> &'static str {
        self.look().0
    }

    /// (name, chat marker, ANSI colour, tmux window style)
    pub fn look(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Status::NeedsYou => ("needs you", "🟥", "1;31", "fg=white,bg=red,bold"),
            Status::ToDo => ("to do", "⬜", "0;37", "default"),
            Status::InReview => ("in review", "🟪", "0;36", "fg=black,bg=cyan"),
            Status::Working => ("working", "🟨", "0;33", "fg=black,bg=yellow"),
            Status::Waiting => ("waiting", "⬛", "0;90", "fg=colour250,bg=colour238"),
            Status::Done => ("done", "🟩", "0;32", "fg=black,bg=green"),
        }
    }
}

pub fn status_of(ctx: &Ctx, item: &Value, run: Option<&Value>, live: &Obj, cache: &Cache) -> Status {
    let busy = |r: &Value| has_status(r, live, "busy");
    if !is_open(item) {
        return match run {
            Some(r) if is_live(r, live) && !signed_off(r, live) => {
                if busy(r) {
                    Status::Working
                } else {
                    Status::NeedsYou
                }
            }
            _ => Status::Done,
        };
    }
    let Some(run) = run.filter(|r| is_live(r, live) || has_followups(r)) else {
        if blocked(item) {
            return Status::Waiting;
        }
        // Work may run in a session this tool did not start; then the ticket is the only signal.
        let tickets = ctx.item_tickets(item, None);
        let any = |s: &str| tickets.iter().any(|t| cache.ticket_status(t) == Some(s));
        return match () {
            _ if any("in progress") => Status::Working,
            _ if any("in review") => Status::InReview,
            _ => Status::ToDo,
        };
    };
    if has_followups(run) {
        return Status::NeedsYou;
    }
    if blocked(item) && !busy(run) {
        return Status::Waiting;
    }
    if busy(run) {
        return Status::Working;
    }
    if is_done(text(run, "ticket_status")) && !other_tickets_open(ctx, item, run, cache) {
        return if signed_off(run, live) { Status::Done } else { Status::NeedsYou };
    }
    let for_review = !text(run, "parked").is_empty() || !awaiting_approval(ctx, item, run, cache).is_empty();
    if has_status(run, live, "idle") && for_review && !asks_at_end(run, live) {
        return Status::InReview;
    }
    Status::NeedsYou
}

/// Tab colour and emoji per status; the current tab keeps the colour and is underlined to stand out.
pub fn paint(run: &Value, status: Status) {
    let (_, mark, _, style) = status.look();
    let current = if style == "default" { style.to_string() } else { format!("{style},underscore") };
    let format = "#{@task_status} #I:#W#{?window_flags,#{window_flags}, }";
    for (option, value) in [
        ("@task_status", mark),
        ("window-status-style", style),
        ("window-status-current-style", &current),
        ("window-status-format", format),
        ("window-status-current-format", format),
    ] {
        tmux(&["set-option", "-w", "-t", text(run, "window"), option, value]);
    }
}

/// One line of evidence for an item: what its worker waits for, or why it is on the list.
pub fn detail(ctx: &Ctx, item: &Value, run: Option<&Value>, live: &Obj, cache: &Cache) -> String {
    let (on, until) = (text(item, "blocked_on"), text(item, "blocked_until"));
    let Some(run) = run else {
        return if on.is_empty() { text(item, "why").into() } else { format!("waits for {on}") };
    };
    let ticket = text(run, "ticket").to_string();
    let mut parts = vec![ticket.clone()];
    if blocked(item) && !has_status(run, live, "busy") {
        parts.push(format!("waits for {}", if on.is_empty() { until } else { on }));
        if !until.is_empty() {
            parts.push(format!("until {until}"));
        }
        return parts.join(" | ");
    }
    if has_followups(run) {
        let left = crate::state::strings(run, "followups").join(", ");
        return format!("{ticket} done | follow-ups left: {left} - go on in this window, or done {}", text(item, "id"));
    }
    let waiting = awaiting_approval(ctx, item, run, cache);
    if !waiting.is_empty() && has_status(run, live, "idle") && !asks_at_end(run, live) {
        let numbers: Vec<String> = waiting.iter().map(|u| format!("#{}", crate::ctx::pr_number(u))).collect();
        return format!("{ticket} | waits for approval of {}", numbers.join(", "));
    }
    if !text(run, "ticket_status").is_empty() {
        parts.push(text(run, "ticket_status").into());
    }
    if !text(run, "parked").is_empty() {
        parts.push(format!("waits for {}", text(run, "parked")));
    } else if let Some(wants) = asks(run, live) {
        parts.push(format!("asks: {wants}"));
    }
    parts.join(" | ")
}

/// The last lines of a pane, without the input box.
pub fn tail(run: &Value) -> Vec<String> {
    let screen = capture(text(run, "pane"), 60);
    let lines: Vec<String> = screen
        .lines()
        .filter(|l| !l.trim().is_empty() && !CHROME.is_match(l))
        .map(|l| l.trim_end().to_string())
        .collect();
    last(&lines, 14).to_vec()
}

/// True when the worker window is gone or every pane in it is only a shell prompt.
pub fn window_idle(run: &Value) -> bool {
    let format = "#{pane_current_command} #{pane_dead}";
    let out = tmux(&["list-panes", "-t", text(run, "window"), "-F", format]);
    let shell = |c: &str| matches!(c.trim_start_matches('-'), "fish" | "zsh" | "bash" | "sh" | "login");
    !out.ok || out.stdout.lines().all(|l| l.rsplit_once(' ').is_some_and(|(cmd, dead)| dead == "1" || shell(cmd)))
}

fn parse_recap(screen: &str) -> Option<String> {
    let raw: Vec<&str> = screen.lines().collect();
    let start = raw.iter().rposition(|l| l.trim_start().starts_with("※ recap:"))?;
    let ends = |l: &&&str| !l.trim().is_empty() && !l.trim_start().starts_with(['❯', '─']);
    let block: Vec<&str> = raw[start..].iter().take_while(ends).map(|l| l.trim()).collect();
    let joined = block.join(" ");
    let body = joined.trim_start_matches("※ recap:").trim();
    Some(RECAP_TRAILER.replace(body, "").into_owned())
}

/// The SESSION COMPLETE gate table, if it is still on the screen.
fn parse_final_table(screen: &str) -> Vec<String> {
    let raw: Vec<&str> = screen.lines().collect();
    let Some(end) = raw.iter().rposition(|l| l.contains("SESSION COMPLETE")) else { return vec![] };
    let mut start = end;
    while start > 0 && raw[start - 1].trim().starts_with(['│', '├', '┌', '╭', '└', '╰', '|']) {
        start -= 1;
    }
    raw[start..=end].iter().map(|l| l.trim_end().to_string()).collect()
}

fn followup_rows(table: &[String]) -> String {
    let (mut groups, mut group): (Vec<String>, Vec<&str>) = (vec![], vec![]);
    for line in table {
        let l = line.trim_start();
        if l.starts_with(['├', '┌', '└', '╭', '╰']) || TABLE_RULE.is_match(line) {
            groups.push(std::mem::take(&mut group).join(" "));
        } else if l.starts_with('|') {
            groups.push(line.clone());
        } else {
            group.push(line);
        }
    }
    groups.push(group.join(" "));
    groups.into_iter().filter(|g| FOLLOW_UPS.is_match(g)).collect::<Vec<_>>().join(" ")
}

/// Tickets in the follow-up rows of the worker's final gate table that are not done yet.
pub fn followups_left(ctx: &Ctx, run: &Value, cache: &Cache) -> Vec<String> {
    let rows = followup_rows(&parse_final_table(&capture(text(run, "pane"), 400)));
    unique(ctx.mentions(&rows, false))
        .into_iter()
        .filter(|t| t != text(run, "ticket") && !cache.ticket_done(t))
        .collect()
}

/// Ask the worker for /recap, wait for a new one, and save it with its final table: (recap, saved path).
pub fn take_recap(ctx: &Ctx, id: &str, run: &Value) -> Option<(String, String)> {
    let pane = text(run, "pane");
    let before = parse_recap(&capture(pane, 400));
    send(pane, "/recap");
    let started = Instant::now();
    let mut recap = before.clone();
    while started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_secs(3));
        let current = parse_recap(&capture(pane, 400));
        if current.is_some() && current != before {
            recap = current;
            break;
        }
    }
    let recap = recap.filter(|r| !r.is_empty())?;
    let ticket = text(run, "ticket");
    let mut body = format!("# {ticket} ({id}) - worker recap\n\n");
    if let Some(url) = ctx.ticket_url(ticket) {
        body += &format!("{url}\n\n");
    }
    body += &format!("{recap}\n");
    let table = parse_final_table(&capture(pane, 400));
    if !table.is_empty() {
        body += &format!("\n```\n{}\n```\n", table.join("\n"));
    }
    let path = ctx.recaps.join(format!("{}-{ticket}.md", Local::now().format("%Y-%m-%d-%H%M")));
    std::fs::create_dir_all(&ctx.recaps).and_then(|()| std::fs::write(&path, body)).ok()?;
    Some((recap, path.display().to_string()))
}

/// Identifies one question, so it is answered once.
pub fn answer_key(answers: &[(&'static str, String, String)], reply: &[String]) -> String {
    use sha1::{Digest, Sha1};
    let digest = Sha1::digest(reply.join("\n").as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let questions: Vec<&str> = answers.iter().map(|a| a.1.as_str()).collect();
    format!("{} #{hex}", questions.join(" | "))
}

pub fn set(run: &mut Value, key: &str, value: Option<Value>) {
    if let Some(o) = run.as_object_mut() {
        match value {
            Some(v) => drop(o.insert(key.into(), v)),
            None => drop(o.shift_remove(key)),
        }
    }
}

pub fn set_state(run: &mut Value, status: Status) {
    set(run, "state", Some(json!(status.name())));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(String::from).collect()
    }

    fn labels(reply: &str) -> Vec<&'static str> {
        answers(&lines(reply), "Sam").into_iter().map(|a| a.0).collect()
    }

    #[test]
    fn reads_the_last_turn_only_with_an_empty_input_box() {
        let screen = "old\n✻ Baked, done\nnew line\n\nShould I go on?\n✻ Cooked, done\n───\n❯\u{a0}\n";
        assert_eq!(parse_reply(screen).unwrap(), ["new line", "Should I go on?"]);
        assert_eq!(parse_reply(&screen.replace("❯\u{a0}", "❯ typing")), None);
        assert_eq!(parse_reply("no turn yet\n❯ \n"), None);
    }

    #[test]
    fn pr_gate_needs_the_go_ahead_and_the_action_on_one_line() {
        assert_eq!(labels("All checks pass.\nShould I push and open the PR?"), ["PR GO-AHEAD"]);
        assert_eq!(labels("Should I push, merge and apply?"), [""; 0]);
        assert_eq!(labels("The PR is large.\nWhich option do you prefer?"), [""; 0]);
    }

    #[test]
    fn findings_with_a_p1_row_stay_with_the_user() {
        let table = "| 1 | P2 | typo | fix |\n| 2 | P3 | name | skip |\nReply approve to accept the table.";
        assert_eq!(labels(table), ["REVIEW APPROVED"]);
        assert_eq!(labels(&table.replace("P2", "P1")), [""; 0]);
    }

    #[test]
    fn yes_only_for_one_harmless_question() {
        assert_eq!(labels("Done.\nShould I add this note to the ticket?"), ["YES"]);
        for no in [
            "Should I delete the old bucket?",
            "Should I use A or B?",
            "Should I restart the pod?",
            "Should I add a note?\nShould I add a label?",
            "I recommend A.\nShould I add this note?",
        ] {
            assert_eq!(labels(no), [""; 0], "{no}");
        }
    }

    #[test]
    fn signed_off_means_nothing_asked_after_the_verdict() {
        assert!(reply_signed_off(&lines("Should I?\nSESSION COMPLETE\nAll merged.")));
        assert!(!reply_signed_off(&lines("SESSION COMPLETE\nPost this draft?")));
        assert!(!reply_signed_off(&lines("SESSION INCOMPLETE")));
        assert!(!reply_signed_off(&lines("All merged.")));
    }

    #[test]
    fn follow_up_rows_of_both_table_styles() {
        let boxed =
            "│ Merged │ yes ABC-1 │\n├──┼──┤\n│ Follow-ups filed │ ABC-2 │\n│ │ ABC-3 │\n└──┴──┘\nSESSION COMPLETE";
        assert_eq!(followup_rows(&parse_final_table(boxed)), "│ Follow-ups filed │ ABC-2 │ │ │ ABC-3 │");
        let md = "| Merged | ABC-1 |\n|---|---|\n| Downstream consumers | ABC-4 |\nSESSION COMPLETE";
        assert_eq!(followup_rows(&parse_final_table(md)), "| Downstream consumers | ABC-4 |");
    }

    #[test]
    fn recap_without_its_trailer() {
        let screen = "x\n※ recap: Shipped it,\n  tests pass. (turn off recaps in /config)\n\n❯\n";
        assert_eq!(parse_recap(screen).unwrap(), "Shipped it, tests pass.");
    }
}
