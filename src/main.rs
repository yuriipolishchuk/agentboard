mod board;
mod commands;
mod ctx;
mod github;
mod state;
mod tmux;
mod watch;
mod worker;

use std::time::Duration;

use state::Res;

const USAGE: &str = "\
Run Claude Code workers in tmux and show the briefing todo list as a board.

  briefing-tasks watch [seconds]          live board; press ? for the keys
  briefing-tasks board [--md]             print the board; --md refuses data older than 5 minutes
  briefing-tasks tickets                  the tickets whose status `status` needs
  briefing-tasks status [ABC-1=<ticket status> ...]
  briefing-tasks start T<n> ABC-<n> --label \"1-3 words\" [--note TEXT] [--repo DIR] [--dry-run]
  briefing-tasks label T<n> \"1-3 words\"   rename the worker's tab
  briefing-tasks park T<n> WHO            the worker only waits for WHO's review
  briefing-tasks scan                     Claude panes elsewhere that work on an open item's ticket
  briefing-tasks adopt T<n> ABC-<n> PANE  move that pane (name:15.0 or %12) in as the item's worker
  briefing-tasks close T<n>               close a worker whose ticket is done";

fn run(args: &[String]) -> Res<()> {
    let Some((command, rest)) = args.split_first() else { return Err(USAGE.into()) };
    match command.as_str() {
        "watch" => {
            let seconds = rest.first().map_or(Ok(30), |s| s.parse()).map_err(|_| USAGE)?;
            watch::watch(Duration::from_secs(seconds))
        }
        "board" => commands::board(rest),
        "tickets" => commands::tickets(),
        "status" => commands::status(rest),
        "start" => commands::start(rest),
        "label" => commands::label(rest),
        "park" => commands::park(rest),
        "scan" => commands::scan(false, false),
        "adopt" => commands::adopt(rest),
        "close" => commands::close(rest),
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() {
    // Rust ignores SIGPIPE, which turns `board | head` into a panic.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
