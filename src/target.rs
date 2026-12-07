//! What follows a dictation in the focused window, and tmux navigation.
//!
//! The ending goes after the text, so the input visibly waits for the next
//! dictation instead of the next one having to guess:
//! - In a paragraph app (`DICTATE_PARAGRAPH_APPS`, default `claude|codex|agy`),
//!   Ctrl+J twice: a new paragraph. Only these apps get it: in a shell
//!   Ctrl+J is Enter. Elsewhere a space.
//! - `stop --sentence`: the sentence ends, `". "` (just `" "` when the text
//!   already ends in `.`, `?` or `!`), so the next dictation starts a new one.
//!
//! The app is the command in the focused tmux pane: the focused X window's
//! pid leads (through `/proc`) to its `tmux: client`, and `tmux list-clients`
//! to that client's active pane. `DICTATE_JOIN=off` pastes the text alone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const REPO_TERMS_FILE: &str = ".dictate-terms";
const REPO_TERMS_MAX_DEPTH: usize = 8;
const REPO_TERMS_MAX_BYTES: usize = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Paragraph,
    Sentence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    None,
    /// `" "` after the text.
    Space,
    /// `". "` after the text, or `" "` after its own final punctuation.
    Sentence,
    /// Ctrl+J Ctrl+J after the text, as keys: Claude Code folds a pasted
    /// multi-line text into a `[Pasted text]` placeholder.
    Paragraph,
}

impl Ending {
    pub fn apply(self, text: &str) -> String {
        match self {
            Ending::Space => format!("{text} "),
            Ending::Sentence if text.ends_with(['.', '?', '!', '…']) => format!("{text} "),
            Ending::Sentence => format!("{text}. "),
            Ending::None | Ending::Paragraph => text.to_string(),
        }
    }
}

/// Decides the ending. `command` is the focused tmux pane's, if any.
pub fn plan(command: Option<&str>, join: Join, paragraph_apps: &str) -> Ending {
    match join {
        Join::Sentence => Ending::Sentence,
        Join::Paragraph if command.is_some_and(|c| paragraph_apps.split('|').any(|a| a == c)) => Ending::Paragraph,
        Join::Paragraph => Ending::Space,
    }
}

/// `fields` (tab-separated tmux formats) of the tmux client running under
/// `window_pid`.
fn client_fields(window_pid: u32, fields: &str) -> Option<Vec<String>> {
    let clients = descendants(window_pid)
        .into_iter()
        .filter(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "tmux: client"))
        .collect::<Vec<_>>();
    if clients.is_empty() {
        return None;
    }
    let out = Command::new("tmux")
        .args(["list-clients", "-F", &format!("#{{client_pid}}\t{fields}")])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.split('\t').map(str::to_string).collect::<Vec<_>>())
        .find(|f| clients.iter().any(|c| c.to_string() == f[0]))
        .map(|f| f[1..].to_vec())
}

/// The command in the active pane of the tmux client under `window_pid`.
pub fn tmux_command(window_pid: u32) -> Option<String> {
    client_fields(window_pid, "#{pane_current_command}")?.into_iter().next()
}

/// The working directory of the active pane of the tmux client under `window_pid`.
pub fn tmux_pane_path(window_pid: u32) -> Option<PathBuf> {
    client_fields(window_pid, "#{pane_current_path}")?
        .into_iter()
        .next()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Walk upward from `start` (up to 8 levels, stopping after checking the
/// directory containing `.git`) looking for `.dictate-terms`.
pub fn find_repo_terms_file(start: &Path) -> Option<PathBuf> {
    let mut dir = start;
    for _ in 0..REPO_TERMS_MAX_DEPTH {
        let candidate = dir.join(REPO_TERMS_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            break;
        }
        dir = dir.parent()?;
    }
    None
}

/// Parse comma- or newline-separated glossary terms, skipping blank lines and
/// `#` comments, trimming whitespace, deduplicating case-insensitively, and
/// capping the joined output length at `max_bytes`.
pub fn parse_repo_terms(text: &str, max_bytes: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut used = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        for raw in line.split(',') {
            let term = raw.trim();
            if term.is_empty() {
                continue;
            }
            if !seen.insert(term.to_lowercase()) {
                continue;
            }
            let sep = if out.is_empty() { 0 } else { 2 };
            let next = used.saturating_add(sep).saturating_add(term.len());
            if next > max_bytes {
                return out;
            }
            used = next;
            out.push(term.to_string());
        }
    }
    out
}

/// Load per-repo glossary terms from the nearest `.dictate-terms` above `dir`.
pub fn load_repo_terms(dir: &Path) -> Vec<String> {
    let Some(path) = find_repo_terms_file(dir) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_repo_terms(&text, REPO_TERMS_MAX_BYTES)
}

/// Append `extra` terms not already present case-insensitively in `base`,
/// comma-separated.
pub fn merge_terms(base: &str, extra: &[String]) -> String {
    let mut seen: HashSet<String> = base
        .split([',', '\n'])
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut added = Vec::new();
    for term in extra {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            added.push(trimmed);
        }
    }
    if added.is_empty() {
        return base.to_string();
    }
    let base_trimmed = base.trim_end().trim_end_matches(',').trim_end();
    if base_trimmed.is_empty() {
        added.join(", ")
    } else {
        format!("{base_trimmed}, {}", added.join(", "))
    }
}

/// A concrete CLI instance, not just a reused pane name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftTarget {
    pub window_pid: u32,
    pub pane: String,
    pub pane_pid: u32,
    pub app: String,
    pub app_pid: u32,
    pub app_started: String,
    #[serde(default)]
    pub tty: String,
}

pub fn process_started(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(19)?
            .to_string(),
    )
}

/// Resolve the Codex/Claude/agy composer under one focused terminal window.
pub fn draft_target(window_pid: u32) -> Option<DraftTarget> {
    let fields = client_fields(
        window_pid,
        "#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_tty}",
    )?;
    let [pane, pane_pid, app, tty] = fields.as_slice() else {
        return None;
    };
    if !matches!(app.as_str(), "codex" | "claude" | "agy") {
        return None;
    }
    let pane_pid = pane_pid.parse().ok()?;
    let app_pid = std::iter::once(pane_pid)
        .chain(descendants(pane_pid))
        .find(|p| {
            std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|name| name.trim() == app)
        })?;
    Some(DraftTarget {
        window_pid,
        pane: pane.clone(),
        pane_pid,
        app: app.clone(),
        app_pid,
        app_started: process_started(app_pid)?,
        tty: tty.clone(),
    })
}

/// Editor handoffs may pass through a shell, but not an agent's tool subprocess.
pub fn editor_from_target(target: &DraftTarget) -> bool {
    if process_started(target.app_pid).as_deref() != Some(&target.app_started) {
        return false;
    }
    // Shell tools use pipes or their own PTY, not the CLI composer's TTY.
    if target.tty.is_empty()
        || std::fs::read_link("/proc/self/fd/0").ok().as_deref()
            != Some(std::path::Path::new(&target.tty))
        || std::fs::read_link(format!("/proc/{}/fd/0", target.app_pid))
            .ok()
            .as_deref()
            != Some(std::path::Path::new(&target.tty))
    {
        return false;
    }
    let mut pid = std::process::id();
    for _ in 0..8 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        let Some(parent) = rest
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return false;
        };
        if parent == target.app_pid {
            return true;
        }
        let name = std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap_or_default();
        if !matches!(name.trim(), "bash" | "sh" | "zsh" | "v" | "env") {
            return false;
        }
        pid = parent;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    /// Next (+1) or previous (-1) window of the session, wrapping.
    Window(i32),
    /// Next or previous pane of the current window, wrapping.
    Pane(i32),
}

/// Moves the tmux client under `window_pid` (the macro pad's knob).
pub fn navigate(window_pid: u32, nav: Nav) -> Option<()> {
    let session = client_fields(window_pid, "#{session_id}")?.into_iter().next()?;
    let (cmd, target) = match nav {
        Nav::Window(step) => ("select-window", format!("{session}:{}", if step > 0 { "+" } else { "-" })),
        Nav::Pane(step) => ("select-pane", format!("{session}:.{}", if step > 0 { "+" } else { "-" })),
    };
    Command::new("tmux").args([cmd, "-t", &target]).status().ok()?;
    Some(())
}

/// All processes below `root`, from `/proc/*/stat`.
fn descendants(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        // `pid (comm) state ppid ...`; comm may hold spaces and parens.
        let ppid = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse().ok());
        if let Some(ppid) = ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut out = Vec::new();
    let mut todo = vec![root];
    while let Some(p) = todo.pop() {
        for &c in children.get(&p).into_iter().flatten() {
            out.push(c);
            todo.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPS: &str = "claude|codex|agy";

    #[test]
    fn paragraph_only_in_paragraph_apps() {
        assert_eq!(plan(Some("claude"), Join::Paragraph, APPS), Ending::Paragraph);
        assert_eq!(plan(Some("codex"), Join::Paragraph, APPS), Ending::Paragraph);
        assert_eq!(plan(Some("agy"), Join::Paragraph, APPS), Ending::Paragraph);
        assert_eq!(plan(Some("zsh"), Join::Paragraph, APPS), Ending::Space);
        assert_eq!(plan(None, Join::Paragraph, APPS), Ending::Space);
    }

    #[test]
    fn sentence_ends_the_sentence() {
        assert_eq!(plan(Some("claude"), Join::Sentence, APPS), Ending::Sentence);
        assert_eq!(Ending::Sentence.apply("it works"), "it works. ");
        assert_eq!(Ending::Sentence.apply("does it work?"), "does it work? ");
        assert_eq!(Ending::Space.apply("hi"), "hi ");
        assert_eq!(Ending::Paragraph.apply("hi"), "hi");
    }

    #[test]
    fn find_repo_terms_walks_up_from_nested_subdir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let nested = repo.join("src/a/b/c");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let terms_file = repo.join(".dictate-terms");
        std::fs::write(&terms_file, "Zephyr, WGPU\n").unwrap();

        assert_eq!(find_repo_terms_file(&repo), Some(terms_file.clone()));
        assert_eq!(find_repo_terms_file(&nested), Some(terms_file));
        assert_eq!(load_repo_terms(&nested), vec!["Zephyr", "WGPU"]);
    }

    #[test]
    fn find_repo_terms_stops_at_git_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let outer_terms = tmp.path().join(".dictate-terms");
        std::fs::write(&outer_terms, "OuterTerm\n").unwrap();

        let repo = tmp.path().join("repo");
        let nested = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(find_repo_terms_file(&nested), None);
        assert_eq!(find_repo_terms_file(&repo), None);
        assert!(load_repo_terms(&nested).is_empty());
    }

    #[test]
    fn find_repo_terms_respects_max_depth() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".dictate-terms"), "RootTerm\n").unwrap();
        let mut deep = tmp.path().to_path_buf();
        for i in 0..8 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        // 8 levels below tmp => tmp is the 9th directory checked, beyond the 8-level cap.
        assert_eq!(find_repo_terms_file(&deep), None);
        assert_eq!(
            find_repo_terms_file(deep.parent().unwrap()),
            Some(tmp.path().join(".dictate-terms"))
        );
    }

    #[test]
    fn parse_repo_terms_handles_comments_dedup_and_byte_cap() {
        let input = "\
# repo glossary
  Zephyr ,  whisper.cpp, zephyr

# another comment
  Nemotron
  nemotron,   x11rb ,
  Parakeet
";
        assert_eq!(
            parse_repo_terms(input, 600),
            vec!["Zephyr", "whisper.cpp", "Nemotron", "x11rb", "Parakeet"]
        );

        // "Zephyr, whisper.cpp" is 19 bytes; adding ", Nemotron" would be 29 bytes.
        let capped = parse_repo_terms(input, 20);
        assert_eq!(capped, vec!["Zephyr", "whisper.cpp"]);
        assert!(capped.join(", ").len() <= 20);
        assert!(parse_repo_terms(input, 0).is_empty());
    }

    #[test]
    fn merge_terms_deduplicates_case_insensitively() {
        let extra = vec![
            "whisper".into(),
            "Zephyr".into(),
            "zephyr".into(),
            "  WGPU  ".into(),
            "".into(),
        ];
        assert_eq!(
            merge_terms("Rust, Whisper, NixOS", &extra),
            "Rust, Whisper, NixOS, Zephyr, WGPU"
        );
        assert_eq!(
            merge_terms("Rust, Whisper", &["RUST".into(), "whisper".into()]),
            "Rust, Whisper"
        );
        assert_eq!(merge_terms("", &extra), "whisper, Zephyr, WGPU");
        assert_eq!(merge_terms("Rust, ", &["Cargo".into()]), "Rust, Cargo");
    }
}
