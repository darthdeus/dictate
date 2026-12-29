//! Multi-part dictation staging buffer.
//!
//! Lets the user dictate several chunks while browsing or scrolling across
//! windows, inspect them in the persistent overlay dock, undo the last chunk,
//! and flush everything at once as separate paragraphs.
//!
//! Private state lives in `state_dir/buffer.json` (0600, atomic rename,
//! serialized with `rundir/dictate-buffer.lock`). Flushing or clearing saves
//! a backup in `state_dir/buffer-last.json` so `dictate buffer restore` can
//! recover an accidental clear or misdirected paste.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BUFFER_FILE: &str = "buffer.json";
const BACKUP_FILE: &str = "buffer-last.json";
const BUFFER_LOCK_FILE: &str = "dictate-buffer.lock";
const BUFFERING_FLAG_FILE: &str = "dictate.buffering";

static TMP_CTR: AtomicU64 = AtomicU64::new(0);

/// One dictated chunk staged in the buffer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub text: String,
    #[serde(default)]
    pub raw: String,
    #[serde(default)]
    pub history_id: String,
    #[serde(default)]
    pub audio_aligned: bool,
    pub ts: f64,
}

/// Persisted multi-part draft buffer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Buffer {
    #[serde(default)]
    pub chunks: Vec<Chunk>,
}

impl Buffer {
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Joins staged chunks as separate paragraphs (`\n\n`).
    pub fn joined_text(&self) -> String {
        self.chunks
            .iter()
            .map(|c| c.text.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

pub fn buffer_path(state_dir: &Path) -> PathBuf {
    state_dir.join(BUFFER_FILE)
}

pub fn backup_path(state_dir: &Path) -> PathBuf {
    state_dir.join(BACKUP_FILE)
}

pub fn overlay_buffer_path(rundir: &Path) -> PathBuf {
    crate::pipeline::overlay_state_path(rundir).with_file_name("buffer.json")
}

fn buffering_flag_path(rundir: &Path) -> PathBuf {
    rundir.join(BUFFERING_FLAG_FILE)
}

/// Marks the active recording as destined for the buffer instead of immediate paste.
pub fn set_buffering(rundir: &Path) -> Result<()> {
    write_atomic(&buffering_flag_path(rundir), b"1\n")
}

pub fn is_buffering(rundir: &Path) -> bool {
    buffering_flag_path(rundir).exists()
}

pub fn clear_buffering(rundir: &Path) {
    let _ = std::fs::remove_file(buffering_flag_path(rundir));
}

/// Atomically claims and removes the in-flight buffering flag.
pub fn take_buffering(rundir: &Path) -> bool {
    let src = buffering_flag_path(rundir);
    let n = TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let claimed = rundir.join(format!(".dictate.buffering.take.{}.{n}.tmp", std::process::id()));
    if std::fs::rename(&src, &claimed).is_ok() {
        let _ = std::fs::remove_file(&claimed);
        true
    } else {
        false
    }
}

fn open_lock(rundir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(rundir)?;
    let path = rundir.join(BUFFER_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let n = TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("buffer");
    let tmp = dest.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming {} to {}", tmp.display(), dest.display()));
    }
    Ok(())
}

fn read_file(path: &Path) -> Buffer {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_file(path: &Path, buf: &Buffer) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(buf).context("serializing buffer")?;
    write_atomic(path, &bytes)
}

/// Reads the current buffer without locking (for read-only UI/context queries).
pub fn load(state_dir: &Path) -> Buffer {
    read_file(&buffer_path(state_dir))
}

/// Returns up to `max` most recent chunk texts for correction context.
pub fn recent_texts(state_dir: &Path, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }
    let buf = load(state_dir);
    let start = buf.chunks.len().saturating_sub(max);
    buf.chunks[start..].iter().map(|c| c.text.clone()).collect()
}

/// Appends one chunk and returns the updated buffer.
pub fn append(state_dir: &Path, rundir: &Path, chunk: Chunk) -> Result<Buffer> {
    let _lock = open_lock(rundir)?;
    let path = buffer_path(state_dir);
    let mut buf = read_file(&path);
    buf.chunks.push(chunk);
    save_file(&path, &buf)?;
    Ok(buf)
}

/// Removes and returns the last chunk alongside the remaining buffer.
pub fn pop(state_dir: &Path, rundir: &Path) -> Result<(Option<Chunk>, Buffer)> {
    let _lock = open_lock(rundir)?;
    let path = buffer_path(state_dir);
    let mut buf = read_file(&path);
    let popped = buf.chunks.pop();
    if popped.is_some() {
        save_file(&path, &buf)?;
    }
    Ok((popped, buf))
}

/// Atomically takes all chunks, saving a backup in `buffer-last.json` when
/// non-empty, and clears `buffer.json`.
pub fn take_all(state_dir: &Path, rundir: &Path) -> Result<Vec<Chunk>> {
    let _lock = open_lock(rundir)?;
    let path = buffer_path(state_dir);
    let buf = read_file(&path);
    if buf.is_empty() {
        return Ok(Vec::new());
    }
    save_file(&backup_path(state_dir), &buf)?;
    save_file(&path, &Buffer::default())?;
    Ok(buf.chunks)
}

/// Clears all chunks (saving a backup when non-empty) and returns how many were cleared.
pub fn clear(state_dir: &Path, rundir: &Path) -> Result<usize> {
    Ok(take_all(state_dir, rundir)?.len())
}

/// Restores chunks from `buffer-last.json` (prepending before any chunks
/// dictated since, so nothing is lost). Returns `None` when no backup exists.
pub fn restore(state_dir: &Path, rundir: &Path) -> Result<Option<Buffer>> {
    let _lock = open_lock(rundir)?;
    let bpath = backup_path(state_dir);
    let backup = read_file(&bpath);
    if backup.is_empty() {
        return Ok(None);
    }
    let path = buffer_path(state_dir);
    let current = read_file(&path);
    let mut merged = backup;
    merged.chunks.extend(current.chunks);
    save_file(&path, &merged)?;
    let _ = std::fs::remove_file(&bpath);
    Ok(Some(merged))
}

fn pretty_key(spec: &str) -> String {
    let lower = spec.to_ascii_lowercase();
    if let Some(prefix) = lower.strip_suffix("+f19") {
        format!("{prefix}+caps")
    } else if lower == "f19" {
        "caps".to_string()
    } else {
        lower
    }
}

/// Builds a concise hotkey hint for the overlay dock from `DICTATE_HOTKEYS`.
pub fn dock_hint(hotkeys: &str, layer2: &str) -> String {
    let find_all = |spec: &str, target: &str| -> Vec<String> {
        spec.split_whitespace()
            .filter_map(|pair| {
                let (k, a) = pair.split_once('=')?;
                (a == target).then(|| pretty_key(k))
            })
            .collect()
    };
    let mut parts = Vec::new();
    let paste = find_all(hotkeys, "buffer-paste");
    if !paste.is_empty() {
        parts.push(format!("{} paste", paste.join("/")));
    } else {
        let l2 = find_all(layer2, "buffer-paste");
        if !l2.is_empty() {
            parts.push(format!("layer+{} paste", l2.join("/")));
        }
    }
    let pop = find_all(hotkeys, "buffer-pop");
    if !pop.is_empty() {
        parts.push(format!("{} undo", pop.join("/")));
    } else {
        let l2 = find_all(layer2, "buffer-pop");
        if !l2.is_empty() {
            parts.push(format!("layer+{} undo", l2.join("/")));
        }
    }
    let clear = find_all(hotkeys, "buffer-clear");
    if !clear.is_empty() {
        parts.push(format!("{} clear", clear.join("/")));
    } else {
        let l2 = find_all(layer2, "buffer-clear");
        if !l2.is_empty() {
            parts.push(format!("layer+{} clear", l2.join("/")));
        }
    }
    if parts.is_empty() {
        "dictate buffer paste · pop · clear".to_string()
    } else {
        parts.join(" · ")
    }
}

/// Payload written to `<overlay-dir>/buffer.json` for `overlay.py`'s `BufferDock`.
pub fn overlay_payload(buf: &Buffer, hint: &str) -> serde_json::Value {
    let chunks: Vec<&str> = buf.chunks.iter().map(|c| c.text.as_str()).collect();
    serde_json::json!({
        "active": !buf.is_empty(),
        "count": buf.len(),
        "text": buf.joined_text(),
        "chunks": chunks,
        "hint": hint,
        "ts": crate::pipeline::now_unix(),
    })
}

/// Publishes the buffer state to the overlay directory so `BufferDock` shows
/// or hides immediately. Spawns the overlay renderer when non-empty.
pub fn publish_overlay(ctx: &crate::pipeline::Ctx, buf: &Buffer) {
    let path = overlay_buffer_path(&ctx.paths.rundir);
    let hint = dock_hint(
        &ctx.c("DICTATE_HOTKEYS", crate::hotkey::DEFAULT_BINDINGS),
        &ctx.c("DICTATE_HOTKEYS_LAYER2", crate::hotkey::DEFAULT_LAYER2),
    );
    let payload = overlay_payload(buf, &hint);
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let _ = write_atomic(&path, &bytes);
    }
    if !buf.is_empty() && ctx.cfg.get("DICTATE_OSD_BACKEND").unwrap_or("gtk") != "feh" {
        crate::pipeline::spawn_renderer_if_needed(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(text: &str) -> Chunk {
        Chunk {
            text: text.to_string(),
            raw: text.to_string(),
            history_id: "2026-12-29_02-00-00-1-0".to_string(),
            audio_aligned: true,
            ts: 1700000000.0,
        }
    }

    #[test]
    fn append_pop_take_and_restore_roundtrip() {
        let state = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();

        assert!(load(state.path()).is_empty());
        let b = append(state.path(), run.path(), chunk("First part.")).unwrap();
        assert_eq!(b.len(), 1);
        let b = append(state.path(), run.path(), chunk("Second part.")).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b.joined_text(), "First part.\n\nSecond part.");
        assert_eq!(recent_texts(state.path(), 1), vec!["Second part."]);
        assert_eq!(
            recent_texts(state.path(), 2),
            vec!["First part.", "Second part."]
        );

        let (popped, rem) = pop(state.path(), run.path()).unwrap();
        assert_eq!(popped.unwrap().text, "Second part.");
        assert_eq!(rem.len(), 1);

        let taken = take_all(state.path(), run.path()).unwrap();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].text, "First part.");
        assert!(load(state.path()).is_empty());

        // Restore brings back the backup; if a new chunk was added meanwhile,
        // restored chunks precede it so nothing is lost.
        append(state.path(), run.path(), chunk("New chunk.")).unwrap();
        let restored = restore(state.path(), run.path()).unwrap().unwrap();
        assert_eq!(restored.joined_text(), "First part.\n\nNew chunk.");
        // Backup is consumed on restore.
        assert!(restore(state.path(), run.path()).unwrap().is_none());
    }

    #[test]
    fn buffering_flag_is_atomic_and_one_shot() {
        let run = tempfile::tempdir().unwrap();
        assert!(!is_buffering(run.path()));
        set_buffering(run.path()).unwrap();
        assert!(is_buffering(run.path()));
        assert!(take_buffering(run.path()));
        assert!(!is_buffering(run.path()));
        assert!(!take_buffering(run.path()));
    }

    #[test]
    fn dock_hint_reflects_configured_bindings() {
        let hint = dock_hint(
            "f19=talk alt+f19=buffer-paste f17=talk-buffer f15=buffer-paste f14=buffer-pop",
            "f16=buffer-clear",
        );
        assert_eq!(hint, "alt+caps/f15 paste · f14 undo · layer+f16 clear");
        assert_eq!(
            dock_hint("f19=talk", ""),
            "dictate buffer paste · pop · clear"
        );
    }
}
