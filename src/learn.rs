//! Explicit capture of an edited terminal draft. Never reads terminal scrollback,
//! submits a prompt, calls an API, or silently turns message rewrites into gold.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use crate::{
    learn_match::{self, CaptureMatch, MatchKind, Source},
    pipeline::{self, Ctx},
    target::{self, DraftTarget},
    x11::X,
};

const MAX_AGE: f64 = 1800.0;
const CAPTURE_SECS: f64 = 8.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub entry: String,
    pub at: f64,
    pub target: DraftTarget,
    pub text: String,
    pub audio_aligned: bool,
    #[serde(default)]
    pub raw: Option<String>,
    #[serde(default)]
    pub corrected: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pending {
    nonce: String,
    target: DraftTarget,
    created: f64,
    expires: f64,
    deliveries: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Capture {
    pub id: String,
    pub at: f64,
    pub target: DraftTarget,
    pub deliveries: Vec<Delivery>,
    pub matches: Vec<CaptureMatch>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Response {
    id: String,
    error: Option<String>,
    words: usize,
    formatting: usize,
    review: usize,
    #[serde(default)]
    feedback: String,
}

fn root(ctx: &Ctx) -> PathBuf {
    ctx.paths.state_dir.join("learn")
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 160
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn pending_path(ctx: &Ctx, pane: &str) -> Result<PathBuf> {
    let number = pane.strip_prefix('%').context("invalid tmux pane")?;
    ensure!(
        !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit()),
        "invalid tmux pane"
    );
    Ok(root(ctx)
        .join("pending")
        .join(format!("pane-{number}.json")))
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    private_dir(path.parent().context("missing parent")?)?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn focused_target() -> Result<DraftTarget> {
    let pid = X::connect()?
        .active_window_pid()
        .context("no focused terminal")?;
    target::draft_target(pid).context("focus a Codex, Claude Code, or agy draft in tmux")
}

/// Call only for an archived utterance, after attempting delivery to this target.
pub fn record_delivery(
    ctx: &Ctx,
    entry: &Path,
    text: &str,
    destination: DraftTarget,
    audio_aligned: bool,
) -> Result<()> {
    let raw = fs::read_to_string(entry.join("transcript.raw.txt")).ok();
    let corrected = fs::read_to_string(entry.join("transcript.corrected.txt"))
        .ok()
        .or_else(|| raw.clone());
    let entry = entry
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid history id")?;
    ensure!(safe_id(entry), "invalid history id");
    let at = pipeline::now_unix();
    let record = Delivery {
        id: format!("{:020}-{}-{entry}", (at * 1e6) as u64, std::process::id()),
        entry: entry.into(),
        at,
        target: destination,
        text: text.into(),
        audio_aligned,
        raw,
        corrected,
    };
    write_json(
        &root(ctx)
            .join("deliveries")
            .join(format!("{}.json", record.id)),
        &record,
    )
}

fn recent(ctx: &Ctx, target: &DraftTarget, now: f64) -> Vec<Delivery> {
    let mut rows: Vec<Delivery> = fs::read_dir(root(ctx).join("deliveries"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice::<Delivery>(&fs::read(e.path()).ok()?).ok())
        .filter(|d| d.target == *target && d.at <= now && now - d.at <= MAX_AGE)
        .collect();
    rows.sort_by(|a, b| a.at.total_cmp(&b.at));
    if rows.len() > 20 {
        rows.drain(..rows.len() - 20);
    }
    rows
}

pub fn command(ctx: &Ctx) -> Result<()> {
    let result = request_capture(ctx);
    if let Err(e) = &result {
        pipeline::notify(ctx, "dictate: Correction not saved", &e.to_string(), 5000);
    }
    result
}

fn request_capture(ctx: &Ctx) -> Result<()> {
    ensure!(
        !ctx.paths.pidfile.exists(),
        "finish dictating before capturing corrections"
    );
    let target = focused_target()?;
    let now = pipeline::now_unix();
    let deliveries = recent(ctx, &target, now);
    ensure!(
        !deliveries.is_empty(),
        "no recent dictation in this draft's pane; dictate once first"
    );
    let path = pending_path(ctx, &target.pane)?;
    private_dir(path.parent().unwrap())?;
    // Hold this across the editor's rename/claim and response; no stale lock on exit.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("a correction capture is already waiting"))?;
    if let Ok(bytes) = fs::read(&path) {
        let expired = match serde_json::from_slice::<Pending>(&bytes) {
            Ok(old) => old.expires < now,
            Err(_) => {
                fs::metadata(&path)?
                    .modified()?
                    .elapsed()
                    .unwrap_or_default()
                    .as_secs_f64()
                    > CAPTURE_SECS
            }
        };
        ensure!(expired, "a correction capture is already waiting");
        fs::remove_file(&path)?;
    }
    let mut random = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let nonce = random
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let pending = Pending {
        nonce: nonce.clone(),
        target: target.clone(),
        created: now,
        expires: now + CAPTURE_SECS,
        deliveries: deliveries.into_iter().map(|d| d.id).collect(),
    };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(&serde_json::to_vec(&pending)?)?;
    drop(file);
    let response = root(ctx).join("responses").join(format!("{nonce}.json"));
    let result = (|| -> Result<()> {
        ensure!(
            focused_target()? == target,
            "the draft focus changed; try again"
        );
        ensure!(
            Command::new("tmux")
                .args(["send-keys", "-t", &target.pane, "C-g"])
                .status()?
                .success(),
            "could not request the draft"
        );
        let deadline = Instant::now() + Duration::from_secs_f64(CAPTURE_SECS + 2.0);
        while Instant::now() < deadline {
            if let Ok(bytes) = fs::read(&response) {
                let r: Response = serde_json::from_slice(&bytes)?;
                if let Some(error) = r.error {
                    bail!("{error}");
                }
                pipeline::notify(ctx, "✓ Draft captured", &r.feedback, 10000);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        bail!("draft capture timed out; the editor wrapper may not be configured")
    })();
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&response);
    result
}

/// `Ok(false)` means ordinary editing: the shell wrapper must launch Neovim.
pub fn editor_capture(ctx: &Ctx, args: &[OsString]) -> Result<bool> {
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return Ok(false);
    };
    let path = pending_path(ctx, &pane)?;
    let Ok(bytes) = fs::read(&path) else {
        return Ok(false);
    };
    let pending: Pending = serde_json::from_slice(&bytes)?;
    let now = pipeline::now_unix();
    if now < pending.created || now > pending.expires {
        let _ = fs::remove_file(&path);
        return Ok(false);
    }
    if pending.target.pane != pane || !target::editor_from_target(&pending.target) {
        return Ok(false);
    }
    ensure!(
        safe_id(&pending.nonce) && pending.nonce.len() == 32,
        "invalid capture nonce"
    );
    let claimed = path.with_extension(format!("{}.claimed", pending.nonce));
    fs::rename(&path, &claimed)?;
    let result = save_capture(ctx, &pending, args);
    let response = match &result {
        Ok(r) => Response {
            id: r.id.clone(),
            error: None,
            words: r.words,
            formatting: r.formatting,
            review: r.review,
            feedback: r.feedback.clone(),
        },
        Err(e) => Response {
            id: pending.nonce.clone(),
            error: Some(e.to_string()),
            words: 0,
            formatting: 0,
            review: 0,
            feedback: String::new(),
        },
    };
    write_json(
        &root(ctx)
            .join("responses")
            .join(format!("{}.json", pending.nonce)),
        &response,
    )?;
    let _ = fs::remove_file(claimed);
    result?;
    Ok(true)
}

fn draft_without_context(raw: &str, app: &str) -> String {
    if app == "claude" && raw.starts_with("# ─── Claude's last response") {
        let lines: Vec<_> = raw.lines().collect();
        if let Some(i) = lines
            .iter()
            .position(|s| s.starts_with("# ─── Write your reply below this line"))
        {
            return lines[i + 1..]
                .join("\n")
                .trim_start_matches('\n')
                .to_string();
        }
    }
    raw.to_string()
}

fn save_capture(ctx: &Ctx, pending: &Pending, args: &[OsString]) -> Result<Response> {
    let files: Vec<_> = args
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .collect();
    ensure!(files.len() == 1, "expected one external-editor draft file");
    ensure!(
        fs::metadata(&files[0])?.len() <= 1_048_576,
        "draft is too large to capture"
    );
    let raw = fs::read_to_string(&files[0]).context("could not read the editor draft")?;
    let draft = draft_without_context(&raw, &pending.target.app);
    ensure!(!draft.trim().is_empty(), "the draft is empty");
    let mut deliveries = Vec::new();
    for id in &pending.deliveries {
        ensure!(safe_id(id), "invalid delivery id");
        let d: Delivery = serde_json::from_slice(&fs::read(
            root(ctx).join("deliveries").join(format!("{id}.json")),
        )?)?;
        ensure!(
            d.id == *id && d.target == pending.target,
            "delivery target mismatch"
        );
        deliveries.push(d);
    }
    let sources: Vec<_> = deliveries
        .iter()
        .map(|d| Source {
            id: d.id.clone(),
            text: d.text.clone(),
        })
        .collect();
    let matches = learn_match::match_draft(&sources, &draft);
    let response = Response {
        id: pending.nonce.clone(),
        error: None,
        words: matches
            .iter()
            .filter(|m| matches!(m.kind, MatchKind::Lexical))
            .map(|m| m.edits.len())
            .sum(),
        formatting: matches
            .iter()
            .filter(|m| matches!(m.kind, MatchKind::Formatting))
            .count(),
        review: matches
            .iter()
            .filter(|m| matches!(m.kind, MatchKind::Review))
            .count(),
        feedback: capture_feedback(&matches, &draft),
    };
    let capture = Capture {
        id: pending.nonce.clone(),
        at: pipeline::now_unix(),
        target: pending.target.clone(),
        deliveries,
        matches,
    };
    ensure!(
        capture.at <= pending.expires + 1.0,
        "draft capture expired before it could be saved"
    );
    let dir = root(ctx).join("captures").join(&capture.id);
    private_dir(&dir)?;
    fs::write(dir.join("editor.raw.txt"), raw)?;
    fs::write(dir.join("draft.txt"), draft)?;
    write_json(&dir.join("capture.json"), &capture)?;
    Ok(response)
}

/// A bounded, readable receipt, including the actual draft for captures with no edits.
fn capture_feedback(matches: &[CaptureMatch], draft: &str) -> String {
    fn preview(text: &str, limit: usize) -> String {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut chars = text.chars();
        let mut short: String = chars.by_ref().take(limit).collect();
        if chars.next().is_some() {
            short.push('…');
        }
        short
    }
    let edits: Vec<_> = matches
        .iter()
        .filter(|m| m.kind == MatchKind::Lexical)
        .flat_map(|m| &m.edits)
        .collect();
    let formatting = matches
        .iter()
        .filter(|m| m.kind == MatchKind::Formatting)
        .count();
    let review = matches
        .iter()
        .filter(|m| m.kind == MatchKind::Review)
        .count();
    let mut status = Vec::new();
    if !edits.is_empty() {
        status.push(format!(
            "{} word correction{}",
            edits.len(),
            if edits.len() == 1 { "" } else { "s" }
        ));
    }
    if formatting > 0 {
        status.push(format!(
            "{formatting} formatting change{}",
            if formatting == 1 { "" } else { "s" }
        ));
    }
    if review > 0 {
        status.push(format!(
            "{review} passage{} saved for review",
            if review == 1 { "" } else { "s" }
        ));
    }
    let mut lines = vec![if status.is_empty() {
        "No changes found in the matched dictation.".into()
    } else {
        status.join(" · ")
    }];
    for edit in edits.iter().take(4) {
        lines.push(format!(
            "{} → {}",
            preview(&edit.from, 45),
            preview(&edit.to, 45)
        ));
    }
    if edits.len() > 4 {
        lines.push(format!("+{} more corrections", edits.len() - 4));
    }
    lines.push(format!("\nCaptured draft:\n{}", preview(draft, 220)));
    lines.join("\n")
}

pub fn list(ctx: &Ctx, n: usize) -> Result<String> {
    let mut rows: Vec<Capture> = fs::read_dir(root(ctx).join("captures"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice(&fs::read(e.path().join("capture.json")).ok()?).ok())
        .collect();
    rows.sort_by(|a, b| b.at.total_cmp(&a.at));
    let mut out = String::new();
    for r in rows.iter().take(n) {
        let words: usize = r
            .matches
            .iter()
            .filter(|m| matches!(m.kind, MatchKind::Lexical))
            .map(|m| m.edits.len())
            .sum();
        let review = r
            .matches
            .iter()
            .filter(|m| matches!(m.kind, MatchKind::Review))
            .count();
        out.push_str(&format!(
            "{}  {:6} {:>4}  {} word fixes, {} for review\n",
            r.id, r.target.app, r.target.pane, words, review
        ));
    }
    Ok(out)
}

fn approve_entry(ctx: &Ctx, capture: &Capture, entry: &str) -> Result<String> {
    ensure!(safe_id(entry), "use a complete history entry id");
    let matching: Vec<_> = capture
        .matches
        .iter()
        .filter(|m| {
            m.source_ids.len() == 1
                && capture
                    .deliveries
                    .iter()
                    .any(|d| d.id == m.source_ids[0] && d.entry == entry)
        })
        .collect();
    ensure!(
        matching.len() == 1,
        "entry does not have one unambiguous match in this capture"
    );
    let m = matching[0];
    ensure!(
        !matches!(m.kind, MatchKind::Review),
        "this edit needs manual alignment; it cannot become a gold transcript automatically"
    );
    let d = capture
        .deliveries
        .iter()
        .find(|d| d.id == m.source_ids[0])
        .unwrap();
    ensure!(
        d.audio_aligned,
        "this dictation used a spoken edit; its saved audio does not cover the full text"
    );
    let dir = ctx.history.dir.join(entry);
    ensure!(dir.join("audio.wav").is_file(), "saved audio is missing");
    let gold = dir.join("transcript.gold.txt");
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&gold)
    {
        Ok(mut file) => writeln!(file, "{}", m.edited.trim())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(&gold)?;
            ensure!(
                existing.trim() == m.edited.trim(),
                "a different gold transcript already exists; it was preserved"
            );
        }
        Err(e) => return Err(e.into()),
    }
    write_json(
        &dir.join("transcript.gold.source.json"),
        &serde_json::json!({"capture": capture.id, "source": "edited_draft_explicit_approval", "at": pipeline::now_unix()}),
    )?;
    Ok(format!("Approved {} from capture {}\n", entry, capture.id))
}

pub fn show(ctx: &Ctx, id: &str, approve: Option<&str>) -> Result<String> {
    ensure!(safe_id(id), "invalid capture id");
    let r: Capture = serde_json::from_slice(&fs::read(
        root(ctx).join("captures").join(id).join("capture.json"),
    )?)?;
    if let Some(entry) = approve {
        return approve_entry(ctx, &r, entry);
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&r)?))
}

/// Append `heard -> meant` to a `mishearings.txt` file, creating it if missing
/// and skipping case-insensitive duplicates. Preserves comments and formatting.
pub fn append_mishearing(path: &Path, heard: &str, meant: &str) -> Result<bool> {
    let heard = heard.trim();
    let meant = meant.trim();
    if heard.is_empty()
        || meant.is_empty()
        || heard == meant
        || heard.contains(['\n', '\r'])
        || meant.contains(['\n', '\r'])
    {
        return Ok(false);
    }
    let heard_key = heard.to_lowercase();
    let meant_key = meant.to_lowercase();
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    for line in existing.lines() {
        let body = line.split('#').next().unwrap_or("").trim();
        if body.split_once("->").is_some_and(|(h, m)| {
            h.trim().to_lowercase() == heard_key && m.trim().to_lowercase() == meant_key
        }) {
            return Ok(false);
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(file)?;
    }
    writeln!(file, "{heard} -> {meant}")?;
    Ok(true)
}

fn unreviewed_captures(ctx: &Ctx) -> Vec<(PathBuf, Capture)> {
    let mut rows: Vec<(PathBuf, Capture)> = fs::read_dir(root(ctx).join("captures"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let dir = e.path();
            if dir.join("reviewed").exists() {
                return None;
            }
            let cap: Capture =
                serde_json::from_slice(&fs::read(dir.join("capture.json")).ok()?).ok()?;
            Some((dir, cap))
        })
        .collect();
    rows.sort_by(|a, b| a.1.at.total_cmp(&b.1.at).then_with(|| a.1.id.cmp(&b.1.id)));
    rows
}

fn capture_word_edits(capture: &Capture) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut edits = Vec::new();
    for m in &capture.matches {
        if m.kind != MatchKind::Lexical {
            continue;
        }
        for e in &m.edits {
            let from = e.from.trim();
            let to = e.to.trim();
            if from.is_empty() || to.is_empty() || from == to {
                continue;
            }
            if seen.insert((from.to_lowercase(), to.to_lowercase())) {
                edits.push((from.to_string(), to.to_string()));
            }
        }
    }
    edits
}

fn approvable_entries(capture: &Capture) -> Vec<String> {
    let mut entries = Vec::new();
    for m in &capture.matches {
        if m.source_ids.len() != 1 || matches!(m.kind, MatchKind::Review) {
            continue;
        }
        if let Some(d) = capture
            .deliveries
            .iter()
            .find(|d| d.id == m.source_ids[0] && !entries.contains(&d.entry))
        {
            entries.push(d.entry.clone());
        }
    }
    entries
}

fn format_capture_summary(index: usize, total: usize, cap: &Capture) -> String {
    let mut lines = vec![format!(
        "\n[{index}/{total}] {}  app={}  pane={}",
        cap.id, cap.target.app, cap.target.pane
    )];
    for (i, m) in cap.matches.iter().enumerate() {
        let kind = match m.kind {
            MatchKind::Unchanged => "unchanged",
            MatchKind::Formatting => "formatting",
            MatchKind::Lexical => "lexical",
            MatchKind::Review => "review",
        };
        let entry = if m.source_ids.len() == 1 {
            cap.deliveries
                .iter()
                .find(|d| d.id == m.source_ids[0])
                .map(|d| d.entry.as_str())
                .unwrap_or("?")
        } else {
            "multiple"
        };
        lines.push(format!("  match {} ({kind}, entry={entry}):", i + 1));
        lines.push(format!("    heard:  {}", m.original.trim()));
        lines.push(format!("    edited: {}", m.edited.trim()));
    }
    let edits = capture_word_edits(cap);
    if edits.is_empty() {
        lines.push("  word changes: (none)".into());
    } else {
        lines.push("  word changes:".into());
        for (from, to) in &edits {
            lines.push(format!("    {from} -> {to}"));
        }
    }
    lines.join("\n") + "\n"
}

fn apply_approve<W: Write>(ctx: &Ctx, cap: &Capture, out: &mut W) -> Result<()> {
    let entries = approvable_entries(cap);
    if entries.is_empty() {
        writeln!(out, "  no approvable match in this capture")?;
        return Ok(());
    }
    for entry in entries {
        let gold_existed = ctx
            .history
            .dir
            .join(&entry)
            .join("transcript.gold.txt")
            .exists();
        match approve_entry(ctx, cap, &entry) {
            Ok(_) if gold_existed => writeln!(out, "  gold already matches for {entry}")?,
            Ok(_) => writeln!(out, "  approved gold for {entry}")?,
            Err(e) => writeln!(out, "  could not approve {entry}: {e}")?,
        }
    }
    Ok(())
}

fn apply_mishearings<W: Write>(path: &Path, cap: &Capture, out: &mut W) -> Result<()> {
    let edits = capture_word_edits(cap);
    if edits.is_empty() {
        writeln!(out, "  no word changes to add to {}", path.display())?;
        return Ok(());
    }
    for (heard, meant) in edits {
        if append_mishearing(path, &heard, &meant)? {
            writeln!(out, "  added mishearing: {heard} -> {meant}")?;
        } else {
            writeln!(out, "  mishearing already present: {heard} -> {meant}")?;
        }
    }
    Ok(())
}

fn mark_reviewed(dir: &Path, action: &str) -> Result<()> {
    fs::write(
        dir.join("reviewed"),
        format!("{action} {:.0}\n", pipeline::now_unix()),
    )?;
    Ok(())
}

fn review_io<R: BufRead, W: Write>(
    ctx: &Ctx,
    mishearings_path: &Path,
    dry_run: bool,
    mut input: R,
    mut out: W,
) -> Result<()> {
    let items = unreviewed_captures(ctx);
    if items.is_empty() {
        writeln!(out, "No unreviewed captures.")?;
        return Ok(());
    }
    if dry_run {
        writeln!(out, "{} unreviewed capture(s) (dry run):", items.len())?;
        for (idx, (_, cap)) in items.iter().enumerate() {
            write!(out, "{}", format_capture_summary(idx + 1, items.len(), cap))?;
        }
        return Ok(());
    }
    let mut line = String::new();
    for (idx, (dir, cap)) in items.iter().enumerate() {
        write!(out, "{}", format_capture_summary(idx + 1, items.len(), cap))?;
        loop {
            write!(
                out,
                "[a]pprove gold  [m]ishearing  [b]oth  [s]kip  [q]uit > "
            )?;
            out.flush()?;
            line.clear();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            match line.trim().to_ascii_lowercase().as_str() {
                "a" | "approve" => {
                    apply_approve(ctx, cap, &mut out)?;
                    mark_reviewed(dir, "approve")?;
                    break;
                }
                "m" | "mishearing" => {
                    apply_mishearings(mishearings_path, cap, &mut out)?;
                    mark_reviewed(dir, "mishearing")?;
                    break;
                }
                "b" | "both" => {
                    apply_approve(ctx, cap, &mut out)?;
                    apply_mishearings(mishearings_path, cap, &mut out)?;
                    mark_reviewed(dir, "both")?;
                    break;
                }
                "s" | "skip" => {
                    mark_reviewed(dir, "skip")?;
                    writeln!(out, "  skipped")?;
                    break;
                }
                "q" | "quit" => {
                    writeln!(out, "Stopped; {} capture(s) remaining.", items.len() - idx)?;
                    return Ok(());
                }
                _ => {
                    writeln!(
                        out,
                        "Choose a (approve), m (mishearing), b (both), s (skip), or q (quit)."
                    )?;
                }
            }
        }
    }
    Ok(())
}

pub fn review(ctx: &Ctx, dry_run: bool) -> Result<()> {
    let mishearings = crate::correct::keys_file().with_file_name("mishearings.txt");
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    review_io(ctx, &mishearings, dry_run, stdin.lock(), stdout.lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Ctx, DraftTarget, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::Paths::resolve(&crate::config::Env::default()).unwrap();
        paths.state_dir = temp.path().join("state");
        paths.datadir = temp.path().join("cache");
        paths.history_dir = temp.path().join("history");
        paths.rundir = temp.path().join("runtime");
        paths.log = paths.state_dir.join("dictate.log");
        paths.pidfile = temp.path().join("recording.pid");
        paths.ensure_private_dirs().unwrap();
        let ctx = Ctx::new(crate::config::Config::default(), paths, true).unwrap();
        let target = DraftTarget {
            window_pid: 1,
            pane: "%12".into(),
            pane_pid: 2,
            app: "codex".into(),
            app_pid: 3,
            app_started: "456".into(),
            tty: "/dev/pts/123".into(),
        };
        let entry = ctx.history.dir.join("2026-10-26_12-00-00-123-0");
        fs::create_dir(&entry).unwrap();
        fs::write(entry.join("audio.wav"), b"fixture audio, never modified").unwrap();
        (temp, ctx, target, entry)
    }

    fn edited_capture(
        ctx: &Ctx,
        target: DraftTarget,
        entry: &Path,
        aligned: bool,
    ) -> (Response, PathBuf) {
        let original = "Please ask the worker to fix the calling bug before we run the next test.";
        let edited = "Please ask the worker to fix the culling bug before we run the next test.";
        fs::write(entry.join("transcript.raw.txt"), original).unwrap();
        record_delivery(ctx, entry, original, target.clone(), aligned).unwrap();
        let now = pipeline::now_unix();
        let pending = Pending {
            nonce: "0123456789abcdef0123456789abcdef".into(),
            target: target.clone(),
            created: now,
            expires: now + 8.0,
            deliveries: recent(ctx, &target, now)
                .into_iter()
                .map(|d| d.id)
                .collect(),
        };
        let draft = ctx.paths.datadir.join("draft with spaces.md");
        fs::write(&draft, edited).unwrap();
        let result = save_capture(
            ctx,
            &pending,
            &[OsString::from("+3"), draft.clone().into_os_string()],
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&draft).unwrap(), edited);
        assert_eq!(result.words, 1);
        assert!(result
            .feedback
            .contains("1 word correction\ncalling → culling"));
        assert!(result.feedback.contains(edited));
        (result, draft)
    }

    #[test]
    fn capture_preserves_draft_and_requires_explicit_gold_approval() {
        let (_temp, ctx, target, entry) = fixture();
        let (result, _) = edited_capture(&ctx, target, &entry, true);
        assert!(!entry.join("transcript.gold.txt").exists());
        let entry_id = entry.file_name().unwrap().to_str().unwrap();
        show(&ctx, &result.id, Some(entry_id)).unwrap();
        assert!(fs::read_to_string(entry.join("transcript.gold.txt"))
            .unwrap()
            .contains("culling bug"));
        assert_eq!(
            fs::read(entry.join("audio.wav")).unwrap(),
            b"fixture audio, never modified"
        );
        fs::write(
            entry.join("transcript.gold.txt"),
            "a previously checked transcript",
        )
        .unwrap();
        assert!(show(&ctx, &result.id, Some(entry_id)).is_err());
        assert_eq!(
            fs::read_to_string(entry.join("transcript.gold.txt")).unwrap(),
            "a previously checked transcript"
        );
    }

    #[test]
    fn spoken_edit_audio_cannot_be_approved_as_a_full_transcript() {
        let (_temp, ctx, target, entry) = fixture();
        let (result, _) = edited_capture(&ctx, target, &entry, false);
        assert!(show(
            &ctx,
            &result.id,
            Some(entry.file_name().unwrap().to_str().unwrap())
        )
        .is_err());
        assert!(!entry.join("transcript.gold.txt").exists());
    }

    #[test]
    fn deliveries_are_scoped_to_the_same_cli_instance_and_time_window() {
        let (_temp, ctx, mut target, entry) = fixture();
        record_delivery(&ctx, &entry, "some words", target.clone(), true).unwrap();
        let now = pipeline::now_unix();
        assert_eq!(recent(&ctx, &target, now).len(), 1);
        assert!(recent(&ctx, &target, now + MAX_AGE + 1.0).is_empty());
        target.app_started = "new instance".into();
        assert!(recent(&ctx, &target, now).is_empty());
        target.app_started = "456".into();
        target.pane = "%13".into();
        assert!(recent(&ctx, &target, now).is_empty());
    }
    #[test]
    fn context_removed_only_for_the_exact_claude_header() {
        let raw = "# ─── Claude's last response (for reference; removed on save) ───\n# old\n# ─── Write your reply below this line ───\n\nfix the culling bug";
        assert_eq!(draft_without_context(raw, "claude"), "fix the culling bug");
        assert_eq!(draft_without_context(raw, "codex"), raw);
        assert_eq!(
            draft_without_context("# My heading\nfix it", "claude"),
            "# My heading\nfix it"
        );
    }
    #[test]
    fn identifiers_cannot_escape_the_capture_store() {
        for id in ["", "..", "../other", "/tmp/a", "%2"] {
            assert!(!safe_id(id));
        }
        assert!(safe_id("2026-10-26_13-00-52-792402-0"));
    }

    #[test]
    fn capture_receipt_distinguishes_unchanged_formatting_and_review() {
        let source = Source {
            id: "a".into(),
            text: "Please run cargo test.".into(),
        };
        for (draft, expected) in [
            (
                "Please run cargo test.",
                "No changes found in the matched dictation.",
            ),
            ("please run `cargo test`!", "1 formatting change"),
            (
                "The weather is clear and the train leaves at noon.",
                "1 passage saved for review",
            ),
        ] {
            let receipt = capture_feedback(
                &learn_match::match_draft(std::slice::from_ref(&source), draft),
                draft,
            );
            assert!(receipt.starts_with(expected), "{receipt}");
            assert!(receipt.ends_with(draft), "{receipt}");
        }
        let long = "日本語 ".repeat(200);
        let receipt = capture_feedback(&learn_match::match_draft(&[source], &long), &long);
        assert!(receipt.ends_with('…'));
        assert!(receipt.chars().count() < 300);
    }

    fn write_test_capture(
        ctx: &Ctx,
        target: &DraftTarget,
        id: &str,
        at: f64,
        entry_id: &str,
        original: &str,
        edited: &str,
    ) -> PathBuf {
        let entry_dir = ctx.history.dir.join(entry_id);
        fs::create_dir_all(&entry_dir).unwrap();
        fs::write(entry_dir.join("audio.wav"), b"fixture wav").unwrap();
        let delivery_id = format!("del-{id}");
        let delivery = Delivery {
            id: delivery_id.clone(),
            entry: entry_id.into(),
            at,
            target: target.clone(),
            text: original.into(),
            audio_aligned: true,
            raw: Some(original.into()),
            corrected: Some(original.into()),
        };
        let matches = learn_match::match_draft(
            &[Source {
                id: delivery_id,
                text: original.into(),
            }],
            edited,
        );
        let cap = Capture {
            id: id.into(),
            at,
            target: target.clone(),
            deliveries: vec![delivery],
            matches,
        };
        let dir = root(ctx).join("captures").join(id);
        write_json(&dir.join("capture.json"), &cap).unwrap();
        dir
    }

    #[test]
    fn append_mishearing_creates_dedups_and_preserves_comments() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/mishearings.txt");

        assert!(append_mishearing(&path, "calling", "culling").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "calling -> culling\n");
        // Case-insensitive duplicate is skipped.
        assert!(!append_mishearing(&path, "Calling", "CULLING").unwrap());
        assert!(!append_mishearing(&path, "same", "same").unwrap());
        assert!(!append_mishearing(&path, "", "x").unwrap());

        // Preserves existing comments and handles missing trailing newline.
        fs::write(
            &path,
            "# Known recognizer mistakes\ncalling -> culling # keep me\nfoo -> bar",
        )
        .unwrap();
        assert!(!append_mishearing(&path, "calling", "culling").unwrap());
        assert!(append_mishearing(&path, "deep sea", "DeepSeek").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Known recognizer mistakes\ncalling -> culling # keep me\nfoo -> bar\ndeep sea -> DeepSeek\n"
        );
    }

    #[test]
    fn review_dry_run_and_marker_skipping() {
        let (temp, ctx, target, _) = fixture();
        let c_old = write_test_capture(
            &ctx,
            &target,
            "cap_old",
            100.0,
            "2026-10-26_12-00-01-000-0",
            "Please ask the worker to fix the calling bug before we run the next test.",
            "Please ask the worker to fix the culling bug before we run the next test.",
        );
        let c_new = write_test_capture(
            &ctx,
            &target,
            "cap_new",
            200.0,
            "2026-10-26_12-00-02-000-0",
            "Please ask the worker to run the deep sea bench before we ship the build.",
            "Please ask the worker to run the DeepSeek bench before we ship the build.",
        );
        let c_done = write_test_capture(
            &ctx,
            &target,
            "cap_done",
            50.0,
            "2026-10-26_12-00-00-000-0",
            "Already reviewed sentence that should be skipped right away today.",
            "Already reviewed sentence that should be skipped right away today.",
        );
        mark_reviewed(&c_done, "skip").unwrap();

        let mishearings = temp.path().join("mishearings.txt");
        let mut out = Vec::new();
        review_io(&ctx, &mishearings, true, &b""[..], &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("2 unreviewed capture(s) (dry run):"), "{text}");
        let old_pos = text.find("cap_old").expect("cap_old present");
        let new_pos = text.find("cap_new").expect("cap_new present");
        assert!(old_pos < new_pos, "oldest capture must come first: {text}");
        assert!(!text.contains("cap_done"), "reviewed capture must be skipped");
        assert!(text.contains("app=codex"), "{text}");
        assert!(text.contains("calling -> culling"), "{text}");
        assert!(!c_old.join("reviewed").exists());
        assert!(!c_new.join("reviewed").exists());
        assert!(!mishearings.exists());
    }

    #[test]
    fn review_actions_approve_mishearing_both_skip_quit_and_edge_cases() {
        let (temp, ctx, target, _) = fixture();
        let e1 = "2026-10-26_12-01-00-000-0";
        let e2 = "2026-10-26_12-02-00-000-0";
        let e3 = "2026-10-26_12-03-00-000-0";
        let e4 = "2026-10-26_12-04-00-000-0";
        let e5 = "2026-10-26_12-05-00-000-0";
        let e6 = "2026-10-26_12-06-00-000-0";

        let c1 = write_test_capture(
            &ctx,
            &target,
            "c1_approve",
            100.0,
            e1,
            "Please ask the worker to fix the calling bug before we run the next test.",
            "Please ask the worker to fix the culling bug before we run the next test.",
        );
        let c2 = write_test_capture(
            &ctx,
            &target,
            "c2_mishearing",
            200.0,
            e2,
            "Please ask the worker to inspect the zefir build before we run the next test.",
            "Please ask the worker to inspect the Zephyr build before we run the next test.",
        );
        let c3 = write_test_capture(
            &ctx,
            &target,
            "c3_both",
            300.0,
            e3,
            "Please ask the worker to test the parakeets engine before we run the next test.",
            "Please ask the worker to test the Parakeet engine before we run the next test.",
        );
        let c4 = write_test_capture(
            &ctx,
            &target,
            "c4_no_match",
            400.0,
            e4,
            "Please review the deployment plan before we send it to the team.",
            "Completely unrelated rewritten text that cannot be aligned automatically.",
        );
        let c5 = write_test_capture(
            &ctx,
            &target,
            "c5_skip",
            500.0,
            e5,
            "Please ask the worker to check the whisper server before we run the next test.",
            "Please ask the worker to check the Whisper server before we run the next test.",
        );
        let c6 = write_test_capture(
            &ctx,
            &target,
            "c6_remaining",
            600.0,
            e6,
            "Please ask the worker to check the cargo build before we run the next test.",
            "Please ask the worker to check the Cargo build before we run the next test.",
        );
        let mishearings = temp.path().join("mishearings.txt");
        let input = b"a\nm\nz\nb\na\ns\nq\n";
        let mut out = Vec::new();
        review_io(&ctx, &mishearings, false, &input[..], &mut out).unwrap();
        let log = String::from_utf8(out).unwrap();

        // c1: approved gold, no mishearing added
        assert!(c1.join("reviewed").exists());
        assert!(fs::read_to_string(ctx.history.dir.join(e1).join("transcript.gold.txt"))
            .unwrap()
            .contains("culling bug"));

        // c2: mishearing added, no gold written
        assert!(c2.join("reviewed").exists());
        assert!(!ctx.history.dir.join(e2).join("transcript.gold.txt").exists());

        // c3: invalid input reprompted, then both gold and mishearing applied
        assert!(log.contains("Choose a (approve)"), "{log}");
        assert!(c3.join("reviewed").exists());
        assert!(fs::read_to_string(ctx.history.dir.join(e3).join("transcript.gold.txt"))
            .unwrap()
            .contains("Parakeet engine"));

        let mh = fs::read_to_string(&mishearings).unwrap();
        assert!(!mh.contains("calling -> culling"), "{mh}");
        assert!(mh.contains("zefir -> Zephyr\n"), "{mh}");
        assert!(mh.contains("parakeets -> Parakeet\n"), "{mh}");

        // c4: approve reported cleanly when no approvable match exists
        assert!(c4.join("reviewed").exists());
        assert!(log.contains("no approvable match in this capture"), "{log}");

        // c5: skipped
        assert!(c5.join("reviewed").exists());

        // c6: quit left it unreviewed
        assert!(!c6.join("reviewed").exists());
        assert!(log.contains("Stopped; 1 capture(s) remaining."), "{log}");

        // Existing different gold is preserved and reported cleanly on next run.
        fs::write(
            ctx.history.dir.join(e6).join("transcript.gold.txt"),
            "existing gold label\n",
        )
        .unwrap();
        let mut out2 = Vec::new();
        review_io(&ctx, &mishearings, false, &b"a\n"[..], &mut out2).unwrap();
        let log2 = String::from_utf8(out2).unwrap();
        assert!(log2.contains("could not approve"), "{log2}");
        assert_eq!(
            fs::read_to_string(ctx.history.dir.join(e6).join("transcript.gold.txt")).unwrap(),
            "existing gold label\n"
        );
        assert!(c6.join("reviewed").exists());

        // Queue is now empty.
        let mut out3 = Vec::new();
        review_io(&ctx, &mishearings, false, &b""[..], &mut out3).unwrap();
        assert_eq!(String::from_utf8(out3).unwrap(), "No unreviewed captures.\n");
    }
}
