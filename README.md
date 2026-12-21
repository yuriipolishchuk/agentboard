# agentboard

Runs Claude Code workers in tmux windows and shows a todo list as a live board. One item, one ticket, one worker.

![The board with sample data](docs/board.png)

> [!WARNING]
> This tool acts on your Claude Code sessions without asking, and there is no switch to turn that off.
>
> - `start` tells the worker it may push its branch and open the PR.
> - `status` types approvals into idle workers (see [Commands](#commands)), moves matching sessions into the workers'
>   tmux session, and closes the windows of finished workers.
>
> `watch` and `board` never type into a session. Read `src/worker.rs` before you run `status`.

```
cargo install --path .
agentboard watch
```

Needs `tmux`, `claude` and a logged-in `gh`. `direnv` is used when it is installed.

## Commands

| Command | What it does |
|---|---|
| `watch [seconds]` | live board, press `?` for the keys; best in window 0 |
| `board [--md]` | print the board once, `--md` as Markdown tables |
| `start T1 ABC-12 --label "short name"` | open a worker window that runs `/abc-task ABC-12` |
| `tickets` | the tickets of the open items |
| `status ABC-12="in review" ...` | check PRs and workers, and print what changed |
| `scan`, `adopt T1 ABC-12 PANE` | find Claude sessions in other panes and take one over |
| `label`, `park`, `close` | rename a worker's tab, mark it as waiting for a review, close it |

`status` types into a worker only when it is idle, its input box is empty, and it stopped at one of these:

- a go-ahead to push or open a PR
- a findings table without a P1 row
- one harmless yes/no question
- a PR that was just approved

Everything that merges, applies, deletes or deploys waits for you. The rules are in `src/worker.rs`.

## No configuration

Settings come from the todo list and git:

| Setting | Taken from |
|---|---|
| ticket prefix and links | ticket links such as `https://tracker.example/ABC-12` |
| worker command | the ticket prefix: `/abc-task` for `ABC-12` |
| tmux session | the one the workers already run in, else the current one |
| GitHub owner | the PR links |
| your name in messages to workers | `git config user.name` |
| worker directory | `--repo`, else the current git repo |

Optional overrides: `AGENTBOARD_STATE`, `AGENTBOARD_RECAPS`, `AGENTBOARD_TMUX`, `AGENTBOARD_COMMAND`, `AGENTBOARD_MAX_WORKERS`.

## State

`~/.local/state/briefing/` holds `todo.json`, which you or an agent write, and `runs.json` and `prs.json`, which this
tool owns.

```json
{"next_id": 2, "items": [{
  "id": "T1", "key": "pr:web#3", "title": "Review the login change", "why": "Dana waits for it",
  "links": ["https://tracker.example/ABC-12", "https://github.com/acme/web/pull/3"],
  "priority": "P1", "size": "S", "status": "open", "opened_utc": "2026-01-05T09:00:00Z", "close_when": "my-review"
}]}
```

- `priority`: `P0`, `P1` or `P2`
- `status`: `open`, `done` or `dropped`
- `close_when`: `my-review`, `pr-merged`, `ticket-done`, or any other word for a rule you check yourself
- `blocked_on`, `blocked_until` (optional): who or which date the item waits for

## License

[MIT](LICENSE)
