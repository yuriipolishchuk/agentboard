use std::collections::HashMap;

use chrono::Local;
use regex::Regex;
use serde_json::Value;

use crate::ctx::{Ctx, is_pr, pr_number};
use crate::github::{item_prs, pr_label, shown_prs};
use crate::state::{Cache, Obj, Res, age, clock, is_open, load_items, load_runs, strings, text};
use crate::worker::{Status, asks, detail, status_of};

pub struct Row {
    pub item: Value,
    pub run: Option<Value>,
    pub status: Status,
}

impl Row {
    pub fn id(&self) -> &str {
        text(&self.item, "id")
    }

    pub fn window(&self) -> Option<&str> {
        self.run.as_ref().map(|r| text(r, "window"))
    }
}

/// (priority, word, chat marker, ANSI chip)
const URGENCY: [(&str, &str, &str, &str); 3] =
    [("P0", "NOW", "🔴", "1;97;41"), ("P1", "TODAY", "🟠", "1;30;43"), ("P2", "LATER", "🔵", "1;97;44")];

pub fn rows(ctx: &Ctx, live: &Obj, cache: &Cache) -> Res<Vec<Row>> {
    let runs = load_runs(&ctx.runs)?;
    let mut rows: Vec<Row> = load_items(&ctx.todo)?
        .into_iter()
        .filter(is_open)
        .map(|item| {
            let run = runs.get(text(&item, "id")).cloned();
            let status = status_of(ctx, &item, run.as_ref(), live, cache);
            Row { item, run, status }
        })
        .collect();
    rows.sort_by_cached_key(|r| {
        (text(&r.item, "priority").to_string(), r.status as u8, text(&r.item, "opened_utc").to_string())
    });
    Ok(rows)
}

fn paint(code: &str, body: &str) -> String {
    format!("\x1b[{code}m{body}\x1b[0m")
}

fn cut(body: &str, width: usize) -> String {
    if body.chars().count() <= width {
        return body.into();
    }
    body.chars().take(width.saturating_sub(1)).chain(['…']).collect()
}

fn pad(body: &str, width: usize) -> String {
    format!("{body:<width$}")
}

fn fit(body: &str, width: usize) -> String {
    pad(&cut(&body.split_whitespace().collect::<Vec<_>>().join(" "), width), width)
}

/// Texts joined with "; ", each a terminal hyperlink when it has a url, padded by visible length.
fn linked_cell(pairs: &[(Option<String>, String)], width: usize) -> String {
    let (mut out, mut used) = (String::new(), 0);
    for (url, body) in pairs {
        let sep = if out.is_empty() { "" } else { "; " };
        let room = width.saturating_sub(used + sep.len());
        if room == 0 {
            break;
        }
        let body = cut(body, room);
        used += sep.len() + body.chars().count();
        out += sep;
        out += &match url {
            Some(u) => format!("\x1b]8;;{u}\x1b\\{body}\x1b]8;;\x1b\\"),
            None => body,
        };
    }
    if out.is_empty() { fit("-", width) } else { out + &" ".repeat(width - used) }
}

#[derive(Default)]
pub struct Screen {
    pub text: String,
    /// Screen line -> row index, for clicks.
    pub clicks: HashMap<usize, usize>,
    /// Number key -> worker window.
    pub jumps: HashMap<char, String>,
}

pub struct View<'a> {
    pub width: usize,
    /// None prints the whole board; a height keeps a fixed header and footer and scrolls the body.
    pub height: Option<usize>,
    pub selected: Option<&'a str>,
    /// (item id, new status) that waits for y.
    pub ask: Option<(&'a str, &'a str)>,
}

/// Screen line of the "? help" label.
pub const HELP_LINE: usize = 2;

pub fn render(ctx: &Ctx, live: &Obj, cache: &Cache, rows: &[Row], view: &View) -> Screen {
    let mut screen = Screen::default();
    let width = view.width.max(100);
    let title = match &ctx.prefix {
        Some(p) => format!(" {p} TASKS "),
        None => " TASKS ".into(),
    };
    let counts: Vec<String> = Status::ALL
        .iter()
        .map(|s| (s, rows.iter().filter(|r| r.status == *s).count()))
        .filter(|(_, n)| *n > 0)
        .map(|(s, n)| paint(s.look().2, &format!("● {} {n}", s.name())))
        .collect();
    let keys = match view.height {
        Some(_) => paint("1;97;44", " ? help ") + &paint("0;90", "  enter jump, d done, x drop"),
        None => paint("0;90", "keys: 1-9 jump to a worker, prefix+0 back here, r refresh"),
    };
    let checked = format!(" checked: PRs {}  tickets {}   ", clock(cache.prs_at), clock(cache.tickets_at));
    let mut head = vec![
        paint("1;97;100", &title) + &Local::now().format("  %a %d %b %H:%M    ").to_string() + &counts.join("   "),
        paint("0;90", &checked) + &keys,
    ];
    for row in rows.iter().filter(|r| r.status == Status::NeedsYou) {
        if let Some(run) = &row.run {
            let wants = asks(run, live).unwrap_or("session gone".into());
            head.push(
                paint("1;97;41", &format!(" ▶ {} {} asks: {wants} ", row.id(), text(run, "ticket")))
                    + &paint("0;90", &format!("  tmux switch-client -t '{}'", text(run, "window"))),
            );
        }
    }

    let columns = [
        ("Status", 12),
        ("Pri", 3),
        ("ID", 5),
        ("Ticket", 7),
        ("Sz", 2),
        ("Age", 4),
        ("Item", 0),
        ("State", 11),
        ("PRs", 44),
    ];
    let fixed: usize = columns.iter().map(|c| c.1).sum::<usize>() + 3 * columns.len() + 1;
    let item_width = width.saturating_sub(fixed).max(20);
    let widths = columns.map(|c| if c.1 == 0 { item_width } else { c.1 });
    let bar = paint("0;90", "│");
    let rule = |left: &str, middle: &str, right: &str| {
        let cells: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        paint("0;90", &format!("{left}{}{right}", cells.join(middle)))
    };
    let line = |cells: &[String], edge: &str| {
        let cells: Vec<String> = cells.iter().map(|c| format!(" {c} ")).collect();
        format!("{edge}{}{bar}", cells.join(&bar))
    };
    let names: Vec<String> = columns.iter().zip(widths).map(|(c, w)| paint("1", &pad(c.0, w))).collect();
    head.push(line(&names, " "));

    let (mut body, mut row_line) = (Vec::new(), HashMap::new());
    for (priority, word, _, chip) in URGENCY {
        let group: Vec<(usize, &Row)> =
            rows.iter().enumerate().filter(|(_, r)| text(&r.item, "priority") == priority).collect();
        if group.is_empty() {
            continue;
        }
        body.push(paint(chip, &format!(" {priority} {word} ({}) ", group.len())));
        body.push(rule("╭", "┬", "╮"));
        for (n, row) in group {
            let (item, run) = (&row.item, row.run.as_ref());
            let picked = view.selected == Some(row.id());
            let mut key = ' ';
            if let Some(window) = row.window().filter(|_| screen.jumps.len() < 9) {
                key = char::from(b'1' + screen.jumps.len() as u8);
                screen.jumps.insert(key, window.into());
            }
            let colour = row.status.look().2;
            let needs_you = row.status == Status::NeedsYou;
            let label = fit_label(key, row.status.name(), widths[0]);
            let tickets = ctx.item_tickets(item, run);
            let states: Vec<&str> = tickets.iter().map(|t| cache.ticket_status(t).unwrap_or("?")).collect();
            let ticket_links: Vec<_> = tickets.iter().map(|t| (ctx.ticket_url(t), t.clone())).collect();
            let pr_links: Vec<_> = shown_prs(&item_prs(ctx, item, run, cache), cache)
                .into_iter()
                .map(|u| {
                    let label = format!("{} {}", ctx.short_pr(&u), pr_label(cache.pr(&u)));
                    (Some(u), label)
                })
                .collect();
            let title = if picked {
                "1;7"
            } else if needs_you {
                "1"
            } else {
                "0"
            };
            let urgent = match priority {
                "P0" => "1;31",
                "P1" => "1;33",
                _ => "0;34",
            };
            row_line.insert(n, body.len());
            body.push(line(
                &[
                    paint(if needs_you { "1;97;41" } else { colour }, &label),
                    paint(urgent, &fit(priority, widths[1])),
                    paint(if picked { "1;7" } else { colour }, &fit(row.id(), widths[2])),
                    linked_cell(&ticket_links, widths[3]),
                    fit(text(item, "size"), widths[4]),
                    fit(&age(item), widths[5]),
                    paint(title, &fit(text(item, "title"), widths[6])),
                    fit(if states.is_empty() { "-".into() } else { states.join("; ") }.as_str(), widths[7]),
                    linked_cell(&pr_links, widths[8]),
                ],
                &if picked { paint("1;35", "▶") } else { bar.clone() },
            ));
            if view.height.is_none() {
                let mut cells = widths.map(|w| " ".repeat(w));
                cells[6] = paint("0;90", &fit(&format!("↳ {}", detail(ctx, item, run, live, cache)), widths[6]));
                body.push(line(&cells, &bar));
            }
        }
        body.push(rule("╰", "┴", "╯"));
    }
    let Some(height) = view.height else {
        head.append(&mut body);
        screen.text = head.join("\n");
        return screen;
    };

    let mut foot = vec![paint("0;90", &"─".repeat(width - 1))];
    let pick = rows.iter().enumerate().find(|(_, r)| Some(r.id()) == view.selected);
    if let Some((_, row)) = pick {
        let wide = |code: &str, body: String| paint(code, &fit(&body, width - 1));
        let (priority, title) = (text(&row.item, "priority"), text(&row.item, "title"));
        foot.push(wide("1", format!("{}  {priority}  {}  {title}", row.id(), row.status.name())));
        foot.push(wide("0;37", format!("↳ {}", detail(ctx, &row.item, row.run.as_ref(), live, cache))));
        foot.push(match (view.ask, row.window()) {
            (Some((id, status)), window) => {
                let verb = if status == "done" { "Mark" } else { "Close" };
                let kept = window.map(|w| format!("; its worker window {w} stays open")).unwrap_or_default();
                wide("1;97;41", format!("{verb} {id} as {status}? y = yes, any other key = no{kept}"))
            }
            (None, Some(w)) => wide("0;36", format!("enter: tmux switch-client -t '{w}'")),
            (None, None) => wide("0;90", format!("no worker; from the briefing session: start {}", row.id())),
        });
    }
    let mut room = height.saturating_sub(head.len() + foot.len()).max(3);
    let (mut top, mut offset) = (head.len(), 0);
    if body.len() > room {
        room = (room - 2).max(1);
        let target = pick.and_then(|(n, _)| row_line.get(&n).copied()).unwrap_or(0);
        offset = target.saturating_sub(room / 2).min(body.len() - room);
        let below = body.len() - offset - room;
        let more =
            |mark: &str, n: usize| paint("0;90", &if n > 0 { format!("  {mark} {n} more lines") } else { "".into() });
        head.push(more("▲", offset));
        head.extend_from_slice(&body[offset..offset + room]);
        head.push(more("▼", below));
        top += 1;
    } else {
        body.resize(room, String::new());
        head.append(&mut body);
    }
    for (n, at) in row_line {
        if (offset..offset + room).contains(&at) {
            screen.clicks.insert(top + at - offset + 1, n);
        }
    }
    head.append(&mut foot);
    screen.text = head.join("\n");
    screen
}

fn fit_label(key: char, name: &str, width: usize) -> String {
    pad(&cut(&format!("{key} {name}"), width), width)
}

const HELP: [(&str, &[(&str, &str)]); 4] = [
    (
        "Move",
        &[
            ("↑ ↓  k j  wheel", "select an item"),
            ("PgUp PgDn", "half a screen up or down"),
            ("g G  Home End", "first or last item"),
            ("click", "select that item"),
        ],
    ),
    (
        "Workers",
        &[
            ("enter  space", "jump to the selected item's worker window"),
            ("1-9", "jump to the worker with that number"),
            ("prefix+0", "come back to this board"),
        ],
    ),
    (
        "Items",
        &[
            ("d", "mark the selected item done, y confirms"),
            ("x", "drop the selected item, y confirms"),
            ("", "a worker window always stays open"),
        ],
    ),
    ("Board", &[("r", "refresh now (it refreshes itself every 30 s)"), ("? h", "this help")]),
];

pub fn render_help() -> String {
    let mut out = vec![paint("1;97;100", " TASKS ") + "  help", String::new()];
    for (title, keys) in HELP {
        out.push(paint("1", &format!(" {title}")));
        out.extend(keys.iter().map(|(key, what)| format!("   {}{what}", paint("1;36", &pad(key, 18)))));
        out.push(String::new());
    }
    out.push(paint("1", " Status"));
    for (status, what) in [
        (Status::NeedsYou, "the worker stopped at a question or an approval"),
        (Status::ToDo, "nobody works on it"),
        (Status::InReview, "waits for a PR reviewer"),
        (Status::Working, "a session works on it"),
        (Status::Waiting, "blocked on a person or a date"),
    ] {
        out.push(format!("   {}{what}", paint(status.look().2, &pad(&format!("● {}", status.name()), 18))));
    }
    out.push(String::new());
    out.push(paint("0;90", " any key or click closes this help"));
    out.join("\n")
}

fn md_link(url: &str) -> String {
    let issue = Regex::new(r"github\.com/[^/]+/[^/]+/(?:pull|issues)/(\d+)").unwrap();
    match issue.captures(url) {
        Some(c) => format!("[#{}]({url})", &c[1]),
        None => format!("[link]({url})"),
    }
}

fn or_dash(parts: Vec<String>, sep: &str) -> String {
    if parts.is_empty() { "-".into() } else { parts.join(sep) }
}

pub fn render_md(ctx: &Ctx, live: &Obj, cache: &Cache, rows: &[Row]) -> String {
    let mut out: Vec<String> = Vec::new();
    for (priority, word, mark, _) in URGENCY {
        let group: Vec<&Row> = rows.iter().filter(|r| text(&r.item, "priority") == priority).collect();
        if group.is_empty() {
            continue;
        }
        out.push(format!("### {mark} {priority} {} ({})\n", word.to_lowercase(), group.len()));
        out.push("| Status | ID | Ticket | Item | Size | Age | Evidence | Ticket status | PRs | Links |".into());
        out.push("|---|---|---|---|---|---|---|---|---|---|".into());
        for row in group {
            let (item, run) = (&row.item, row.run.as_ref());
            let tickets = ctx.item_tickets(item, run);
            let named = |t: &String| ctx.ticket_url(t).map_or(t.clone(), |u| format!("[{t}]({u})"));
            let state = |t: &String| cache.ticket_status(t).unwrap_or("not checked").to_string();
            let urls = item_prs(ctx, item, run, cache);
            let mut shown = shown_prs(&urls, cache);
            if !shown.iter().any(|u| cache.pr_open(u)) {
                shown = shown.split_off(shown.len().saturating_sub(2));
            }
            let prs = shown.iter().map(|u| format!("[#{}]({u}) {}", pr_number(u), pr_label(cache.pr(u))));
            let own = |l: &String| tickets.iter().any(|t| l.ends_with(&format!("/{t}")));
            let links = strings(item, "links").into_iter().filter(|l| !is_pr(l) && !own(l)).take(4);
            out.push(format!(
                "| {} {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                row.status.look().1,
                row.status.name(),
                row.id(),
                or_dash(tickets.iter().map(named).collect(), " "),
                text(item, "title"),
                text(item, "size"),
                age(item),
                detail(ctx, item, run, live, cache).replace('|', "/"),
                or_dash(tickets.iter().map(state).collect(), "; "),
                or_dash(prs.collect(), "; "),
                or_dash(links.map(|l| md_link(&l)).collect(), " "),
            ));
        }
        out.push(String::new());
    }
    out.push(format!("Checked: PRs {}, tickets {}.\n", clock(cache.prs_at), clock(cache.tickets_at)));
    let legend: Vec<String> = Status::ALL.iter().map(|s| format!("{} {}", s.look().1, s.name())).collect();
    out.push(format!("Status: {}", legend.join("  ")));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_ctx;
    use serde_json::json;

    fn row(n: usize) -> Row {
        let item = json!({"id": format!("T{n}"), "priority": "P1", "status": "open", "title": "Ship ✓ it", "size": "S",
                          "why": "because", "opened_utc": "2026-01-01T00:00:00Z"});
        Row { item, run: None, status: Status::ToDo }
    }

    fn plain(s: &str) -> String {
        Regex::new(r"\x1b\[[0-9;]*m|\x1b\]8;;[^\x1b]*\x1b\\").unwrap().replace_all(s, "").into_owned()
    }

    #[test]
    fn fills_the_screen_and_keeps_the_selected_row_in_view() {
        let ctx = test_ctx(&[], &Obj::new());
        let rows: Vec<Row> = (1..=60).map(row).collect();
        for (height, selected) in [(24, "T1"), (24, "T30"), (24, "T60"), (90, "T60")] {
            let view =
                View { width: 140, height: Some(height), selected: Some(selected), ask: Some((selected, "done")) };
            let screen = render(&ctx, &Obj::new(), &Cache::default(), &rows, &view);
            let text = plain(&screen.text);
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), height);
            assert!(lines.iter().all(|l| l.chars().count() <= 140));
            assert!(lines[HELP_LINE - 1].contains("? help"));
            assert!(lines[height - 1].contains(&format!("Mark {selected} as done?")));
            let (at, n) = screen.clicks.iter().find(|(_, n)| rows[**n].id() == selected).unwrap();
            assert!(lines[at - 1].contains(&format!(" {} ", rows[*n].id())));
        }
    }

    #[test]
    fn cells_keep_their_width() {
        assert_eq!(fit(" a  b ", 5), "a b  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        let cell = linked_cell(&[(Some("https://x.example".into()), "abc".into()), (None, "defgh".into())], 8);
        assert_eq!(plain(&cell), "abc; de…");
    }
}
