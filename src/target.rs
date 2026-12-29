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

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
    let out = run_stdout_timeout(
        Command::new("tmux").args(["list-clients", "-F", &format!("#{{client_pid}}\t{fields}")]),
        Duration::from_millis(500),
    )?;
    out.lines()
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

/// The active pane ID (`%42`) of the tmux client under `window_pid`.
pub fn active_tmux_pane(window_pid: u32) -> Option<String> {
    active_tmux_pane_and_command(window_pid).map(|(pane, _)| pane)
}

/// Active pane ID and current command of the tmux client under `window_pid`
/// in a single `tmux list-clients` call.
pub fn active_tmux_pane_and_command(window_pid: u32) -> Option<(String, String)> {
    let fields = client_fields(window_pid, "#{pane_id}\t#{pane_current_command}")?;
    let [pane, cmd] = fields.as_slice() else {
        return None;
    };
    if pane.is_empty() {
        return None;
    }
    Some((pane.clone(), cmd.clone()))
}

/// Snapshot of the focused window (and active tmux pane, if any) captured on
/// recording press, so delivery returns to the original target even if focus
/// moves during dictation or transcription.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LockedTarget {
    pub window_id: u32,
    pub window_class: String,
    pub window_pid: Option<u32>,
    pub tmux_pane: Option<String>,
    pub tmux_pane_pid: Option<u32>,
    pub tmux_app: Option<String>,
    pub tmux_app_pid: Option<u32>,
    pub tmux_app_started: Option<String>,
    pub tmux_tty: Option<String>,
    pub pane_path: Option<String>,
    pub label: String,
}

impl LockedTarget {
    /// Converts a locked tmux agent target into a `DraftTarget` so `learn`
    /// provenance works seamlessly for background tmux deliveries.
    pub fn draft_target(&self) -> Option<DraftTarget> {
        let app = self.tmux_app.as_deref()?;
        if !matches!(app, "codex" | "claude" | "agy") {
            return None;
        }
        Some(DraftTarget {
            window_pid: self.window_pid?,
            pane: self.tmux_pane.as_ref().filter(|s| !s.is_empty())?.clone(),
            pane_pid: self.tmux_pane_pid?,
            app: app.to_string(),
            app_pid: self.tmux_app_pid?,
            app_started: self
                .tmux_app_started
                .as_ref()
                .filter(|s| !s.is_empty())?
                .clone(),
            tty: self.tmux_tty.clone().unwrap_or_default(),
        })
    }

    /// Stable key identifying this delivery target (`pane:<id>` or `win:<wid>`).
    pub fn context_key(&self) -> String {
        if let Some(pane) = self.tmux_pane.as_deref().filter(|s| !s.is_empty()) {
            format!("pane:{pane}")
        } else {
            format!("win:{}", self.window_id)
        }
    }
}

/// Concise badge for the overlay, e.g. `"agy · rock"`, `"agy (%42)"`, or
/// `"Google-chrome"`.
pub fn format_target_label(
    window_class: &str,
    tmux_app: Option<&str>,
    tmux_pane: Option<&str>,
    pane_path: Option<&str>,
) -> String {
    let dir = pane_path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty());
    let app = tmux_app.map(str::trim).filter(|a| !a.is_empty());
    let pane = tmux_pane.map(str::trim).filter(|p| !p.is_empty());
    let class = window_class.trim();

    if let Some(app) = app {
        if let Some(dir) = dir {
            return format!("{app} \u{b7} {dir}");
        }
        if let Some(pane) = pane {
            return format!("{app} ({pane})");
        }
        return app.to_string();
    }
    if let Some(pane) = pane {
        if !class.is_empty() {
            return format!("{class} ({pane})");
        }
        return pane.to_string();
    }
    class.to_string()
}

/// Captures the currently focused X11 window and (when it hosts a tmux client)
/// its active pane metadata in a single `tmux list-clients` call.
pub fn capture_locked_target(x: &crate::x11::X) -> Option<LockedTarget> {
    let window_id = x.active_window_id()?;
    let (window_class, window_pid) = x.window_class_and_pid(window_id);

    let mut tmux_pane = None;
    let mut tmux_pane_pid = None;
    let mut tmux_app = None;
    let mut tmux_app_pid = None;
    let mut tmux_app_started = None;
    let mut tmux_tty = None;
    let mut pane_path = None;

    if let Some(wpid) = window_pid {
        if let Some(fields) = client_fields(
            wpid,
            "#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_tty}\t#{pane_current_path}",
        ) {
            if let [pane, pane_pid_s, cmd, tty, path] = fields.as_slice() {
                tmux_pane = (!pane.is_empty()).then(|| pane.clone());
                tmux_pane_pid = pane_pid_s.parse::<u32>().ok();
                tmux_app = (!cmd.is_empty()).then(|| cmd.clone());
                tmux_tty = (!tty.is_empty()).then(|| tty.clone());
                pane_path = (!path.is_empty()).then(|| path.clone());

                if let (Some(app_name), Some(ppid)) = (tmux_app.as_deref(), tmux_pane_pid) {
                    if matches!(app_name, "codex" | "claude" | "agy") {
                        let pid = std::iter::once(ppid).chain(descendants(ppid)).find(|p| {
                            std::fs::read_to_string(format!("/proc/{p}/comm"))
                                .is_ok_and(|name| name.trim() == app_name)
                        });
                        if let Some(pid) = pid {
                            if let Some(started) = process_started(pid) {
                                tmux_app_pid = Some(pid);
                                tmux_app_started = Some(started);
                            }
                        }
                    }
                }
            }
        }
    }

    let label = format_target_label(
        &window_class,
        tmux_app.as_deref(),
        tmux_pane.as_deref(),
        pane_path.as_deref(),
    );

    Some(LockedTarget {
        window_id,
        window_class,
        window_pid,
        tmux_pane,
        tmux_pane_pid,
        tmux_app,
        tmux_app_pid,
        tmux_app_started,
        tmux_tty,
        pane_path,
        label,
    })
}

pub fn locked_target_path(rundir: &Path) -> PathBuf {
    rundir.join("dictate-target.json")
}

static TARGET_TMP_CTR: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `target` to `locked_target_path(rundir)`.
pub fn save_locked_target(rundir: &Path, target: &LockedTarget) -> Result<()> {
    let dest = locked_target_path(rundir);
    let n = TARGET_TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let tmp = rundir.join(format!(".dictate-target.{}.{n}.tmp", std::process::id()));
    let json = serde_json::to_vec(target).context("serializing locked target")?;
    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(&json)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming {} to {}", tmp.display(), dest.display()));
    }
    Ok(())
}

/// Atomically claims and removes `locked_target_path(rundir)`, returning the
/// parsed `LockedTarget` if present.
pub fn take_locked_target(rundir: &Path) -> Option<LockedTarget> {
    let src = locked_target_path(rundir);
    let n = TARGET_TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let claimed = rundir.join(format!(".dictate-target.take.{}.{n}.tmp", std::process::id()));
    std::fs::rename(&src, &claimed).ok()?;
    let bytes = std::fs::read(&claimed).ok();
    let _ = std::fs::remove_file(&claimed);
    serde_json::from_slice(&bytes?).ok()
}

fn panes_list_matches(stdout: &str, pane: &str, pane_pid: u32) -> bool {
    stdout.lines().any(|line| {
        let Some((id, pid_s)) = line.split_once('\t') else {
            return false;
        };
        id == pane && pid_s.trim().parse::<u32>().ok() == Some(pane_pid)
    })
}

/// Verifies `pane` still exists in tmux with the same `pane_pid`, and (when
/// `app_pid`/`app_started` were recorded) that the agent process is still the
/// same instance.
pub fn tmux_pane_alive(
    pane: &str,
    pane_pid: u32,
    app_pid: Option<u32>,
    app_started: Option<&str>,
) -> bool {
    if pane.is_empty() || pane_pid == 0 {
        return false;
    }
    let Ok(out) = Command::new("tmux")
        .args(["list-panes", "-a", "-F", "#{pane_id}\t#{pane_pid}"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    if !panes_list_matches(&String::from_utf8_lossy(&out.stdout), pane, pane_pid) {
        return false;
    }
    if let (Some(pid), Some(started)) = (app_pid, app_started) {
        if process_started(pid).as_deref() != Some(started) {
            return false;
        }
    }
    true
}

/// Pastes `text` directly into `pane` via tmux bracketed paste (`-p`) using a
/// per-process temporary buffer deleted on paste (`-d`), without changing X11
/// or tmux focus. Sends `C-j C-j` afterwards when `paragraph` is true.
pub fn tmux_paste_to_pane(pane: &str, text: &str, paragraph: bool) -> Result<()> {
    if !text.is_empty() {
        let buf = format!("dictate-{}", std::process::id());
        let mut child = Command::new("tmux")
            .args(["load-buffer", "-b", &buf, "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawning tmux load-buffer")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .context("writing to tmux load-buffer")?;
        }
        let load_out = child
            .wait_with_output()
            .context("waiting for tmux load-buffer")?;
        if !load_out.status.success() {
            bail!(
                "tmux load-buffer failed: {}",
                String::from_utf8_lossy(&load_out.stderr).trim()
            );
        }

        let paste_out = Command::new("tmux")
            .args(["paste-buffer", "-p", "-d", "-b", &buf, "-t", pane])
            .output()
            .context("running tmux paste-buffer")?;
        if !paste_out.status.success() {
            let _ = Command::new("tmux")
                .args(["delete-buffer", "-b", &buf])
                .status();
            bail!(
                "tmux paste-buffer failed: {}",
                String::from_utf8_lossy(&paste_out.stderr).trim()
            );
        }
    }

    if paragraph {
        let keys_out = Command::new("tmux")
            .args(["send-keys", "-t", pane, "C-j", "C-j"])
            .output()
            .context("running tmux send-keys")?;
        if !keys_out.status.success() {
            bail!(
                "tmux send-keys failed: {}",
                String::from_utf8_lossy(&keys_out.stderr).trim()
            );
        }
    }
    Ok(())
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

/// Most names taken from a pane, and their total length.
const SCREEN_TERMS_MAX: usize = 100;
const SCREEN_TERMS_MAX_BYTES: usize = 1000;

/// Runs `cmd` and returns its stdout if it exits 0 within `timeout`.
/// Prevents background CPU/IO starvation (e.g. a busy `tmux` server) from
/// stalling key-release transcription for seconds.
fn run_stdout_timeout(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().unwrap_or_default();
                return status
                    .success()
                    .then(|| String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Names visible in tmux `pane`, most frequent first, after the directory and
/// git branch of `dir`: what is being discussed is usually on screen.
pub fn screen_terms(pane: &str, dir: Option<&Path>) -> Vec<String> {
    let text = run_stdout_timeout(
        Command::new("tmux").args(["capture-pane", "-p", "-t", pane]),
        Duration::from_millis(200),
    )
    .unwrap_or_default();
    let mut names: Vec<String> = dir.map(place_names).unwrap_or_default();
    names.extend(names_in(&text));
    let mut seen = HashSet::new();
    let mut bytes = 0;
    names.retain(|n| seen.insert(n.to_lowercase()));
    names.into_iter()
        .take(SCREEN_TERMS_MAX)
        .take_while(|n| {
            bytes += n.len() + 2;
            bytes <= SCREEN_TERMS_MAX_BYTES
        })
        .collect()
}

/// The repository directory's name and its branch, when they look like names.
fn place_names(dir: &Path) -> Vec<String> {
    let Some(root) = dir.ancestors().take(REPO_TERMS_MAX_DEPTH).find(|d| d.join(".git").exists()) else {
        return Vec::new();
    };
    let git = root.join(".git");
    // In a worktree `.git` is a file naming the real directory.
    let git_dir = match std::fs::read_to_string(&git) {
        Ok(link) => root.join(link.trim().trim_start_matches("gitdir:").trim()),
        Err(_) => git,
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).unwrap_or_default();
    let branch = head.trim().strip_prefix("ref: refs/heads/").and_then(|b| b.rsplit('/').next());
    root.file_name()
        .and_then(|n| n.to_str())
        .into_iter()
        .chain(branch.filter(|b| !matches!(*b, "main" | "master")))
        .filter(|n| speakable(n))
        .map(String::from)
        .collect()
}

/// Identifiers and mid-sentence capitalised words in `text`, by frequency.
fn names_in(text: &str) -> Vec<String> {
    let mut found: HashMap<&str, (usize, usize)> = HashMap::new();
    let is_joint = |c: char| matches!(c, '_' | '-' | '.');
    for line in text.lines() {
        let mut from = 0;
        for word in line.split(|c: char| !(c.is_alphanumeric() || is_joint(c))) {
            let at = from;
            from = at + word.len() + line[at + word.len()..].chars().next().map_or(0, char::len_utf8);
            let name = word.trim_matches(is_joint);
            if !speakable(name) {
                continue;
            }
            // A capital right after a sentence end or a bullet is just a capital.
            let mid_sentence = line[..at]
                .trim_end()
                .ends_with(|c: char| c.is_alphanumeric() || matches!(c, ',' | ';' | ')' | '`'));
            if is_identifier(name) || (mid_sentence && name.starts_with(char::is_uppercase)) {
                let next = found.len();
                found.entry(name).or_insert((0, next)).0 += 1;
            }
        }
    }
    let mut names: Vec<_> = found.into_iter().collect();
    names.sort_by_key(|(_, (count, first))| (std::cmp::Reverse(*count), *first));
    names.into_iter().map(|(n, _)| n.to_string()).collect()
}

fn is_identifier(name: &str) -> bool {
    let camel = name.chars().zip(name.chars().skip(1)).any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    let acronym = name.len() <= 8 && name.chars().all(|c| c.is_uppercase());
    camel || acronym || name.contains(['_', '-', '.'])
}

/// Something one could say, and never a hash, id, key or other secret: these
/// names may be sent to the configured cloud recognizer and corrector.
fn speakable(name: &str) -> bool {
    let digits = name.chars().filter(char::is_ascii_digit).count();
    let switches = name
        .chars()
        .zip(name.chars().skip(1))
        .filter(|(a, b)| a.is_ascii_digit() != b.is_ascii_digit())
        .count();
    let hex = name.len() >= 6 && name.chars().all(|c| c.is_ascii_hexdigit());
    // Random letters: many case changes inside one run of letters.
    let scrambled = name.split(['_', '-', '.']).any(|part| {
        let flips = part.chars().zip(part.chars().skip(1)).filter(|(a, b)| a.is_uppercase() != b.is_uppercase()).count();
        flips > 6
    });
    (3..=30).contains(&name.chars().count())
        && name.starts_with(char::is_alphabetic)
        && digits <= 3
        && switches <= 2
        && !hex
        && !scrambled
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
    fn names_in_finds_identifiers_and_mid_sentence_names() {
        let text = "\u{25cf} The lander merged gi_probe into Navcore, then gi_probe failed.\n\
                    Update src/light_grid.rs on rock-gi. Bash(cargo test) uses WGPU\n";
        let names = names_in(text);
        assert_eq!(names[0], "gi_probe");
        for want in ["Navcore", "light_grid.rs", "rock-gi", "WGPU"] {
            assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
        }
        for plain in ["The", "Update", "lander", "failed", "failed."] {
            assert!(!names.iter().any(|n| n == plain), "{plain} in {names:?}");
        }
    }

    #[test]
    fn names_in_skips_anything_that_could_be_a_secret() {
        let text = "key sk-proj-a8Fj29dKx03Lm and ghp_16C7e42F292c6912E7 token AKIAIOSFODNN7EXAMPLEKEYAB1234\n\
                    commit 3b7f92b deadbeef id 01a2bdd9-c6e2-7300 and aGVsbG8gd29ybGQgZm9v x-QwErTyUiOp\n";
        assert_eq!(names_in(text), Vec::<String>::new());
    }

    #[test]
    fn place_names_reads_repo_and_branch_also_in_a_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("rock");
        std::fs::create_dir_all(repo.join(".git/worktrees/rock-gi")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/master\n").unwrap();
        assert_eq!(place_names(&repo.join("src")), ["rock"]);
        let wt = tmp.path().join("rock-gi");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees/rock-gi").display())).unwrap();
        std::fs::write(repo.join(".git/worktrees/rock-gi/HEAD"), "ref: refs/heads/gi/haze-probes\n").unwrap();
        assert_eq!(place_names(&wt), ["rock-gi", "haze-probes"]);
        // Not simply `tmp`: a parent of the temporary directory may be a repository.
        let deep = tmp.path().join("a/b/c/d/e/f/g/h");
        std::fs::create_dir_all(&deep).unwrap();
        assert!(place_names(&deep).is_empty());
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

    fn sample_tmux_target() -> LockedTarget {
        LockedTarget {
            window_id: 0x2400003,
            window_class: "Alacritty".into(),
            window_pid: Some(1234),
            tmux_pane: Some("%42".into()),
            tmux_pane_pid: Some(5678),
            tmux_app: Some("agy".into()),
            tmux_app_pid: Some(9012),
            tmux_app_started: Some("987654".into()),
            tmux_tty: Some("/dev/pts/7".into()),
            pane_path: Some("/home/user/projects/demo".into()),
            label: "agy \u{b7} demo".into(),
        }
    }

    #[test]
    fn locked_target_json_round_trip_and_save_take() {
        let tmp = tempfile::tempdir().unwrap();
        let target = sample_tmux_target();

        let json = serde_json::to_string(&target).unwrap();
        let decoded: LockedTarget = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, target);

        save_locked_target(tmp.path(), &target).unwrap();
        assert!(locked_target_path(tmp.path()).is_file());

        let taken = take_locked_target(tmp.path());
        assert_eq!(taken, Some(target));
        assert!(!locked_target_path(tmp.path()).exists());
        // Second take is empty (atomic single-consume).
        assert_eq!(take_locked_target(tmp.path()), None);
    }

    #[test]
    fn format_target_label_variants() {
        assert_eq!(
            format_target_label("Alacritty", Some("agy"), Some("%42"), Some("/home/user/projects/demo")),
            "agy \u{b7} demo"
        );
        assert_eq!(
            format_target_label("Alacritty", Some("agy"), Some("%42"), None),
            "agy (%42)"
        );
        assert_eq!(
            format_target_label("Alacritty", Some("agy"), Some("%42"), Some("/")),
            "agy (%42)"
        );
        assert_eq!(
            format_target_label("Alacritty", Some("zsh"), None, None),
            "zsh"
        );
        assert_eq!(
            format_target_label("Alacritty", None, Some("%7"), None),
            "Alacritty (%7)"
        );
        assert_eq!(
            format_target_label("Google-chrome", None, None, None),
            "Google-chrome"
        );
        assert_eq!(format_target_label("", None, None, None), "");
    }

    #[test]
    fn locked_target_context_key_and_draft_target() {
        let tmux_target = sample_tmux_target();
        assert_eq!(tmux_target.context_key(), "pane:%42");
        assert_eq!(
            tmux_target.draft_target(),
            Some(DraftTarget {
                window_pid: 1234,
                pane: "%42".into(),
                pane_pid: 5678,
                app: "agy".into(),
                app_pid: 9012,
                app_started: "987654".into(),
                tty: "/dev/pts/7".into(),
            })
        );

        let mut shell_target = tmux_target.clone();
        shell_target.tmux_app = Some("zsh".into());
        assert_eq!(shell_target.context_key(), "pane:%42");
        assert_eq!(shell_target.draft_target(), None);

        let browser_target = LockedTarget {
            window_id: 0x1a00005,
            window_class: "Google-chrome".into(),
            window_pid: Some(4321),
            tmux_pane: None,
            tmux_pane_pid: None,
            tmux_app: None,
            tmux_app_pid: None,
            tmux_app_started: None,
            tmux_tty: None,
            pane_path: None,
            label: "Google-chrome".into(),
        };
        assert_eq!(browser_target.context_key(), "win:27262981");
        assert_eq!(browser_target.draft_target(), None);
    }

    #[test]
    fn panes_list_matches_exact_id_and_pid() {
        let out = "%1\t100\n%42\t5678\n%420\t5678\n";
        assert!(panes_list_matches(out, "%42", 5678));
        assert!(!panes_list_matches(out, "%42", 9999));
        assert!(!panes_list_matches(out, "%99", 5678));
    }
}
