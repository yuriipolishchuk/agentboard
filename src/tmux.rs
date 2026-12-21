use std::process::Command;

use serde_json::Value;

use crate::state::{Obj, Res, text};

pub struct Out {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn sh(program: &str, args: &[&str]) -> Out {
    match Command::new(program).args(args).output() {
        Ok(o) => Out {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).trim().into(),
        },
        Err(e) => Out { ok: false, stdout: String::new(), stderr: format!("{program}: {e}") },
    }
}

pub fn tmux(args: &[&str]) -> Out {
    sh("tmux", args)
}

pub fn capture(pane: &str, lines: u32) -> String {
    tmux(&["capture-pane", "-p", "-J", "-S", &format!("-{lines}"), "-t", pane]).stdout
}

pub fn send(pane: &str, message: &str) {
    tmux(&["send-keys", "-t", pane, "-l", message]);
    tmux(&["send-keys", "-t", pane, "Enter"]);
}

pub fn switch_to(window: &str) {
    tmux(&["switch-client", "-t", window]);
}

pub fn keep_name(window: &str) {
    tmux(&["set-option", "-w", "-t", window, "automatic-rename", "off"]);
}

/// Open Claude sessions by session id.
pub fn sessions() -> Res<Obj> {
    let out = sh("claude", &["agents", "--json"]);
    if !out.ok {
        return Err(format!("claude agents --json failed: {}", out.stderr));
    }
    let list: Vec<Value> = serde_json::from_str(&out.stdout).map_err(|e| format!("claude agents --json: {e}"))?;
    Ok(list.into_iter().map(|s| (text(&s, "sessionId").to_string(), s)).collect())
}

/// Quote words for a POSIX shell command line.
pub fn shell_join(words: &[&str]) -> String {
    let plain = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    let quoted: Vec<String> = words
        .iter()
        .map(|w| if plain(w) { w.to_string() } else { format!("'{}'", w.replace('\'', r#"'"'"'"#)) })
        .collect();
    quoted.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_what_a_shell_would_split() {
        assert_eq!(shell_join(&["a-b", "it's $x", ""]), r#"a-b 'it'"'"'s $x' ''"#);
    }
}
