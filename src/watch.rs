use std::io::{IsTerminal, Write};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::board::{HELP_LINE, Row, Screen, View, render, render_help, rows};
use crate::ctx::Ctx;
use crate::github::refresh;
use crate::state::{Cache, Obj, Res, close_item, load_items, load_runs, text};
use crate::tmux::{sessions, switch_to};
use crate::worker::{paint, status_of};

static RESIZED: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(signal: libc::c_int) {
    let flag = if signal == libc::SIGWINCH { &RESIZED } else { &STOP };
    flag.store(true, Ordering::Relaxed);
}

/// (columns, lines) of the terminal on stdout.
pub fn terminal_size() -> Option<(usize, usize)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col > 0).then_some((size.ws_col.into(), size.ws_row.into()))
}

/// Raw keys on the alternate screen, which has no scrollback. Mouse reporting sends the wheel here instead of
/// into tmux copy mode, where keys stop reaching the board. Restores the terminal when dropped.
struct Terminal(libc::termios);

impl Terminal {
    fn open() -> Terminal {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            libc::tcgetattr(libc::STDIN_FILENO, &mut saved);
            let mut raw = saved;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw);
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            for signal in [libc::SIGWINCH, libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(signal, handler);
            }
            put("\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h");
            Terminal(saved)
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        put("\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l");
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &self.0) };
    }
}

fn put(s: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(s.as_bytes()).and_then(|()| out.flush());
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Event {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Refresh,
    Close(&'static str),
    Yes,
    Help,
    Digit(char),
    Click(usize),
    Other,
}

static MOUSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\x1b\[<(\d+);\d+;(\d+)([Mm])").unwrap());
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\x1b(?:\[[0-9;?]*[ -/]*[@-~]|O[A-Z]|\S?)").unwrap());

fn parse_keys(mut data: &str) -> Vec<Event> {
    let mut events = vec![];
    while let Some(first) = data.chars().next() {
        if let Some(c) = MOUSE.captures(data) {
            match (&c[1], &c[3]) {
                ("64", _) => events.push(Event::Up),
                ("65", _) => events.push(Event::Down),
                ("0", "M") => events.push(Event::Click(c[2].parse().unwrap_or(0))),
                _ => {}
            }
            data = &data[c[0].len()..];
            continue;
        }
        if let Some(m) = ESCAPE.find(data) {
            events.push(match m.as_str().trim_start_matches(['\x1b', '[', 'O']) {
                "A" => Event::Up,
                "B" => Event::Down,
                "5~" => Event::PageUp,
                "6~" => Event::PageDown,
                "H" | "1~" => Event::Home,
                "F" | "4~" => Event::End,
                _ => Event::Other,
            });
            data = &data[m.end()..];
            continue;
        }
        events.push(match first {
            'k' => Event::Up,
            'j' => Event::Down,
            'g' => Event::Home,
            'G' => Event::End,
            '\r' | '\n' | ' ' => Event::Enter,
            'r' => Event::Refresh,
            'd' => Event::Close("done"),
            'x' => Event::Close("dropped"),
            'y' => Event::Yes,
            '?' | 'h' => Event::Help,
            '1'..='9' => Event::Digit(first),
            _ => Event::Other,
        });
        data = &data[first.len_utf8()..];
    }
    events
}

/// Events until the deadline: None on a timeout, empty on a resize.
fn read_keys(deadline: Instant) -> Option<Vec<Event>> {
    while Instant::now() < deadline && !STOP.load(Ordering::Relaxed) {
        let mut poll = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(500));
        let ready = unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int) };
        if RESIZED.swap(false, Ordering::Relaxed) {
            return Some(vec![]);
        }
        if ready <= 0 {
            continue;
        }
        let mut buffer = [0u8; 256];
        let n = unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n == 0 {
            STOP.store(true, Ordering::Relaxed);
            return None;
        }
        let events = parse_keys(&String::from_utf8_lossy(&buffer[..n.max(0) as usize]));
        if !events.is_empty() {
            return Some(events);
        }
    }
    None
}

struct Data {
    ctx: Ctx,
    live: Obj,
    rows: Vec<Row>,
}

fn collect(cache: &mut Cache, checked: &mut Option<Instant>) -> Res<Data> {
    let ctx = Ctx::load()?;
    let live = sessions()?;
    let (items, runs) = (load_items(&ctx.todo)?, load_runs(&ctx.runs)?);
    for item in &items {
        if let Some(run) = runs.get(text(item, "id")) {
            paint(run, status_of(&ctx, item, Some(run), &live, cache));
        }
    }
    // In memory only: writing prs.json here would hide the change from the next status run.
    if checked.is_none_or(|t| t.elapsed() > Duration::from_secs(300)) {
        *cache = refresh(&ctx, &items, &runs, cache).0;
        *checked = Some(Instant::now());
    }
    // Ticket statuses come only from status runs, so take the latest saved ones.
    let saved = Cache::load(&ctx.prs)?;
    (cache.ticket_status, cache.tickets_at) = (saved.ticket_status, saved.tickets_at);
    let rows = rows(&ctx, &live, cache)?;
    Ok(Data { ctx, live, rows })
}

/// Live board: data refreshes every interval, keys redraw at once.
pub fn watch(interval: Duration) -> Res<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut cache = Cache::load(&Ctx::load()?.prs)?;
    let (mut checked, mut selected, mut helping) = (None, None::<String>, false);
    let mut ask: Option<(String, &'static str)> = None;
    let _terminal = interactive.then(Terminal::open);
    while !STOP.load(Ordering::Relaxed) {
        let data = collect(&mut cache, &mut checked);
        let deadline = Instant::now() + interval;
        loop {
            let ids: Vec<&str> = data.as_ref().map_or(vec![], |d| d.rows.iter().map(Row::id).collect());
            if data.is_ok() && !selected.as_deref().is_some_and(|s| ids.contains(&s)) {
                selected = ids.first().map(|s| s.to_string());
            }
            if ask.as_ref().is_some_and(|a| Some(&a.0) != selected.as_ref()) {
                ask = None;
            }
            let (width, height) = terminal_size().unwrap_or((160, 50));
            let screen = match &data {
                _ if helping => Screen { text: render_help(), ..Default::default() },
                Err(e) => Screen { text: format!("board error, retrying: {e}"), ..Default::default() },
                Ok(d) => {
                    let view = View {
                        width,
                        height: interactive.then_some(height),
                        selected: selected.as_deref(),
                        ask: ask.as_ref().map(|a| (a.0.as_str(), a.1)),
                    };
                    render(&d.ctx, &d.live, &cache, &d.rows, &view)
                }
            };
            let lines: Vec<String> = screen.text.lines().map(|l| format!("{l}\x1b[K")).collect();
            put(&format!("\x1b[H{}\x1b[J", lines.join("\n")));
            if !interactive {
                std::thread::sleep(interval);
                break;
            }
            let Some(events) = read_keys(deadline) else { break };
            if events.is_empty() {
                continue;
            }
            if helping {
                helping = false;
                continue;
            }
            if let Some((id, status)) = ask.take() {
                let Ok(d) = &data else { continue };
                if events[0] != Event::Yes {
                    continue;
                }
                if close_item(&d.ctx.todo, &id, status).is_err() {
                    ask = Some((id, status));
                    continue;
                }
                if let Some(at) = ids.iter().position(|i| *i == id) {
                    selected = ids.get(at + 1).or(ids[..at].last()).map(|s| s.to_string());
                }
                break;
            }
            if events.iter().any(|e| matches!(e, Event::Help | Event::Click(HELP_LINE))) {
                helping = true;
                continue;
            }
            if events.contains(&Event::Refresh) {
                break;
            }
            let Ok(d) = &data else { continue };
            if ids.is_empty() {
                continue;
            }
            let last = ids.len() - 1;
            let page = (height / 2).max(1);
            let mut at = ids.iter().position(|i| Some(*i) == selected.as_deref()).unwrap_or(0);
            for event in events {
                match event {
                    Event::Up => at = at.saturating_sub(1),
                    Event::Down => at += 1,
                    Event::PageUp => at = at.saturating_sub(page),
                    Event::PageDown => at += page,
                    Event::Home => at = 0,
                    Event::End => at = last,
                    Event::Click(line) => at = screen.clicks.get(&line).copied().unwrap_or(at),
                    Event::Digit(key) => {
                        if let Some(window) = screen.jumps.get(&key) {
                            switch_to(window);
                        }
                    }
                    Event::Enter => {
                        if let Some(window) = d.rows[at].window() {
                            switch_to(window);
                        }
                    }
                    Event::Close(status) => {
                        ask = Some((ids[at].to_string(), status));
                        break;
                    }
                    _ => {}
                }
                at = at.min(last);
            }
            selected = Some(ids[at].to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_mouse() {
        assert_eq!(parse_keys("\x1b[Aj\x1b[6~G"), [Event::Up, Event::Down, Event::PageDown, Event::End]);
        assert_eq!(parse_keys("\x1b[<0;50;7M\x1b[<0;50;7m\x1b[<65;1;1M"), [Event::Click(7), Event::Down]);
        assert_eq!(parse_keys("dy"), [Event::Close("done"), Event::Yes]);
        assert_eq!(parse_keys("?q\x1b"), [Event::Help, Event::Other, Event::Other]);
    }

    #[test]
    fn a_modified_arrow_is_not_a_number_key() {
        assert_eq!(parse_keys("\x1b[1;5D"), [Event::Other]);
    }
}
