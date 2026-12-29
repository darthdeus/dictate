//! Text delivery: clipboard management, XTest/xdotool paste chords, typing
//! fallback, smart paragraph/sentence endings, learning delivery provenance,
//! and the `paste-bench` microbenchmark.

use anyhow::Result;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::delivery::{self, DeliveryAction, InputMode, OwnerWorker, PasteEngine, ProcessClipboard};
use crate::pipeline::{append_log, release_marks, Ctx};
use crate::target::{self, Ending, Join, LockedTarget};
use crate::x11::X;

/// Delivery work started while the text is still being recognized.
#[derive(Default)]
pub struct DeliveryPrefetch {
    /// Tools engine: the probed backend and the clipboard to restore.
    tools: Option<std::thread::JoinHandle<(ProcessClipboard, String)>>,
    /// Native engine: our X connection and a `clipboard-owner` worker that
    /// has already read the clipboard to restore.
    x: Option<std::thread::JoinHandle<Result<X>>>,
    owner: Option<OwnerWorker>,
}

fn paste_engine(ctx: &Ctx) -> PasteEngine {
    PasteEngine::parse(&ctx.c("DICTATE_PASTE_ENGINE", "native"))
}

fn restore_mode(ctx: &Ctx) -> bool {
    ctx.c("DICTATE_CLIPBOARD", "restore") == "restore"
}

fn settle_secs(ctx: &Ctx) -> f64 {
    ctx.c("DICTATE_PASTE_SETTLE", "0.4").parse().unwrap_or(0.4)
}

fn dictate_exe() -> PathBuf {
    crate::paths::self_exe()
}

/// Starts what `deliver_with` needs before the text exists, so it runs
/// while whisper does: process spawns, X connections, and reading the
/// clipboard to restore.
pub(crate) fn prefetch_delivery(ctx: &Ctx) -> DeliveryPrefetch {
    if InputMode::parse(&ctx.c("DICTATE_INPUT", "auto")) == InputMode::Type {
        return DeliveryPrefetch::default();
    }
    match paste_engine(ctx) {
        PasteEngine::Native => DeliveryPrefetch {
            x: Some(std::thread::spawn(X::connect)),
            owner: OwnerWorker::spawn(&dictate_exe()).ok(),
            ..Default::default()
        },
        PasteEngine::Tools => {
            // Save the clipboard for restoring while whisper runs, not after
            // it (copyq answers in ~60 ms). A copy made in between is lost.
            let restore = restore_mode(ctx);
            DeliveryPrefetch {
                tools: Some(std::thread::spawn(move || {
                    let clip = ProcessClipboard::new();
                    clip.backend();
                    let prev = if restore { clip.get() } else { String::new() };
                    (clip, prev)
                })),
                ..Default::default()
            }
        }
    }
}

/// Metadata gathered while delivering, reused by `record_learning_delivery`
/// so we do not re-open X or re-scan `/proc` + `tmux` for the ending.
pub(crate) struct DeliveryOutcome {
    pub(crate) destination: Option<target::DraftTarget>,
    pub(crate) ending: Ending,
    pub(crate) x: Option<X>,
    /// Optional overlay card header override (e.g. `"Pasted · agy · repo"`
    /// for background target-locked delivery, or `"Copied (target closed)"`).
    pub(crate) status_label: Option<String>,
    /// True when the locked target closed and delivery fell back to clipboard.
    pub(crate) copied_fallback: bool,
}

// ---------------------------------------------------------------- delivery queue

const DELIVERY_LOCK_FILE: &str = "dictate-delivery.lock";
const DELIVERY_STATE_FILE: &str = "dictate-delivery.state";

static QUEUE_TMP_CTR: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct DeliveryQueueState {
    next_seq: u64,
    done_seq: u64,
    #[serde(default)]
    active: BTreeMap<u64, u32>,
}

impl DeliveryQueueState {
    /// Removes active entries strictly before `before_seq` whose owning process
    /// is no longer alive. Returns true if anything was pruned.
    fn prune_dead_before(&mut self, before_seq: u64) -> bool {
        let dead: Vec<u64> = self
            .active
            .range(..before_seq)
            .filter(|(_, &pid)| !pid_alive(pid))
            .map(|(&seq, _)| seq)
            .collect();
        if dead.is_empty() {
            return false;
        }
        for seq in dead {
            self.active.remove(&seq);
        }
        self.advance_done_seq();
        true
    }

    /// Advances `done_seq` across every completed sequence number that has no
    /// earlier still-active entry.
    fn advance_done_seq(&mut self) {
        match self.active.keys().next().copied() {
            Some(first_active) => {
                self.done_seq = self.done_seq.max(first_active.saturating_sub(1));
            }
            None => {
                self.done_seq = self.done_seq.max(self.next_seq);
            }
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some((_, rest)) = stat.rsplit_once(')') {
            if rest.split_whitespace().next() == Some("Z") {
                return false;
            }
        }
        return true;
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM (1) means the process exists under another user; ESRCH means gone.
        std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn open_delivery_lock(rundir: &Path) -> Option<std::fs::File> {
    let lock_path = rundir.join(DELIVERY_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn read_queue_state(rundir: &Path) -> DeliveryQueueState {
    let state_path = rundir.join(DELIVERY_STATE_FILE);
    std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_queue_state(rundir: &Path, state: &DeliveryQueueState) -> Result<()> {
    let state_path = rundir.join(DELIVERY_STATE_FILE);
    let n = QUEUE_TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let tmp = rundir.join(format!(".dictate-delivery.{}.{n}.tmp", std::process::id()));
    let json = serde_json::to_vec(state)?;
    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&json)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &state_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Ordered delivery ticket claimed at `cmd_stop` entry (before transcription)
/// so rapid-fire overlapping dictations always paste in speech order, even
/// when a shorter second dictation finishes transcribing before a longer first.
pub struct DeliveryTicket {
    rundir: PathBuf,
    seq: u64,
}

impl DeliveryTicket {
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Waits until all earlier tickets have completed or their owning processes
    /// have exited, or until `max_wait` elapses.
    pub fn wait_turn(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        loop {
            let ready = {
                let Some(_lock) = open_delivery_lock(&self.rundir) else {
                    return;
                };
                let mut state = read_queue_state(&self.rundir);
                let pruned = state.prune_dead_before(self.seq);
                if pruned {
                    let _ = write_queue_state(&self.rundir, &state);
                }
                state.done_seq.saturating_add(1) >= self.seq
                    || state.active.range(..self.seq).next().is_none()
            };
            if ready {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(10).min(deadline - now));
        }
    }
}

impl Drop for DeliveryTicket {
    fn drop(&mut self) {
        let Some(_lock) = open_delivery_lock(&self.rundir) else {
            return;
        };
        let mut state = read_queue_state(&self.rundir);
        state.active.remove(&self.seq);
        state.prune_dead_before(self.seq);
        state.advance_done_seq();
        if state.active.range(..self.seq).next().is_none() {
            state.done_seq = state.done_seq.max(self.seq);
        }
        let _ = write_queue_state(&self.rundir, &state);
    }
}

/// Claims the next monotonic delivery sequence number in `rundir`.
pub fn claim_delivery_ticket(rundir: &Path) -> Option<DeliveryTicket> {
    let _lock = open_delivery_lock(rundir)?;
    let mut state = read_queue_state(rundir);
    let seq = state.next_seq.saturating_add(1);
    state.next_seq = seq;
    state.active.insert(seq, std::process::id());
    state.prune_dead_before(seq);
    write_queue_state(rundir, &state).ok()?;
    Some(DeliveryTicket {
        rundir: rundir.to_path_buf(),
        seq,
    })
}

/// Owns the clipboard from here: reads previous contents first (bash order),
/// verifies ownership, sends one chord, restores in background.
pub fn deliver(ctx: &Ctx, text: &str) {
    let _ = deliver_with(ctx, text, None, false);
}

/// Flushes staged buffer chunks to the currently focused window or tmux pane
/// as separate paragraphs.
///
/// In `DICTATE_PARAGRAPH_APPS` (`claude|codex|agy`) running inside tmux, each
/// chunk is pasted synchronously via `tmux_paste_to_pane` separated by
/// `Ctrl+J Ctrl+J` so Claude Code never collapses multi-line paste into a
/// `[Pasted text]` placeholder and `dictate learn` records provenance per
/// chunk. Elsewhere, chunks are joined with `\n\n` and delivered in one paste.
pub(crate) fn deliver_buffer(ctx: &Ctx, chunks: &[crate::buffer::Chunk]) -> Result<()> {
    let non_empty: Vec<&crate::buffer::Chunk> = chunks
        .iter()
        .filter(|c| !c.text.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return Ok(());
    }
    let joined = non_empty
        .iter()
        .map(|c| c.text.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    if ctx.c("DICTATE_NOTYPE", "0") == "1" {
        ctx.clipboard().set(&joined)?;
        return Ok(());
    }
    let x = (!cfg!(test)).then(X::connect).and_then(Result::ok);
    let window_pid = x
        .as_ref()
        .and_then(X::active_window_pid)
        .or_else(|| (!cfg!(test)).then(|| ctx.xdotool().active_window_pid()).flatten());
    let tmux_pane_cmd = window_pid.and_then(target::active_tmux_pane_and_command);
    let paragraph_apps = ctx.c("DICTATE_PARAGRAPH_APPS", "claude|codex|agy");
    let is_para_app = tmux_pane_cmd.as_ref().is_some_and(|(_, cmd)| {
        target::plan(Some(cmd.as_str()), Join::Paragraph, &paragraph_apps) == Ending::Paragraph
    });
    if is_para_app {
        if let Some((pane, _)) = tmux_pane_cmd {
            let dest = window_pid.and_then(target::draft_target);
            let trailing = ctx.c("DICTATE_JOIN", "smart") != "off";
            for (i, chunk) in non_empty.iter().enumerate() {
                let send_para = i + 1 < non_empty.len() || trailing;
                target::tmux_paste_to_pane(&pane, chunk.text.trim(), send_para)?;
                if !chunk.history_id.is_empty() {
                    let entry = ctx.history.dir.join(&chunk.history_id);
                    if entry.is_dir() {
                        record_learning_delivery(
                            ctx,
                            &entry,
                            chunk.text.trim(),
                            dest.clone(),
                            if send_para { Ending::Paragraph } else { Ending::None },
                            x.as_ref(),
                            chunk.audio_aligned,
                        );
                    }
                }
            }
            return Ok(());
        }
    }
    let _ = deliver_with(ctx, &joined, None, false);
    Ok(())
}

/// `deliver` with the work `prefetch_delivery` started (`None`: do it now).
pub(crate) fn deliver_with(
    ctx: &Ctx,
    text: &str,
    prefetch: Option<DeliveryPrefetch>,
    need_destination: bool,
) -> DeliveryOutcome {
    deliver_targeted_inner(ctx, text, prefetch, need_destination, None, None)
}

/// Target-locked, queue-ordered delivery: waits for `ticket`'s turn before
/// touching the clipboard or target, then delivers either to the locked tmux
/// pane in the background (zero focus steal), by briefly activating and
/// restoring a non-tmux X11 window, or directly to the focused window.
pub(crate) fn deliver_targeted(
    ctx: &Ctx,
    text: &str,
    prefetch: Option<DeliveryPrefetch>,
    need_destination: bool,
    locked: Option<&LockedTarget>,
    ticket: Option<DeliveryTicket>,
) -> DeliveryOutcome {
    deliver_targeted_inner(ctx, text, prefetch, need_destination, locked, ticket)
}

fn deliver_targeted_inner(
    ctx: &Ctx,
    text: &str,
    prefetch: Option<DeliveryPrefetch>,
    need_destination: bool,
    locked: Option<&LockedTarget>,
    ticket: Option<DeliveryTicket>,
) -> DeliveryOutcome {
    if let Some(ref t) = ticket {
        t.wait_turn(Duration::from_secs(5));
    }
    let mode = InputMode::parse(&ctx.c("DICTATE_INPUT", "auto"));
    let mut p = prefetch.unwrap_or_default();

    if ctx.c("DICTATE_LOCK_TARGET", "1") == "1" {
        if let Some(target) = locked {
            let x_res = match p.x.take().map(|h| h.join()) {
                Some(Ok(Ok(x))) => Ok(x),
                _ => X::connect(),
            };
            if let Ok(x) = x_res {
                let cur_win = x.active_window_id();
                if let Some(pane) = target.tmux_pane.as_deref().filter(|s| !s.is_empty()) {
                    let cur_pane_cmd = if cur_win == Some(target.window_id) {
                        let cur_win_pid = target
                            .window_pid
                            .or_else(|| x.window_class_and_pid(target.window_id).1);
                        cur_win_pid.and_then(target::active_tmux_pane_and_command)
                    } else {
                        None
                    };
                    let moved_away = cur_pane_cmd
                        .as_ref()
                        .map(|(p, _)| p.as_str())
                        != Some(pane);
                    if moved_away {
                        let alive = target.tmux_pane_pid.is_some_and(|ppid| {
                            target::tmux_pane_alive(
                                pane,
                                ppid,
                                target.tmux_app_pid,
                                target.tmux_app_started.as_deref(),
                            )
                        });
                        if alive {
                            let ending = ending_for_command(ctx, target.tmux_app.as_deref());
                            let joined = ending.apply(text);
                            match target::tmux_paste_to_pane(
                                pane,
                                &joined,
                                ending == Ending::Paragraph,
                            ) {
                                Ok(()) => {
                                    let status_label = (!target.label.is_empty())
                                        .then(|| format!("Pasted \u{b7} {}", target.label));
                                    return DeliveryOutcome {
                                        destination: if need_destination {
                                            target.draft_target()
                                        } else {
                                            None
                                        },
                                        ending,
                                        x: Some(x),
                                        status_label,
                                        copied_fallback: false,
                                    };
                                }
                                Err(e) => {
                                    append_log(
                                        &ctx.log,
                                        &format!(
                                            "note: background tmux paste failed ({e:#}), copying to clipboard"
                                        ),
                                    );
                                    let _ = ctx.clipboard().set(text);
                                    return DeliveryOutcome {
                                        destination: None,
                                        ending: Ending::None,
                                        x: Some(x),
                                        status_label: Some("Copied (target pane closed)".into()),
                                        copied_fallback: true,
                                    };
                                }
                            }
                        } else {
                            let _ = ctx.clipboard().set(text);
                            return DeliveryOutcome {
                                destination: None,
                                ending: Ending::None,
                                x: Some(x),
                                status_label: Some("Copied (target pane closed)".into()),
                                copied_fallback: true,
                            };
                        }
                    }
                    // Focus did not move away: reuse X and the verified pane/command
                    // metadata to avoid a duplicate X11 + /proc + tmux roundtrip.
                    let cur_cmd = cur_pane_cmd.as_ref().map(|(_, c)| c.as_str());
                    let same_cmd = cur_cmd == target.tmux_app.as_deref();
                    let cached = CachedFocus {
                        window_class: target.window_class.clone(),
                        destination: if need_destination && same_cmd {
                            target.draft_target()
                        } else {
                            None
                        },
                        ending: ending_for_command(ctx, cur_cmd),
                    };
                    return deliver_to_focused(
                        ctx,
                        text,
                        mode,
                        Some(x),
                        p,
                        need_destination,
                        Some(cached),
                    );
                } else {
                    // Non-tmux X11 target.
                    let moved_away = cur_win != Some(target.window_id);
                    let cached = CachedFocus {
                        window_class: target.window_class.clone(),
                        destination: None,
                        ending: ending_for_command(ctx, None),
                    };
                    if moved_away {
                        if !x.window_exists(target.window_id) {
                            let _ = ctx.clipboard().set(text);
                            return DeliveryOutcome {
                                destination: None,
                                ending: Ending::None,
                                x: Some(x),
                                status_label: Some("Copied (target window closed)".into()),
                                copied_fallback: true,
                            };
                        }
                        let activated = x
                            .activate_window(target.window_id, Duration::from_millis(150))
                            .unwrap_or(false);
                        if !activated {
                            append_log(
                                &ctx.log,
                                "note: could not activate target window, copying to clipboard",
                            );
                            let _ = ctx.clipboard().set(text);
                            return DeliveryOutcome {
                                destination: None,
                                ending: Ending::None,
                                x: Some(x),
                                status_label: Some("Copied (target window closed)".into()),
                                copied_fallback: true,
                            };
                        }
                        let mut outcome = deliver_to_focused(
                            ctx,
                            text,
                            mode,
                            Some(x),
                            p,
                            need_destination,
                            Some(cached),
                        );
                        outcome.status_label = (!target.label.is_empty())
                            .then(|| format!("Pasted \u{b7} {}", target.label));
                        std::thread::sleep(Duration::from_millis(60));
                        if let Some(prev_win) = cur_win {
                            if let Some(ref x) = outcome.x {
                                let _ = x.activate_window(prev_win, Duration::from_millis(100));
                            } else if let Ok(x2) = X::connect() {
                                let _ = x2.activate_window(prev_win, Duration::from_millis(100));
                            }
                        }
                        return outcome;
                    }
                    // Focus did not move away: reuse X and cached non-tmux metadata.
                    return deliver_to_focused(
                        ctx,
                        text,
                        mode,
                        Some(x),
                        p,
                        need_destination,
                        Some(cached),
                    );
                }
            }
        }
    }

    let outcome = deliver_to_focused(ctx, text, mode, None, p, need_destination, None);
    drop(ticket);
    outcome
}

/// Focused-window metadata already verified by `deliver_targeted_inner`, so
/// `deliver_native` does not re-query X11, `/proc`, and `tmux list-clients`.
struct CachedFocus {
    window_class: String,
    destination: Option<target::DraftTarget>,
    ending: Ending,
}

fn deliver_to_focused(
    ctx: &Ctx,
    text: &str,
    mode: InputMode,
    mut existing_x: Option<X>,
    p: DeliveryPrefetch,
    need_destination: bool,
    mut cached: Option<CachedFocus>,
) -> DeliveryOutcome {
    if mode == InputMode::Type {
        let (destination, ending) = match cached.take() {
            Some(c) => (c.destination, c.ending),
            None => {
                let window_pid = existing_x
                    .as_ref()
                    .and_then(X::active_window_pid)
                    .or_else(|| ctx.xdotool().active_window_pid());
                resolve_target_and_ending(ctx, window_pid, need_destination)
            }
        };
        let _ = ctx.xdotool().type_text(&ending.apply(text), &ctx.c("DICTATE_TYPE_DELAY", "4"));
        send_ending(ctx, ending);
        return DeliveryOutcome {
            destination,
            ending,
            x: existing_x,
            status_label: None,
            copied_fallback: false,
        };
    }
    if paste_engine(ctx) == PasteEngine::Native {
        let x = match existing_x.take() {
            Some(x) => Ok(x),
            None => match p.x.map(|h| h.join()) {
                Some(Ok(Ok(x))) => Ok(x),
                _ => X::connect(),
            },
        };
        match x {
            Ok(x) => match deliver_native(ctx, text, mode, &x, p.owner, need_destination, cached.take()) {
                Ok((destination, ending)) => {
                    return DeliveryOutcome {
                        destination,
                        ending,
                        x: Some(x),
                        status_label: None,
                        copied_fallback: false,
                    };
                }
                Err(e) => {
                    append_log(
                        &ctx.log,
                        &format!("note: native paste unavailable ({e:#}), using copyq/xclip"),
                    );
                    let (destination, ending) = deliver_tools(
                        ctx,
                        text,
                        mode,
                        p.tools.and_then(|h| h.join().ok()),
                        need_destination,
                    );
                    return DeliveryOutcome {
                        destination,
                        ending,
                        x: Some(x),
                        status_label: None,
                        copied_fallback: false,
                    };
                }
            },
            Err(e) => append_log(
                &ctx.log,
                &format!("note: native paste unavailable ({e:#}), using copyq/xclip"),
            ),
        }
    }
    let (destination, ending) = deliver_tools(
        ctx,
        text,
        mode,
        p.tools.and_then(|h| h.join().ok()),
        need_destination,
    );
    DeliveryOutcome {
        destination,
        ending,
        x: existing_x,
        status_label: None,
        copied_fallback: false,
    }
}

fn paste_key_delay(ctx: &Ctx) -> std::time::Duration {
    let ms = delivery::paste_delay_ms(&ctx.c("DICTATE_PASTE_KEY_DELAY", "0.012")).max(0) as u64;
    std::time::Duration::from_millis(ms)
}

/// What follows the dictation given the focused tmux pane's command (if any).
fn ending_for_command(ctx: &Ctx, command: Option<&str>) -> Ending {
    if ctx.c("DICTATE_JOIN", "smart") == "off" {
        return Ending::None;
    }
    target::plan(
        command,
        ctx.join.get(),
        &ctx.c("DICTATE_PARAGRAPH_APPS", "claude|codex|agy"),
    )
}

/// What follows the dictation in the focused window (`target`).
fn ending_for(ctx: &Ctx, window_pid: Option<u32>) -> Ending {
    if ctx.c("DICTATE_JOIN", "smart") == "off" {
        return Ending::None;
    }
    if ctx.join.get() == Join::Sentence {
        return Ending::Sentence;
    }
    let command = window_pid.and_then(target::tmux_command);
    ending_for_command(ctx, command.as_deref())
}

/// Resolves the learning `DraftTarget` (when requested) and `Ending` from one
/// `window_pid`, reusing `DraftTarget::app` as the tmux command so `/proc` and
/// `tmux` are not queried twice before delivery.
fn resolve_target_and_ending(
    ctx: &Ctx,
    window_pid: Option<u32>,
    need_destination: bool,
) -> (Option<target::DraftTarget>, Ending) {
    let destination = if need_destination {
        window_pid.and_then(target::draft_target)
    } else {
        None
    };
    let ending = match &destination {
        Some(dest) => ending_for_command(ctx, Some(&dest.app)),
        None => ending_for(ctx, window_pid),
    };
    (destination, ending)
}

pub(crate) fn record_learning_delivery(
    ctx: &Ctx,
    entry: &Path,
    text: &str,
    destination: Option<target::DraftTarget>,
    ending: Ending,
    x: Option<&X>,
    audio_aligned: bool,
) {
    let Some(destination) = destination.filter(|t| {
        let current = match x {
            Some(x) => x.active_window_pid().and_then(target::draft_target),
            None => crate::learn::focused_target().ok(),
        };
        current.as_ref() == Some(t)
            || (ctx.c("DICTATE_LOCK_TARGET", "1") == "1"
                && target::tmux_pane_alive(
                    &t.pane,
                    t.pane_pid,
                    Some(t.app_pid),
                    Some(&t.app_started),
                ))
    }) else {
        return;
    };
    let delivered = match ending {
        Ending::Paragraph => format!("{text}\n\n"),
        ending => ending.apply(text),
    };
    if let Err(err) =
        crate::learn::record_delivery(ctx, entry, &delivered, destination, audio_aligned)
    {
        append_log(
            &ctx.log,
            &format!("note: correction provenance unavailable: {err:#}"),
        );
    }
}

fn send_paste_native(ctx: &Ctx, x: &X, chord: &str) {
    if let Err(e) = x.send_keys(&[chord], paste_key_delay(ctx)) {
        append_log(&ctx.log, &format!("note: native XTest paste failed ({e:#}), using xdotool"));
        let _ = ctx.xdotool().send_paste(
            chord,
            &ctx.c("DICTATE_PASTE_KEY_DELAY", "0.012"),
            ctx.timing_tsv(),
        );
    } else {
        ctx.mark("paste_shortcut_sent");
    }
}

/// The keys an ending sends after the text (`Ending::apply` adds the rest).
fn send_ending(ctx: &Ctx, ending: Ending) {
    if ending == Ending::Paragraph {
        let _ = ctx.xdotool().key(&["ctrl+j", "ctrl+j"], &ctx.c("DICTATE_PASTE_KEY_DELAY", "0.012"));
    }
}

fn send_ending_native(ctx: &Ctx, x: &X, ending: Ending) {
    if ending == Ending::Paragraph {
        if let Err(e) = x.send_keys(&["ctrl+j", "ctrl+j"], paste_key_delay(ctx)) {
            append_log(&ctx.log, &format!("note: native XTest ending failed ({e:#}), using xdotool"));
            send_ending(ctx, ending);
        }
    }
}

/// The native engine. `Err` only before anything reached the window, so
/// the caller can fall back to the tools engine.
fn deliver_native(
    ctx: &Ctx,
    text: &str,
    mode: InputMode,
    x: &X,
    owner: Option<OwnerWorker>,
    need_destination: bool,
    cached: Option<CachedFocus>,
) -> Result<(Option<target::DraftTarget>, Ending)> {
    let (cls, destination, ending) = match cached {
        Some(c) => {
            ctx.mark("window_class_read");
            (c.window_class, c.destination, c.ending)
        }
        None => {
            let (cls, window_pid) = x.active_window_class_and_pid();
            ctx.mark("window_class_read");
            let (destination, ending) = resolve_target_and_ending(ctx, window_pid, need_destination);
            (cls, destination, ending)
        }
    };
    let joined = ending.apply(text);
    let text = joined.as_str();
    let chord = match delivery::select_action(mode, &cls, &ctx.c("DICTATE_TERMINALS", delivery::DEFAULT_TERMINALS)) {
        DeliveryAction::Type => {
            let _ = ctx.xdotool().type_text(text, &ctx.c("DICTATE_TYPE_DELAY", "4"));
            send_ending_native(ctx, x, ending);
            return Ok((destination, ending));
        }
        DeliveryAction::Paste { chord } => chord,
    };
    let mut owner = match owner {
        Some(o) => o,
        None => OwnerWorker::spawn(&dictate_exe())?,
    };
    ctx.mark("clipboard_backend_selected");
    // The worker re-reads the clipboard to restore, takes it, and answers
    // once the X server lists it as the owner.
    owner.offer(text, restore_mode(ctx), settle_secs(ctx), std::time::Duration::from_secs(1))?;
    ctx.mark("clipboard_set");
    // Never paste what was there before: read it back through the server.
    if x.read_clipboard(std::time::Duration::from_millis(200)).ok().flatten().as_deref() != Some(text) {
        append_log(&ctx.log, "note: clipboard not ready, typing instead");
        // The worker still restores the previous clipboard when it settles.
        owner.pasted();
        let _ = ctx.xdotool().type_text(text, &ctx.c("DICTATE_TYPE_DELAY", "4"));
        send_ending_native(ctx, x, ending);
        return Ok((destination, ending));
    }
    ctx.mark("clipboard_verified");
    send_paste_native(ctx, x, chord);
    send_ending_native(ctx, x, ending);
    owner.pasted();
    Ok((destination, ending))
}

/// The tools engine (`DICTATE_PASTE_ENGINE=tools`, and the fallback):
/// copyq or xclip and xdotool processes for every step.
fn deliver_tools(
    ctx: &Ctx,
    text: &str,
    mode: InputMode,
    saved: Option<(ProcessClipboard, String)>,
    need_destination: bool,
) -> (Option<target::DraftTarget>, Ending) {
    let cls = ctx.xdotool().active_window_class();
    ctx.mark("window_class_read");
    let window_pid = ctx.xdotool().active_window_pid();
    let (destination, ending) = resolve_target_and_ending(ctx, window_pid, need_destination);
    let joined = ending.apply(text);
    let text = joined.as_str();
    match delivery::select_action(mode, &cls, &ctx.c("DICTATE_TERMINALS", delivery::DEFAULT_TERMINALS)) {
        DeliveryAction::Type => {
            let _ = ctx.xdotool().type_text(text, &ctx.c("DICTATE_TYPE_DELAY", "4"));
            send_ending(ctx, ending);
        }
        DeliveryAction::Paste { chord } => {
            let (clip, saved_clipboard) = match saved {
                Some((clip, prev)) => (clip, Some(prev)),
                None => (ctx.clipboard(), None),
            };
            clip.backend();
            ctx.mark("clipboard_backend_selected");
            let prev = if restore_mode(ctx) {
                saved_clipboard.unwrap_or_else(|| clip.get())
            } else {
                String::new()
            };
            ctx.mark("clipboard_saved");
            if clip.set(text).is_err() {
                let _ = ctx.xdotool().type_text(text, &ctx.c("DICTATE_TYPE_DELAY", "4"));
                send_ending(ctx, ending);
                return (destination, ending);
            }
            ctx.mark("clipboard_set");
            if !delivery::wait_clipboard(|| clip.get(), text, 10) {
                append_log(&ctx.log, "note: clipboard not ready, typing instead");
                let _ = ctx.xdotool().type_text(text, &ctx.c("DICTATE_TYPE_DELAY", "4"));
                send_ending(ctx, ending);
                return (destination, ending);
            }
            ctx.mark("clipboard_verified");
            let _ = ctx.xdotool().send_paste(chord, &ctx.c("DICTATE_PASTE_KEY_DELAY", "0.012"), ctx.timing_tsv());
            send_ending(ctx, ending);
            if restore_mode(ctx) && !prev.is_empty() {
                // Detached re-execution outlives `stop` (bash background
                // subshell); a thread here would die with the process before
                // the settle delay elapsed and never restore.
                if delivery::schedule_detached_restore(
                    &ctx.paths.datadir, &dictate_exe(), &clip, text, &prev, settle_secs(ctx),
                ).is_err() {
                    append_log(&ctx.log, "note: clipboard restore unavailable, keeping dictation text");
                }
            }
        }
    }
    (destination, ending)
}

/// Hidden `dictate paste-bench`: `runs` deliveries of `text` (numbered) to
/// the focused window, timed like `stop` times them, one TSV row of
/// milliseconds per run. It changes the clipboard and sends keys: run it on
/// an isolated X server (`DISPLAY=:77`), never on the desktop in use.
pub fn cmd_paste_bench(ctx: &Ctx, text: &str, runs: usize, work_ms: u64, gap_ms: u64) -> Result<()> {
    const STEPS: [&str; 7] = ["window_class_read", "clipboard_backend_selected", "clipboard_saved",
        "clipboard_set", "clipboard_verified", "paste_shortcut_sent", "delivery_returned"];
    println!("run\t{}\ttotal", STEPS.join("\t"));
    ctx.timing_active.set(true);
    for run in 0..runs {
        let _ = std::fs::write(&ctx.paths.release_timing, "event\ttimestamp\n");
        let prefetch = prefetch_delivery(ctx);
        // Stands in for recognition, which the prefetch overlaps.
        std::thread::sleep(std::time::Duration::from_millis(work_ms));
        ctx.mark("text_ready");
        let _ = deliver_with(ctx, &format!("{text} {run}"), Some(prefetch), false);
        ctx.mark("delivery_returned");
        let marks = release_marks(ctx);
        let at = |e: &str| marks.iter().find(|(n, _)| n == e).map(|(_, t)| *t);
        let t0 = at("text_ready").unwrap_or(0.0);
        let mut prev = t0;
        let mut row = vec![run.to_string()];
        for step in STEPS {
            match at(step) {
                Some(t) => {
                    row.push(format!("{:.1}", (t - prev) * 1000.0));
                    prev = t;
                }
                None => row.push("-".into()),
            }
        }
        row.push(format!("{:.1}", (prev - t0) * 1000.0));
        println!("{}", row.join("\t"));
        std::thread::sleep(std::time::Duration::from_millis(gap_ms));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn delivery_tickets_enforce_strict_order_on_out_of_order_completion() {
        let tmp = tempfile::tempdir().unwrap();
        let rundir = tmp.path();

        let t1 = claim_delivery_ticket(rundir).unwrap();
        let t2 = claim_delivery_ticket(rundir).unwrap();
        let t3 = claim_delivery_ticket(rundir).unwrap();
        assert_eq!((t1.seq(), t2.seq(), t3.seq()), (1, 2, 3));

        let order = Arc::new(Mutex::new(Vec::new()));
        let o1 = Arc::clone(&order);
        let o2 = Arc::clone(&order);
        let o3 = Arc::clone(&order);

        // Ticket 3 finishes first, ticket 2 second, ticket 1 last.
        let h3 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            t3.wait_turn(Duration::from_secs(5));
            o3.lock().unwrap().push(3u64);
            drop(t3);
        });
        let h2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            t2.wait_turn(Duration::from_secs(5));
            o2.lock().unwrap().push(2u64);
            drop(t2);
        });
        let h1 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            t1.wait_turn(Duration::from_secs(5));
            o1.lock().unwrap().push(1u64);
            drop(t1);
        });

        h1.join().unwrap();
        h2.join().unwrap();
        h3.join().unwrap();

        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn delivery_ticket_early_drop_does_not_stall_or_reorder_live_earlier_ticket() {
        let tmp = tempfile::tempdir().unwrap();
        let rundir = tmp.path();

        let t1 = claim_delivery_ticket(rundir).unwrap();
        let t2 = claim_delivery_ticket(rundir).unwrap();
        let t3 = claim_delivery_ticket(rundir).unwrap();

        // Ticket 2 aborts early (e.g. empty transcription or panic).
        drop(t2);

        let order = Arc::new(Mutex::new(Vec::new()));
        let o1 = Arc::clone(&order);
        let o3 = Arc::clone(&order);

        let h3 = std::thread::spawn(move || {
            t3.wait_turn(Duration::from_secs(5));
            o3.lock().unwrap().push(3u64);
            drop(t3);
        });
        let h1 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            t1.wait_turn(Duration::from_secs(5));
            o1.lock().unwrap().push(1u64);
            drop(t1);
        });

        h1.join().unwrap();
        h3.join().unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 3]);
    }

    #[test]
    fn delivery_ticket_recovers_immediately_from_dead_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let rundir = tmp.path();

        // Spawn and reap a trivial child so we have a guaranteed-dead PID.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        assert!(!pid_alive(dead_pid));

        let mut active = BTreeMap::new();
        active.insert(1, dead_pid);
        let stale = DeliveryQueueState {
            next_seq: 1,
            done_seq: 0,
            active,
        };
        write_queue_state(rundir, &stale).unwrap();

        let t2 = claim_delivery_ticket(rundir).unwrap();
        assert_eq!(t2.seq(), 2);

        let start = Instant::now();
        t2.wait_turn(Duration::from_secs(5));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "dead PID stalled wait_turn for {:?}",
            start.elapsed()
        );
        drop(t2);

        let final_state = read_queue_state(rundir);
        assert_eq!(final_state.done_seq, 2);
        assert!(final_state.active.is_empty());
    }
}
