//! Command orchestration: faithful port of `start/stop/toggle/demo/doctor/
//! level/meter/serve/scan/bench/retry` in `bin/dictate`.
//!
//! Each heavy step delegates to a focused module (config/paths/state/audio/
//! transcribe/delivery/overlay/history/text/timings); this module only
//! sequences them in bash order, preserving these semantics:
//! - `start` is idempotent (autorepeat) via atomic pidfile claim.
//! - `stop` without pidfile still sweeps strays and salvages audio.
//! - history is written *before* transcription/delivery so crashes recover.
//! - overlay notifications never fail the pipeline (`notify` returns `()`).
//! - clipboard restore is best-effort background with still-holds-text guard.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::audio::{AudioBackend, ProcessAudio, RawFormat};
use crate::config::Config;
use crate::correct::Corrector;
use crate::daemon;
use crate::deliver::{
    claim_delivery_ticket, deliver_targeted, deliver_with, prefetch_delivery,
    record_learning_delivery, DeliveryTicket,
};
use crate::delivery::{ProcessClipboard, Xdotool};
use crate::x11::X;
use crate::target::{self, Join};
use crate::history::HistoryStore;
use crate::overlay::{map_notify, JsonFileOverlay, OverlayBackend, OverlayMessage};
use crate::paths::Paths;
use crate::state::{self, Claim, RecordingState};
use crate::text;
use crate::transcribe::{self, Engine, ParakeetConfig, WhisperConfig};
use crate::wav;

pub use crate::deliver::{cmd_paste_bench, deliver, DeliveryPrefetch};
pub use crate::diag::{
    cmd_bench, cmd_demo, cmd_doctor, cmd_level, cmd_meter, cmd_replay, cmd_scan, cmd_segbench,
    cmd_serve, level_verdict,
};

/// Everything a command needs, built once in `main`.
pub struct Ctx {
    pub cfg: Config,
    pub paths: Paths,
    pub state: RecordingState,
    pub history: HistoryStore,
    pub overlay_path: PathBuf,
    pub log: PathBuf,
    pub command_started: f64,
    /// Release-timing TSV is written only inside `stop` (bash
    /// `RELEASE_TIMING_ACTIVE`); `retry`/`deliver` otherwise stay silent.
    pub timing_active: std::cell::Cell<bool>,
    /// Set by an incremental `stop`: the daemon's pause segments used and
    /// the seconds of audio after them recognized at stop (0: none).
    pub tail: std::cell::Cell<Option<(usize, f64)>>,
    /// Set when `openai-live` produced the final transcript: commit -> completed wait in ms.
    pub live_ms: std::cell::Cell<Option<f64>>,
    /// Who corrected the pasted text (`groq`, `cerebras`), or
    /// `failed`; `None` when correction is off.
    pub corrected_by: std::cell::RefCell<Option<String>>,
    /// When this dictation's correction failed: the run of failures it is part of.
    pub correct_failures: std::cell::RefCell<Option<crate::correct::FailureStreak>>,
    /// What follows a dictation (`target`); `stop --sentence` sets
    /// `Sentence`.
    pub join: std::cell::Cell<Join>,
    /// Cached per-repo glossary terms from the locked or focused tmux pane's `.dictate-terms`.
    repo_terms: std::cell::OnceCell<Vec<String>>,
    /// Working directory from the locked target pane (if captured on press), so
    /// `.dictate-terms` still loads from the original repo even if focus moves.
    locked_pane_path: std::cell::RefCell<Option<PathBuf>>,
    /// The locked target's tmux pane, whose visible text `screen_terms` reads.
    locked_pane: std::cell::RefCell<Option<String>>,
    screen_terms: std::cell::OnceCell<Vec<String>>,
    /// Recent dictations to the current target for disambiguating names/terms
    /// in the corrector (`DICTATE_CORRECT_CONTEXT=1`).
    recent_context: std::cell::RefCell<Vec<String>>,
}

impl Ctx {
    /// From the environment and the config file.
    pub fn from_env() -> Result<Self> {
        let env = crate::config::Env::from_process();
        let cfg = crate::config::load_from_env(&env)?;
        let paths = Paths::resolve(&cfg.as_env(&env))?;
        // A history dir that cannot be created degrades history to disabled
        // (bash `HISTORY_READY=0`); dictation itself must still work.
        let history_ready = paths.ensure_private_dirs()?;
        Self::new(cfg, paths, history_ready)
    }

    pub fn new(cfg: Config, paths: Paths, history_ready: bool) -> Result<Self> {
        // `ensure_private_dirs` reports whether history storage is usable;
        // a mkdir failure degrades to disabled (bash `HISTORY_READY=0`),
        // never to aborting the dictation.
        let history = HistoryStore::new(
            paths.history_dir.clone(),
            paths.history_enabled && history_ready,
            cfg.get("DICTATE_HISTORY_DAYS").unwrap_or("30").parse().unwrap_or(30),
            cfg.get("DICTATE_HISTORY_MAX").unwrap_or("200").parse().unwrap_or(200),
        )?;
        Ok(Self {
            state: RecordingState {
                pidfile: paths.pidfile.clone(),
                startfile: paths.startfile.clone(),
                modefile: paths.modefile.clone(),
            },
            overlay_path: overlay_state_path(&paths.rundir),
            log: paths.log.clone(),
            cfg,
            paths,
            history,
            command_started: now_unix(),
            timing_active: std::cell::Cell::new(false),
            tail: std::cell::Cell::new(None),
            live_ms: std::cell::Cell::new(None),
            corrected_by: std::cell::RefCell::new(None),
            correct_failures: std::cell::RefCell::new(None),
            join: std::cell::Cell::new(Join::Paragraph),
            repo_terms: std::cell::OnceCell::new(),
            locked_pane_path: std::cell::RefCell::new(None),
            locked_pane: std::cell::RefCell::new(None),
            screen_terms: std::cell::OnceCell::new(),
            recent_context: std::cell::RefCell::new(Vec::new()),
        })
    }

    /// Bash `release_mark`: appends `event<TAB>timestamp`, but only while
    /// this process is a `stop` with an active TSV.
    pub fn mark(&self, event: &str) {
        if self.timing_active.get() {
            release_mark(&self.paths, event);
        }
    }

    pub fn mark_at(&self, event: &str, ts: f64) {
        if self.timing_active.get() {
            release_mark_at(&self.paths, event, ts);
        }
    }

    /// TSV path for stages owned by other modules (paste shortcut).
    /// `None` outside `stop`, where no TSV is active.
    pub fn timing_tsv(&self) -> Option<&Path> {
        self.timing_active.get().then_some(self.paths.release_timing.as_path())
    }

    pub(crate) fn c(&self, key: &str, default: &str) -> String {
        self.cfg.get_or(key, default)
    }
    pub(crate) fn mic(&self) -> String {
        self.c("DICTATE_MIC", "auto")
    }
    pub(crate) fn pulse_mic(&self) -> String {
        let m = self.mic();
        if m == "auto" { "@DEFAULT_SOURCE@".into() } else { m }
    }
    pub(crate) fn engine(&self) -> Engine {
        Engine::parse(&self.c("DICTATE_ENGINE", "whisper"))
    }
    pub(crate) fn channels(&self) -> u32 {
        self.c("DICTATE_CHANNELS", "1").parse().unwrap_or(1).max(1)
    }
    pub(crate) fn chan(&self) -> u32 {
        self.c("DICTATE_CHAN", "0").parse().unwrap_or(0)
    }
    pub(crate) fn max_secs(&self) -> u64 {
        self.c("DICTATE_MAX_SECS", "300").parse().unwrap_or(300)
    }
    pub(crate) fn model(&self) -> String {
        self.c("DICTATE_MODEL", &default_model_file("ggml-large-v3-turbo.bin"))
    }
    pub(crate) fn parakeet_model(&self) -> String {
        self.c("DICTATE_PARAKEET_MODEL", &default_model_file("ggml-parakeet-tdt-0.6b-v3-f16.bin"))
    }
    pub(crate) fn vad_model(&self) -> String {
        self.c("DICTATE_VAD_MODEL", &default_model_file("ggml-silero-v5.1.2.bin"))
    }
    /// Glossary for restyle and correction. Separate from the whisper
    /// prompt, which reads best as an example sentence. Merges optional
    /// per-repo `.dictate-terms` from the focused tmux pane when enabled.
    pub fn terms(&self) -> String {
        let base = self
            .cfg
            .get("DICTATE_TERMS")
            .map(str::to_string)
            .unwrap_or_else(|| self.c("DICTATE_PROMPT", ""));
        if self.c("DICTATE_REPO_TERMS", "1") != "1" {
            return base;
        }
        let extra = self.repo_terms.get_or_init(|| {
            if cfg!(test) {
                return Vec::new();
            }
            if let Some(dir) = self.locked_pane_path.borrow().as_deref() {
                return target::load_repo_terms(dir);
            }
            X::connect()
                .ok()
                .and_then(|x| x.active_window_pid())
                .and_then(target::tmux_pane_path)
                .map(|dir| target::load_repo_terms(&dir))
                .unwrap_or_default()
        });
        target::merge_terms(&base, extra)
    }
    /// Names visible in the target tmux pane (`DICTATE_SCREEN_TERMS=1`), for
    /// the cloud recognizer and the corrector. Kept out of `terms`: restyle
    /// would capitalise ordinary words that happen to be names on screen.
    pub(crate) fn screen_terms(&self) -> &[String] {
        self.screen_terms.get_or_init(|| {
            if cfg!(test) || self.c("DICTATE_SCREEN_TERMS", "0") != "1" {
                return Vec::new();
            }
            let locked = self.locked_pane.borrow().clone().map(|p| (p, self.locked_pane_path.borrow().clone()));
            let Some((pane, dir)) = locked.or_else(|| {
                let pid = X::connect().ok()?.active_window_pid()?;
                Some((target::active_tmux_pane(pid)?, target::tmux_pane_path(pid)))
            }) else {
                return Vec::new();
            };
            target::screen_terms(&pane, dir.as_deref())
        })
    }
    /// The corrector's context: names on screen, then recent dictations.
    fn correction_context(&self) -> Vec<String> {
        let names = self.screen_terms();
        let on_screen = (!names.is_empty()).then(|| format!("Names on screen: {}", names.join(", ")));
        on_screen.into_iter().chain(self.recent_context.borrow().iter().cloned()).collect()
    }
    /// What produces the final text, shown on the overlay.
    pub fn state_dir(&self) -> PathBuf {
        self.log.parent().map(Path::to_path_buf).unwrap_or_default()
    }
    pub(crate) fn stream_model(&self) -> String {
        self.cfg.get("DICTATE_STREAM_MODEL").map(str::to_string).unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            format!("{home}/.local/share/transcribe/nemotron-speech-streaming-en-0.6b-Q8_0.gguf")
        })
    }
    pub(crate) fn final_model(&self) -> String {
        self.cfg.get("DICTATE_FINAL_MODEL").map(str::to_string).unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            format!("{home}/.local/share/transcribe/cohere-transcribe-2.0-Q8_0.gguf")
        })
    }
    /// Whether the resident offline model is needed: as the final recognizer,
    /// or, when `DICTATE_FINAL_MODEL` is set, as the ElevenLabs fallback.
    pub(crate) fn uses_final_model(&self) -> bool {
        match self.c("DICTATE_FINAL", "whisper").as_str() {
            "transcribe" => true,
            "elevenlabs" | "openai-live" => {
                self.cfg.get("DICTATE_FINAL_MODEL").is_some_and(|m| !m.is_empty())
            }
            _ => false,
        }
    }
    pub(crate) fn final_style(&self) -> String {
        self.c("DICTATE_FINAL_STYLE", "clean")
    }
    pub(crate) fn final_label(&self) -> String {
        let mut label = match self.c("DICTATE_FINAL", "whisper").as_str() {
            "elevenlabs" => format!(
                "Rust \u{b7} final: elevenlabs {}",
                self.c("DICTATE_ELEVENLABS_MODEL", crate::elevenlabs::DEFAULT_MODEL)
            ),
            "openai-live" => format!(
                "Rust \u{b7} final: openai {}",
                self.c("DICTATE_OPENAI_MODEL", crate::openai_live::DEFAULT_MODEL)
            ),
            "transcribe" => {
                let stem = Path::new(&self.final_model())
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("Rust \u{b7} final: {stem}")
            }
            _ => {
                let whisper = Path::new(&self.model())
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("Rust \u{b7} final: whisper {}", whisper.trim_start_matches("ggml-"))
            }
        };
        if self.c("DICTATE_CORRECT", "0") == "1" {
            let model = self.c("DICTATE_CORRECT_MODEL", crate::correct::DEFAULT_MODEL);
            label += &format!(" + {}", model.rsplit('/').next().unwrap_or(&model));
        }
        label
    }
    /// `DICTATE_SEGMENT_MIN_MS` in samples (see `segment::MIN_SEGMENT_MS`).
    /// ElevenLabs is billed per second sent and takes no text context, so
    /// with it every pause cut is kept by default and each second is sent once.
    pub(crate) fn min_segment(&self) -> usize {
        let default = if self.c("DICTATE_FINAL", "whisper") == "elevenlabs" { "0" } else { crate::segment::MIN_SEGMENT_MS };
        self.c("DICTATE_SEGMENT_MIN_MS", default).parse::<usize>().unwrap_or(default.parse().unwrap()) * wav::RATE as usize / 1000
    }
    pub(crate) fn server(&self) -> String {
        // Explicit empty forces CLI; unset means default URL.
        self.cfg.get("DICTATE_SERVER").unwrap_or("http://127.0.0.1:8127").to_string()
    }
    pub(crate) fn audio(&self) -> ProcessAudio {
        ProcessAudio {
            pw_record_bin: "pw-record".into(),
            dictate_pw: self.c("DICTATE_PW", "1"),
            ffmpeg_bin: "ffmpeg".into(),
            timeout_bin: "timeout".into(),
            pulse_mic: self.pulse_mic(),
        }
    }
    pub(crate) fn xdotool(&self) -> Xdotool {
        Xdotool { bin: "xdotool".into() }
    }
    pub(crate) fn clipboard(&self) -> ProcessClipboard {
        ProcessClipboard::new()
    }
}

pub fn now_unix() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Default model locations (bash `MODEL`/`PARAKEET_MODEL`/`VAD_MODEL`
/// defaults, shared by stop/doctor/bench so all three agree).
fn default_model_file(name: &str) -> String {
    format!("{}/.local/share/whisper/{name}", std::env::var("HOME").unwrap_or_default())
}

pub(crate) fn uid_string() -> String {
    if let Some(uid) = std::env::var("UID").ok().filter(|s| !s.is_empty()) {
        return uid;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return meta.uid().to_string();
        }
    }
    "0".into()
}

pub(crate) fn overlay_state_path(rundir: &Path) -> PathBuf {
    rundir.join(format!("dictate-overlay-{}", uid_string())).join("state.json")
}

pub(crate) fn append_log(log: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{line}");
    }
}

// ---------------------------------------------------------------- notify

/// Never-failing overlay/dashboard notification (bash `notify` returns 0).
/// Writes state.json atomically and spawns the singleton renderer detached.
///
/// GTK only: `DICTATE_OSD_BACKEND=feh` is honored by `bin/dictate` alone
/// (see README port notes). Under `feh` the state.json is still published
/// for protocol compatibility, but no GTK renderer is spawned.
pub fn notify(ctx: &Ctx, title: &str, body: &str, timeout_ms: u64) {
    show(ctx, title, body, timeout_ms);
}

/// A failure the user must see: on the overlay, or as a desktop notification
/// when the overlay cannot start.
pub fn alert(ctx: &Ctx, title: &str, body: &str) {
    append_log(&ctx.log, &format!("{} {title}: {body}", crate::history::local_iso_now()));
    if !show(ctx, title, body, 6000) {
        desktop_notify(title, body);
    }
}

/// `alert` for callers without a context, also when the config is unreadable.
pub fn alert_from_env(title: &str, body: &str) {
    let ctx = Ctx::from_env().or_else(|_| {
        let cfg = Config::default();
        let paths = Paths::resolve(&cfg.as_env(&crate::config::Env::from_process()))?;
        Ctx::new(cfg, paths, false)
    });
    match ctx {
        Ok(ctx) => alert(&ctx, title, body),
        Err(_) => desktop_notify(title, body),
    }
}

fn desktop_notify(title: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["-u", "critical", "-a", "dictate", "--", title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Publishes a notice to the overlay; false when it could not be shown.
fn show(ctx: &Ctx, title: &str, body: &str, timeout_ms: u64) -> bool {
    let (phase, label, text) = map_notify(title, body);
    let msg = OverlayMessage {
        phase,
        label,
        text,
        buffering: phase == crate::overlay::Phase::Recording
            && crate::buffer::is_buffering(&ctx.paths.rundir),
        tentative: String::new(),
        stats: String::new(),
        raw: String::new(),
        engine: match phase {
            crate::overlay::Phase::Recording => "Rust \u{b7} live: whisper snapshots".to_string(),
            crate::overlay::Phase::Captured => "Saved locally · click to dismiss".to_string(),
            _ => ctx.final_label(),
        },
        audio: ctx.paths.raw.display().to_string(),
        channels: ctx.channels(),
        channel: ctx.chan(),
        duration: timeout_ms as f64 / 1000.0,
        expires: now_unix() + timeout_ms as f64 / 1000.0,
    };
    let writer = JsonFileOverlay { state_path: ctx.overlay_path.clone() };
    if writer.show(&msg).is_err() {
        return false;
    }
    if ctx.cfg.get("DICTATE_OSD_BACKEND").unwrap_or("gtk") == "feh" {
        return true;
    }
    spawn_renderer(ctx)
}

pub(crate) fn renderer_binary() -> String {
    if let Ok(b) = std::env::var("DICTATE_OVERLAY_BIN") {
        if !b.is_empty() {
            return b;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Cargo layout: <root>/target/debug/dictate -> <root>/bin/dictate-overlay
            for cand in [
                dir.join("dictate-overlay"),
                dir.join("../../bin/dictate-overlay"),
            ] {
                if cand.is_file() {
                    return cand.display().to_string();
                }
            }
        }
    }
    "dictate-overlay".into()
}

pub(crate) fn spawn_renderer_if_needed(ctx: &Ctx) {
    let _ = spawn_renderer(ctx);
}

/// False when the renderer could not be launched.
fn spawn_renderer(ctx: &Ctx) -> bool {
    let logfile = std::fs::OpenOptions::new().create(true).append(true).open(&ctx.log).ok();
    let null = std::fs::OpenOptions::new().read(true).open("/dev/null").ok();
    let mut cmd = std::process::Command::new(renderer_binary());
    cmd.envs(ctx.cfg.osd_vars());
    if let Some(n) = null {
        cmd.stdin(n);
    } else {
        cmd.stdin(std::process::Stdio::null());
    }
    // An fd that cannot be cloned is not worth failing (or panicking) a
    // notification over: fall back to a null output.
    match logfile.and_then(|f| Some((f.try_clone().ok()?, f))) {
        Some((out, err)) => cmd.stdout(out).stderr(err),
        None => cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()),
    };
    match cmd.spawn() {
        Ok(mut child) => {
            // The daemon outlives its renderers: leave no zombies.
            std::thread::spawn(move || child.wait());
            true
        }
        Err(e) => {
            append_log(&ctx.log, &format!("cannot run {}: {e}", renderer_binary()));
            false
        }
    }
}

// ------------------------------------------------------------ release marks

fn release_mark(paths: &Paths, event: &str) {
    release_mark_at(paths, event, now_unix())
}

fn release_mark_at(paths: &Paths, event: &str, ts: f64) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&paths.release_timing) {
        let _ = writeln!(f, "{event}\t{ts:.6}");
    }
}

// ------------------------------------------------------------------ preview

pub fn stop_preview(paths: &Paths) {
    let content = std::fs::read_to_string(&paths.preview_pidfile).unwrap_or_default();
    if let Ok(pid) = content.trim().parse::<u32>() {
        state::terminate_pid(pid);
    }
    let _ = std::fs::remove_file(&paths.preview_pidfile);
}

// ------------------------------------------------------------------ reaping

/// Kill strays matching the raw-capture pattern (bash `reap_recorders`).
pub fn reap_recorders() {
    let uid = uid_string();
    let pids = state::stray_recorder_pids(&uid, state::RECORDER_PATTERN);
    if pids.is_empty() {
        return;
    }
    let _ = std::process::Command::new("pkill")
        .args(["-INT", "-u", &uid, "-f", state::RECORDER_PATTERN])
        .status();
    for _ in 0..20 {
        if state::stray_recorder_pids(&uid, state::RECORDER_PATTERN).is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = std::process::Command::new("pkill")
        .args(["-KILL", "-u", &uid, "-f", state::RECORDER_PATTERN])
        .status();
}

// ------------------------------------------------------------------- start

/// `dictate start [llm]`. Idempotent: second call while recording is a no-op.
/// A key press runs this with nobody reading stderr, so failures go on screen.
pub fn cmd_start(ctx: &Ctx, llm_mode: bool) -> Result<()> {
    cmd_start_with(ctx, llm_mode, false)
}

/// `dictate start [llm] [--buffer]`.
pub fn cmd_start_with(ctx: &Ctx, llm_mode: bool, buffer: bool) -> Result<()> {
    start_recording(ctx, llm_mode, buffer)
        .inspect_err(|e| alert(ctx, "dictate: recording did not start", &format!("{e:#}")))
}

fn start_recording(ctx: &Ctx, llm_mode: bool, buffer: bool) -> Result<()> {
    let _reload_lock = state::hold_reload_lock(&ctx.paths.rundir)?;
    let _ = std::fs::remove_file(cancelled_path(&ctx.paths));
    ctx.state.write_mode(if llm_mode { "llm" } else { "fast" })?;
    // Snapshot the focused window / tmux pane before starting capture so
    // `daemon.rs` immediately shows the locked target badge and delivery
    // returns here even if focus moves. Never clobber an active recording.
    if state::read_live_pid(&ctx.paths.pidfile).is_none() {
        let locked_path = target::locked_target_path(&ctx.paths.rundir);
        if buffer {
            let _ = crate::buffer::set_buffering(&ctx.paths.rundir);
            let _ = std::fs::remove_file(&locked_path);
        } else {
            crate::buffer::clear_buffering(&ctx.paths.rundir);
            if ctx.c("DICTATE_LOCK_TARGET", "1") == "1" {
                let captured = (!cfg!(test))
                    .then(X::connect)
                    .and_then(Result::ok)
                    .and_then(|x| target::capture_locked_target(&x));
                match captured {
                    Some(ref t) => {
                        let _ = target::save_locked_target(&ctx.paths.rundir, t);
                    }
                    None => {
                        let _ = std::fs::remove_file(&locked_path);
                    }
                }
            } else {
                let _ = std::fs::remove_file(&locked_path);
            }
        }
    }
    // A running daemon owns capture and the streaming preview; it publishes
    // to the overlay itself, so only the renderer needs starting here.
    match daemon::request(&ctx.paths, "start").as_deref() {
        Some("ok") => {
            // Only a timestamp for the history: the recording is running.
            let _ = std::fs::write(&ctx.paths.startfile, crate::history::local_iso_now());
            if ctx.cfg.get("DICTATE_OSD_BACKEND").unwrap_or("gtk") != "feh" {
                spawn_renderer(ctx);
            }
            return Ok(());
        }
        Some("busy") => return Ok(()),
        Some(err) => append_log(&ctx.log, &format!("dictate daemon: {err}; recording without it")),
        None => {}
    }
    match ctx.state.claim(std::process::id())? {
        Claim::AlreadyRecording => return Ok(()),
        Claim::Claimed => {}
    }
    record_without_daemon(ctx).inspect_err(|_| {
        let _ = std::fs::remove_file(&ctx.paths.pidfile);
        let _ = std::fs::remove_file(target::locked_target_path(&ctx.paths.rundir));
    })
}

/// Records in this process's own recorder, after claiming the pidfile.
fn record_without_daemon(ctx: &Ctx) -> Result<()> {
    if !Path::new(&ctx.model()).exists() && ctx.engine() != Engine::Parakeet {
        anyhow::bail!("model missing: {} — run: dictate doctor", ctx.model());
    }
    stop_preview(&ctx.paths);
    // Reap BEFORE unlinking: an orphan holding $RAW keeps writing to the
    // unlinked inode invisibly. Recorder must stop before reclaim.
    reap_recorders();
    if recover_abandoned(ctx).is_err() {
        anyhow::bail!("cannot preserve the previous recording; see {}", ctx.log.display());
    }
    let _ = std::fs::remove_file(&ctx.paths.raw);
    archive_unfinished(ctx);
    std::fs::write(&ctx.paths.startfile, crate::history::local_iso_now())?;
    let rec_pid = ctx.audio().start_capture(
        &ctx.paths.raw,
        RawFormat { channels: ctx.channels(), rate: 48000 },
        &ctx.mic(),
        ctx.max_secs(),
    )?;
    ctx.state.set_pid(rec_pid)?;
    let title = if crate::audio::mic_missing(&ctx.mic()) {
        format!("\u{1f3a4} {}", crate::audio::MIC_MISSING)
    } else {
        "\u{1f3a4} recording\u{2026}".to_string()
    };
    notify(ctx, &title, "", ctx.max_secs() * 1000);

    // Preview needs the resident server; whisper-cli per tick would reload
    // the model every tick and fall behind.
    if ctx.c("DICTATE_STREAM", "1") == "1" && server_up(&ctx.server()) {
        spawn_preview(ctx);
    }

    // Catch instant failures (mic unplugged, bad source name).
    std::thread::sleep(std::time::Duration::from_millis(300));
    if state::read_live_pid(&ctx.paths.pidfile).is_none() {
        anyhow::bail!("the recorder stopped at once: {}", tail_file(&ctx.log, 2));
    }
    Ok(())
}

fn tail_file(path: &Path, n: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines().rev().take(n).collect::<Vec<_>>().into_iter().rev()
        .collect::<Vec<_>>().join("\n")
}

/// Salvage a complete raw capture left by a killed stop (bash
/// `history_recover_abandoned`). Returns Err only when archival failed AND
/// history left us holding an unarchived recovery file.
fn recover_abandoned(ctx: &Ctx) -> Result<()> {
    if std::fs::metadata(&ctx.paths.raw).map(|m| m.len() == 0).unwrap_or(true) {
        return Ok(());
    }
    let recovered = ctx.paths.datadir.join(format!("dictate-recovered-{}.wav", std::process::id()));
    let converted = ctx.audio().mono16_with_channels(&ctx.paths.raw, &recovered, ctx.chan(), ctx.channels(), &ctx.log).is_ok()
        && std::fs::metadata(&recovered).map(|m| m.len() > 0).unwrap_or(false);
    // History I/O is best-effort (bash warns and continues with
    // `HISTORY_ENTRY=""`); a history-dir problem must not abort the capture.
    let warn = |e: anyhow::Error| append_log(&ctx.log, &format!("warning: could not archive dictation audio: {e:#}"));
    let entry = if converted {
        match ctx.history.archive_audio(&recovered, "recovered-after-crash",
            &[("engine", &ctx.c("DICTATE_ENGINE", "whisper")),
              ("mic", &ctx.mic()),
              ("channel", &format!("{}/{}", ctx.chan(), ctx.channels()))]) {
            Ok(e) => e,
            Err(e) => { warn(e); None }
        }
    } else {
        let mic = ctx.mic();
        let channel = format!("{}/{}", ctx.chan(), ctx.channels());
        let raw_format = format!("s16le,48000Hz,{}ch", ctx.channels());
        match ctx.history.archive_raw_audio(
            &ctx.paths.raw, "raw-recovered-after-crash",
            &[("mic", mic.as_str()), ("channel", channel.as_str()), ("raw_format", raw_format.as_str())]) {
            Ok(e) => e,
            Err(e) => { warn(e); None }
        }
    };
    if ctx.history.enabled && entry.is_none() {
        // Archival failed: move aside before the new capture takes the name.
        let stamp = file_stamp();
        if converted {
            let fb = ctx.paths.datadir.join(format!("dictate-recovered-{stamp}-{}", std::process::id())).with_extension("wav");
            std::fs::rename(&recovered, &fb)?;
            let _ = std::fs::remove_file(&ctx.paths.raw);
            let _ = std::fs::remove_file(&ctx.paths.startfile);
            append_log(&ctx.log, &format!("warning: history unavailable; recovered audio kept at {}", fb.display()));
        } else {
            let fb = ctx.paths.datadir.join(format!("dictate-recovered-{stamp}-{}.raw.pcm", std::process::id()));
            std::fs::rename(&ctx.paths.raw, &fb)?;
            let _ = std::fs::remove_file(&ctx.paths.startfile);
            append_log(&ctx.log, &format!("warning: history unavailable; recovered raw audio kept at {}", fb.display()));
        }
        return Ok(());
    }
    let _ = std::fs::remove_file(&recovered);
    let _ = std::fs::remove_file(&ctx.paths.raw);
    let _ = std::fs::remove_file(&ctx.paths.startfile);
    Ok(())
}

/// Puts the clip of a daemon that died, and whose key release never came, in
/// the history before the next recording takes its place.
pub(crate) fn archive_unfinished(ctx: &Ctx) {
    let wav = ctx.paths.datadir.join(format!("dictate-recovered-{}.wav", file_stamp()));
    let log = |what: String| append_log(&ctx.log, &format!("{} {what}", crate::history::local_iso_now()));
    match daemon::save_unfinished_clip(&ctx.paths, &wav) {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => return log(format!("warning: could not save an unfinished recording: {e:#}")),
    }
    let channel = format!("{}/{}", ctx.chan(), ctx.channels());
    match ctx.history.archive_audio_unpruned(&wav, "recovered-after-crash", &[("mic", &ctx.mic()), ("channel", &channel)]) {
        Ok(_) => {
            let _ = std::fs::remove_file(&wav);
            log("saved an unfinished recording in the history".into());
        }
        Err(e) => log(format!("warning: history unavailable ({e:#}); unfinished recording kept at {}", wav.display())),
    }
}

fn file_stamp() -> String {
    let t = now_unix() as i64;
    format!("{t}")
}

/// Liveness only: any HTTP response counts (bash `server_up` — no `-f`,
/// since bare GET on /inference legitimately 4xxs on a healthy server).
pub fn server_up(server: &str) -> bool {
    if server.is_empty() {
        return false;
    }
    let url = format!("{}/", server.trim_end_matches('/'));
    matches!(
        ureq::get(&url)
            .timeout(std::time::Duration::from_secs(1))
            .call(),
        Ok(_) | Err(ureq::Error::Status(_, _))
    )
}

/// One timestamped line per `stop` in the log: each stage's time since the
/// previous mark, so slow dictations can be explained after the fact (the
/// TSV itself is rewritten on every release).
pub fn log_release_summary(ctx: &Ctx) {
    let marks = release_marks(ctx);
    let (Some(first), Some(last)) = (marks.first(), marks.last()) else { return };
    let stages: Vec<String> = marks.windows(2)
        .map(|w| format!("{} +{:.0}", w[1].0, (w[1].1 - w[0].1) * 1000.0))
        .collect();
    append_log(&ctx.log, &format!("{} release {:.0} ms: {}",
        crate::history::local_iso_now(), (last.1 - first.1) * 1000.0, stages.join(", ")));
}

/// Spawn the preview scheduler detached (phase 1: re-exec this binary's
/// `preview-worker` hidden subcommand so all logic stays in Rust).
fn spawn_preview(ctx: &Ctx) {
    let exe = crate::paths::self_exe();
    let child = std::process::Command::new(exe)
        .arg("preview-worker")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(child) = child {
        let _ = std::fs::write(&ctx.paths.preview_pidfile, format!("{}\n", child.id()));
    }
}

// -------------------------------------------------------------------- stop

/// Pure gates (unit-tested): sub-half-second blips and noise-floor captures
/// never reach the model.
pub fn is_too_short(duration_secs: f64) -> bool {
    duration_secs < 0.5
}

pub fn is_silence(peak_db: Option<f32>, min_peak_db: f64) -> bool {
    match peak_db {
        Some(p) => (p as f64) < min_peak_db,
        None => false,
    }
}

/// Left by `cancel` so the key release's `stop` does nothing; `start`
/// clears a stale one.
fn cancelled_path(paths: &Paths) -> PathBuf {
    paths.rundir.join("dictate.cancelled")
}

/// `dictate cancel`: end the recording and discard it.
pub fn cmd_cancel(ctx: &Ctx) -> Result<()> {
    let _reload_lock = state::hold_reload_lock(&ctx.paths.rundir)?;
    let cancelled = match daemon::request(&ctx.paths, "cancel").as_deref() {
        Some("ok") => true,
        _ if ctx.paths.pidfile.exists() => {
            let pid = ctx.state.take_recorded_pid();
            stop_preview(&ctx.paths);
            if let Some(pid) = pid {
                state::send_int(pid);
                state::wait_exit(pid, 50);
            }
            let _ = std::fs::remove_file(&ctx.paths.raw);
            true
        }
        _ => false,
    };
    if cancelled {
        let _ = std::fs::remove_file(&ctx.paths.startfile);
        let _ = std::fs::remove_file(target::locked_target_path(&ctx.paths.rundir));
        crate::buffer::clear_buffering(&ctx.paths.rundir);
        std::fs::write(cancelled_path(&ctx.paths), "")?;
        notify(ctx, "dictate: cancelled", "", 1200);
    }
    Ok(())
}

/// `dictate divert`: while recording, divert the active dictation into the
/// multi-part staging buffer instead of pasting it on release.
pub fn cmd_divert(ctx: &Ctx) -> Result<()> {
    let recording = daemon::request(&ctx.paths, "status").as_deref() == Some("recording")
        || state::read_live_pid(&ctx.paths.pidfile).is_some();
    if !recording {
        return Ok(());
    }
    crate::buffer::set_buffering(&ctx.paths.rundir)?;
    let _ = std::fs::remove_file(target::locked_target_path(&ctx.paths.rundir));
    let _ = daemon::request(&ctx.paths, "divert");
    Ok(())
}

/// `dictate buffer paste`: flush all staged chunks to the focused window/pane
/// as separate paragraphs and clear the buffer.
pub fn cmd_buffer_paste(ctx: &Ctx) -> Result<()> {
    let _reload_lock = state::hold_reload_lock(&ctx.paths.rundir)?;
    // Claim a delivery ticket and wait so any just-released buffered chunk
    // finishes appending before we take the buffer.
    let ticket = claim_delivery_ticket(&ctx.paths.rundir);
    if let Some(ref t) = ticket {
        t.wait_turn(std::time::Duration::from_secs(5));
    }
    let chunks = crate::buffer::take_all(&ctx.state_dir(), &ctx.paths.rundir)?;
    if chunks.is_empty() {
        drop(ticket);
        notify(ctx, "dictate: buffer is empty", "", 1400);
        return Ok(());
    }
    crate::buffer::publish_overlay(ctx, &crate::buffer::Buffer::default());
    crate::deliver::deliver_buffer(ctx, &chunks)?;
    drop(ticket);
    let n = chunks.len();
    let unit = if n == 1 { "part" } else { "parts" };
    notify(ctx, &format!("\u{2713} Pasted buffer \u{b7} {n} {unit}"), "", 2500);
    Ok(())
}

/// `dictate buffer pop`: undo the last staged chunk.
pub fn cmd_buffer_pop(ctx: &Ctx) -> Result<()> {
    let (popped, rem) = crate::buffer::pop(&ctx.state_dir(), &ctx.paths.rundir)?;
    crate::buffer::publish_overlay(ctx, &rem);
    match popped {
        Some(_) => {
            let n = rem.len();
            let body = if n == 0 {
                "Buffer is now empty.".to_string()
            } else {
                let unit = if n == 1 { "part" } else { "parts" };
                format!("{n} {unit} remaining")
            };
            notify(ctx, "\u{2713} Removed last chunk", &body, 2000);
        }
        None => notify(ctx, "dictate: buffer is empty", "", 1400),
    }
    Ok(())
}

/// `dictate buffer clear`: discard all staged chunks (backed up for `restore`).
pub fn cmd_buffer_clear(ctx: &Ctx) -> Result<()> {
    let cleared = crate::buffer::clear(&ctx.state_dir(), &ctx.paths.rundir)?;
    crate::buffer::publish_overlay(ctx, &crate::buffer::Buffer::default());
    if cleared > 0 {
        notify(ctx, "\u{2713} Buffer cleared", "Run `dictate buffer restore` to undo.", 2200);
    } else {
        notify(ctx, "dictate: buffer is empty", "", 1400);
    }
    Ok(())
}

/// `dictate buffer show`: print staged chunks separated by blank lines.
pub fn cmd_buffer_show(ctx: &Ctx) -> Result<()> {
    let buf = crate::buffer::load(&ctx.state_dir());
    if !buf.is_empty() {
        println!("{}", buf.joined_text());
    }
    Ok(())
}

/// `dictate buffer restore`: restore the last pasted or cleared buffer.
pub fn cmd_buffer_restore(ctx: &Ctx) -> Result<()> {
    match crate::buffer::restore(&ctx.state_dir(), &ctx.paths.rundir)? {
        Some(buf) => {
            crate::buffer::publish_overlay(ctx, &buf);
            let n = buf.len();
            let unit = if n == 1 { "part" } else { "parts" };
            notify(ctx, &format!("\u{2713} Restored buffer \u{b7} {n} {unit}"), "", 2500);
        }
        None => notify(ctx, "dictate: no saved buffer to restore", "", 1800),
    }
    Ok(())
}

/// `dictate retarget`: while recording, re-lock the paste target to the
/// currently focused X11 window/tmux pane and refresh the live overlay badge.
pub fn cmd_retarget(ctx: &Ctx) -> Result<()> {
    if ctx.c("DICTATE_LOCK_TARGET", "1") != "1" {
        return Ok(());
    }
    let captured = (!cfg!(test))
        .then(X::connect)
        .and_then(Result::ok)
        .and_then(|x| target::capture_locked_target(&x));
    match captured {
        Some(ref t) => {
            let _ = target::save_locked_target(&ctx.paths.rundir, t);
        }
        None => {
            let _ = std::fs::remove_file(target::locked_target_path(&ctx.paths.rundir));
        }
    }
    let _ = daemon::request(&ctx.paths, "retarget");
    Ok(())
}

/// `dictate stop`: transcribe + deliver. Soft failures notify + Ok(());
/// hard transcription failure returns Err (bash `return 1`).
pub fn cmd_stop(ctx: &Ctx) -> Result<()> {
    cmd_stop_with(ctx, false)
}

/// `dictate stop [--buffer]`.
pub fn cmd_stop_with(ctx: &Ctx, buffer: bool) -> Result<()> {
    let _reload_lock = state::hold_reload_lock(&ctx.paths.rundir)?;
    let _ = std::fs::write(&ctx.paths.release_timing, "event\ttimestamp\n");
    ctx.timing_active.set(true);
    // Process-start timestamp, not stop entry (bash `command_started`).
    let started_ts = ctx.command_started;
    ctx.mark_at("command_started", started_ts);
    ctx.mark("stop_entered");
    // The release after `cancel`: that recording is already gone.
    if std::fs::remove_file(cancelled_path(&ctx.paths)).is_ok() {
        let _ = std::fs::remove_file(target::locked_target_path(&ctx.paths.rundir));
        crate::buffer::clear_buffering(&ctx.paths.rundir);
        return Ok(());
    }
    // Claim our ordered delivery slot, locked target, and buffering flag
    // atomically before telling the daemon to stop, so a rapid-fire next
    // `start` cannot race with target snapshot, buffer mode, or paste order.
    let ticket = claim_delivery_ticket(&ctx.paths.rundir);
    let locked = target::take_locked_target(&ctx.paths.rundir);
    let buffering = buffer || crate::buffer::take_buffering(&ctx.paths.rundir);
    match daemon::request(&ctx.paths, "stop").as_deref() {
        Some(r) if r.starts_with("ok") => {
            ctx.mark("recorder_stopped");
            notify(ctx, "\u{23f3} Transcribing", "", 30000);
            let early = r.ends_with(" early").then(|| {
                let path = early_pass_path(&ctx.paths);
                let early = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
                let _ = std::fs::remove_file(&path);
                early
            }).flatten();
            return finish_stop(ctx, early, locked, ticket, buffering);
        }
        Some(r) if r.starts_with("error") => {
            append_log(&ctx.log, &format!("dictate daemon: {r}"));
            if rescue_clip(ctx) {
                return finish_stop(ctx, None, locked, ticket, buffering);
            }
            let _ = std::fs::remove_file(&ctx.paths.startfile);
            notify(ctx, "dictate: recording failed", r.trim_start_matches("error "), 4000);
            return Ok(());
        }
        // "idle" or no daemon, but a recording was running: the daemon died
        // during it (and may be back), or it is the per-process one.
        _ if ctx.paths.pidfile.exists() && rescue_clip(ctx) => {
            let _ = std::fs::remove_file(&ctx.paths.pidfile);
            return finish_stop(ctx, None, locked, ticket, buffering);
        }
        _ => {}
    }
    // No pidfile != not recording (orphan sweep, like bash).
    let recorded = if ctx.paths.pidfile.exists() {
        let pid = ctx.state.take_recorded_pid();
        stop_preview(&ctx.paths);
        notify(ctx, "⏳ Transcribing", "", 30000);
        if let Some(pid) = pid {
            state::send_int(pid);
            ctx.mark("recorder_stop_requested");
            state::wait_exit(pid, 50);
        }
        Some(())
    } else {
        stop_preview(&ctx.paths);
        reap_recorders();
        if std::fs::metadata(&ctx.paths.raw).map(|m| m.len() == 0).unwrap_or(true) {
            return Ok(());
        }
        None
    };
    let _ = recorded;
    ctx.mark("recorder_stopped");

    if std::fs::metadata(&ctx.paths.raw).map(|m| m.len() == 0).unwrap_or(true) {
        let _ = std::fs::remove_file(&ctx.paths.startfile);
        notify(ctx, "dictate: no audio captured", "check the mic — dictate doctor", 4000);
        return Ok(());
    }
    if ctx.audio().mono16_with_channels(&ctx.paths.raw, &ctx.paths.wav, ctx.chan(), ctx.channels(), &ctx.log).is_err()
        || std::fs::metadata(&ctx.paths.wav).map(|m| m.len() == 0).unwrap_or(true)
    {
        let mic = ctx.mic();
        let channel = format!("{}/{}", ctx.chan(), ctx.channels());
        let raw_format = format!("s16le,48000Hz,{}ch", ctx.channels());
        // Best-effort: a history failure keeps scratch audio and continues
        // to the user notice (bash `HISTORY_ENTRY=""` + branch below).
        let entry = ctx.history.archive_raw_audio(
            &ctx.paths.raw, "channel-extraction-failed",
            &[("mic", mic.as_str()), ("channel", channel.as_str()), ("raw_format", raw_format.as_str())])
            .unwrap_or_else(|e| {
                append_log(&ctx.log, &format!("warning: could not archive failed raw capture: {e:#}"));
                None
            });
        if !ctx.history.enabled || entry.is_some() {
            let _ = std::fs::remove_file(&ctx.paths.raw);
            let _ = std::fs::remove_file(&ctx.paths.startfile);
        }
        if entry.is_some() {
            notify(ctx, &format!("dictate: could not extract channel {}", ctx.chan()),
                &format!("raw audio retained; see {}", ctx.log.display()), 4000);
        } else {
            notify(ctx, &format!("dictate: could not extract channel {}", ctx.chan()),
                &format!("scratch audio kept; see {}", ctx.log.display()), 4000);
        }
        return Ok(());
    }

    finish_stop(ctx, None, locked, ticket, buffering)
}

/// Puts what a dead or failed daemon had recorded in `Paths::wav`.
fn rescue_clip(ctx: &Ctx) -> bool {
    let rescued = daemon::save_unfinished_clip(&ctx.paths, &ctx.paths.wav).unwrap_or_else(|e| {
        append_log(&ctx.log, &format!("warning: could not save the unfinished recording: {e:#}"));
        false
    });
    if rescued {
        append_log(&ctx.log, &format!("{} the daemon did not finish this recording; transcribing what it had", crate::history::local_iso_now()));
        // Left by an older dictation: neither belongs to this one.
        let _ = std::fs::remove_file(early_pass_path(&ctx.paths));
        let _ = std::fs::remove_file(daemon::edit_base_path(&ctx.paths));
        ctx.mark("recorder_stopped");
        notify(ctx, "\u{23f3} Transcribing", "", 30000);
    }
    rescued
}

/// Why nothing was heard, when the configured microphone is unplugged.
fn missing_mic_note(ctx: &Ctx) -> Option<String> {
    crate::audio::mic_missing(&ctx.mic()).then(|| format!("your microphone is not connected: {}", ctx.mic()))
}

/// The rest of `stop` once `Paths::wav` holds the clip: archive, transcribe,
/// deliver (or append to the staging buffer when `buffering` is true).
fn finish_stop(
    ctx: &Ctx,
    early: Option<EarlyPass>,
    locked: Option<target::LockedTarget>,
    ticket: Option<DeliveryTicket>,
    buffering: bool,
) -> Result<()> {
    ctx.mark("audio_prepared");
    if !buffering {
        if let Some(pane_path) = locked.as_ref().and_then(|t| t.pane_path.as_deref()) {
            *ctx.locked_pane_path.borrow_mut() = Some(PathBuf::from(pane_path));
        }
        *ctx.locked_pane.borrow_mut() = locked.as_ref().and_then(|t| t.tmux_pane.clone());
    }
    let context_key = if ctx.c("DICTATE_CORRECT_CONTEXT", "1") == "1" {
        if buffering {
            *ctx.recent_context.borrow_mut() = crate::buffer::recent_texts(&ctx.state_dir(), 2);
            None
        } else {
            let key = locked
                .as_ref()
                .map(target::LockedTarget::context_key)
                .or_else(|| {
                    (!cfg!(test))
                        .then(X::connect)
                        .and_then(Result::ok)
                        .and_then(|x| target::capture_locked_target(&x))
                        .map(|t| t.context_key())
                })
                .unwrap_or_else(|| "default".to_string());
            let recent = crate::correct::load_recent_context(&ctx.paths.rundir, &key, 600.0, 2);
            *ctx.recent_context.borrow_mut() = recent;
            Some(key)
        }
    } else {
        None
    };
    let prefetch = (!buffering && ctx.c("DICTATE_NOTYPE", "0") != "1").then(|| prefetch_delivery(ctx));
    let started = std::fs::read_to_string(&ctx.paths.startfile)
        .unwrap_or_else(|_| crate::history::local_iso_now());
    let started = started.trim().to_string();
    // Best-effort like bash: transcription/delivery proceed even when the
    // archive fails; only the entry-gated status updates are skipped.
    // Pruning is deferred until after delivery so scanning thousands of
    // history directories never delays Whisper.
    let entry = ctx.history.archive_audio_unpruned(&ctx.paths.wav, "captured",
        &[("started", started.as_str()),
          ("engine", ctx.c("DICTATE_ENGINE", "whisper").as_str()),
          ("mic", ctx.mic().as_str()),
          ("channel", &format!("{}/{}", ctx.chan(), ctx.channels())),
          ("mode", ctx.state.read_mode().as_str())])
        .unwrap_or_else(|e| {
            append_log(&ctx.log, &format!("warning: could not archive dictation audio: {e:#}"));
            None
        });
    ctx.mark("audio_archived");
    if !ctx.history.enabled || entry.is_some() {
        let _ = std::fs::remove_file(&ctx.paths.raw);
        let _ = std::fs::remove_file(&ctx.paths.startfile);
    }

    let dur = wav::read_mono16(&ctx.paths.wav)
        .map(|s| s.len() as f64 / wav::RATE as f64)
        .unwrap_or_else(|_| ffprobe_duration(&ctx.paths.wav));
    // The edited start of the dictation (mid-dictation edits, see `daemon`):
    // it goes before what is recognized now, or alone when nothing followed.
    let base = std::fs::read_to_string(daemon::edit_base_path(&ctx.paths)).ok().filter(|b| !b.trim().is_empty());
    let _ = std::fs::remove_file(daemon::edit_base_path(&ctx.paths));
    if is_too_short(dur) && base.is_none() {
        if let Some(e) = &entry {
            ctx.history.set_status(e, "too-short");
        }
        notify(ctx, "dictate: too short", "", 1200);
        return Ok(());
    }
    notify(ctx, "\u{23f3} transcribing\u{2026}", "", 15000);

    let mode = ctx.state.take_mode();
    let outcome = if is_too_short(dur) {
        Ok(TextOutcome::NoSpeech)
    } else {
        transcribe_to_text(ctx, &ctx.paths.wav, entry.as_deref(), &mode, early)
    };
    let audio_aligned = base.is_none();
    let outcome = match (outcome, base) {
        (Ok(TextOutcome::Ready { raw, text }), Some(b)) => Ok(TextOutcome::Ready {
            raw: crate::segment::join(&b, &raw), text: crate::segment::join(&b, &text) }),
        (Err(e), Some(b)) => {
            append_log(&ctx.log, &format!("note: recognizing after the edit failed, pasting the edited text: {e:#}"));
            Ok(TextOutcome::Ready { raw: b.clone(), text: b })
        }
        (Ok(_), Some(b)) => Ok(TextOutcome::Ready { raw: b.clone(), text: b }),
        (outcome, None) => outcome,
    };
    let (raw, text) = match outcome {
        Err(e) => {
            notify(ctx, "dictate: transcription failed", "audio retained in history; see log", 4000);
            return Err(e);
        }
        Ok(TextOutcome::Silence(peak)) => {
            match missing_mic_note(ctx) {
                Some(note) => notify(ctx, "dictate: silence", &note, 6000),
                None => notify(ctx, "dictate: silence",
                    &format!("peak {} dBFS", peak.map(|p| format!("{p:.1}")).unwrap_or_else(|| "?".into())), 1800),
            }
            return Ok(());
        }
        Ok(TextOutcome::NoSpeech) => {
            match missing_mic_note(ctx) {
                Some(note) => notify(ctx, "dictate: no speech detected", &note, 6000),
                None => notify(ctx, "dictate: no speech detected", "", 2500),
            }
            return Ok(());
        }
        Ok(TextOutcome::Noise(text)) => {
            notify(ctx, "dictate: discarded noise", &text, 2000);
            return Ok(());
        }
        Ok(TextOutcome::Ready { raw, text }) => (raw, text),
    };

    if buffering {
        if let Some(ref t) = ticket {
            t.wait_turn(std::time::Duration::from_secs(5));
        }
        let history_id = entry
            .as_ref()
            .and_then(|e| e.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let buf = crate::buffer::append(
            &ctx.state_dir(),
            &ctx.paths.rundir,
            crate::buffer::Chunk {
                text: text.clone(),
                raw: raw.clone(),
                history_id,
                audio_aligned,
                ts: now_unix(),
            },
        )?;
        drop(ticket);
        ctx.mark("delivery_returned");
        if let Some(e) = &entry {
            ctx.history.set_status(e, "buffered");
        }
        crate::buffer::publish_overlay(ctx, &buf);
        let n = buf.len();
        let unit = if n == 1 { "part" } else { "parts" };
        notify_done(ctx, &format!("Buffered \u{b7} {n} {unit}"), &raw, &text, entry.as_deref(), dur);
    } else if ctx.c("DICTATE_NOTYPE", "0") == "1" {
        drop(ticket);
        ctx.clipboard().set(&text)?;
        if let Some(e) = &entry {
            ctx.history.set_status(e, "copied-to-clipboard");
        }
        if let Some(ref key) = context_key {
            crate::correct::record_recent_context(&ctx.paths.rundir, key, &text);
        }
        notify_done(ctx, "Copied to clipboard", &raw, &text, entry.as_deref(), dur);
    } else {
        let outcome = deliver_targeted(ctx, &text, prefetch, entry.is_some(), locked.as_ref(), ticket);
        ctx.mark("delivery_returned");
        if let Some(e) = &entry {
            let status = if outcome.copied_fallback {
                "copied-to-clipboard"
            } else {
                "delivery-attempted"
            };
            ctx.history.set_status(e, status);
            record_learning_delivery(
                ctx,
                e,
                &text,
                outcome.destination,
                outcome.ending,
                outcome.x.as_ref(),
                audio_aligned,
            );
        }
        if let Some(ref key) = context_key {
            crate::correct::record_recent_context(&ctx.paths.rundir, key, &text);
        }
        let label = outcome.status_label.as_deref().unwrap_or("Pasted");
        notify_done(ctx, label, &raw, &text, entry.as_deref(), dur);
    }
    if let Some(e) = &entry {
        spawn_shadow(ctx, e);
        let _ = ctx.history.prune();
    }
    Ok(())
}

/// Shadow labelling (`DICTATE_SHADOW=1`, only while the final pass is local):
/// after the paste, a detached `dictate shadow <entry>` sends the audio to
/// ElevenLabs once, Qwen-corrected like a final pass, and saves it as
/// `transcript.elevenlabs.txt` next to the dictation. That gives fine-tuning
/// labels from a better model and, in `dictate stats`, how often it would
/// have pasted something else. Spending stops at `DICTATE_SHADOW_MAX_MIN`
/// minutes of audio in total.
fn spawn_shadow(ctx: &Ctx, entry: &Path) {
    if ctx.c("DICTATE_SHADOW", "0") != "1" || ctx.c("DICTATE_FINAL", "whisper") == "elevenlabs" {
        return;
    }
    let exe = crate::paths::self_exe();
    let _ = std::process::Command::new(exe)
        .arg("shadow")
        .arg(entry)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub fn run_shadow(ctx: &Ctx, entry: &Path) -> Result<()> {
    let max_min: f64 = ctx.c("DICTATE_SHADOW_MAX_MIN", "360").parse().unwrap_or(360.0);
    let used = crate::usage::audio_minutes(&ctx.state_dir(), "shadow");
    if used >= max_min {
        append_log(&ctx.log, &format!("shadow: budget used ({used:.0} of {max_min:.0} min), skipping"));
        return Ok(());
    }
    let samples = wav::read_mono16(&entry.join("audio.wav"))?;
    let meter = crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, "shadow");
    let mut scribe = crate::elevenlabs::Scribe::from_config(&ctx.cfg, &ctx.terms(), &[])?;
    scribe.meter = Some(meter.clone());
    let raw = match scribe.transcribe(&samples) {
        Ok(t) => t,
        Err(e) => {
            append_log(&ctx.log, &format!("shadow: elevenlabs failed: {e:#}"));
            return Ok(());
        }
    };
    let text = Corrector::from_config(&ctx.cfg, &ctx.terms())
        .map(|c| Corrector { meter: Some(meter), ..c })
        .and_then(|c| c.correct(&raw))
        .unwrap_or_else(|_| raw.clone());
    std::fs::write(entry.join("transcript.elevenlabs.raw.txt"), format!("{raw}\n"))?;
    std::fs::write(entry.join("transcript.elevenlabs.txt"), format!("{text}\n"))?;
    Ok(())
}

/// Stage times of the current `stop`, from the release-timing TSV.
pub(crate) fn release_marks(ctx: &Ctx) -> Vec<(String, f64)> {
    std::fs::read_to_string(&ctx.paths.release_timing)
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(e, t)| Some((e.to_string(), t.parse().ok()?)))
        .collect()
}

/// The finished-dictation card: the text plus how long each stage took, the
/// models and the history id, so a slow or wrong dictation can be looked up.
/// The card's mic row, coloured by the renderer (fourth field): the speech
/// level, and a warning when the input clipped or the gain is too low (at
/// -32 dB quiet endings fell under the pause detector's -30 dBFS).
fn mic_row(samples: &[i16]) -> String {
    let level = wav::speech_db(samples);
    // A clipped word or two is a loud laugh; more is the gain.
    if wav::clipped_samples(samples) >= 3 {
        format!("mic\tclipped\t{level:.0} dB\tbad")
    } else if level < -28.0 {
        format!("mic\tquiet\t{level:.0} dB\twarn")
    } else {
        format!("mic\t{level:.0}\tdB\tok")
    }
}

/// The card note for a failed correction: the reason, and how long it has
/// been failing once it is more than this one dictation.
fn failure_note(streak: &crate::correct::FailureStreak) -> String {
    let error: String = streak.error.chars().take(140).collect();
    if streak.count < 2 {
        return format!("correction failed: {error}");
    }
    let mins = (now_unix() - streak.since) / 60.0;
    let since = if mins < 90.0 { format!("{mins:.0} min") } else { format!("{:.1} h", mins / 60.0) };
    format!("correction failed {} times in a row ({since}): {error}", streak.count)
}

fn notify_done(ctx: &Ctx, label: &str, raw: &str, text: &str, entry: Option<&Path>, audio_secs: f64) {
    let marks = release_marks(ctx);
    let at = |e: &str| marks.iter().find(|(n, _)| n == e).map(|(_, t)| *t);
    let span = |a: &str, b: &str| Some((at(b)? - at(a)?) * 1000.0);
    // Measure total release->paste latency at `delivery_returned` (not after
    // post-paste stats/history scans).
    let total_secs = at("delivery_returned")
        .map(|t| (t - ctx.command_started).max(0.0))
        .unwrap_or_else(|| (now_unix() - ctx.command_started).max(0.0));
    // Rows of "label\tvalue\tunit" for the card's table; a line without tabs is a note.
    let mut parts = vec![format!("total\t{:.2}\ts", total_secs)];
    let wav = entry.map(|e| e.join("audio.wav")).filter(|p| p.exists()).unwrap_or_else(|| ctx.paths.wav.clone());
    if let Ok(samples) = wav::read_mono16(&wav) {
        parts.push(mic_row(&samples));
    }
    let engine = match ctx.c("DICTATE_FINAL", "whisper").as_str() {
        "elevenlabs" => "elevenlabs",
        "openai-live" => "openai-live",
        "transcribe" => "cohere2",
        _ => "whisper",
    };
    let tail = ctx.tail.get();
    let live_ms = ctx.live_ms.get();
    if let Some(ms) = live_ms {
        parts.push(format!("{engine}\t{:.2}\ts", ms / 1000.0));
    } else if at("early_pass_used").is_some() {
        parts.push("final pass\tin pause\t".into());
    } else if let Some(ms) = span("transcription_started", "transcription_finished") {
        // Incremental: only the audio after the last pause was left to recognize.
        let label = if tail.is_some() { format!("{engine} tail") } else { engine.to_string() };
        parts.push(format!("{label}\t{:.2}\ts", ms / 1000.0));
    }
    if let Some((segments, secs)) = tail {
        parts.push(format!("pause segments\t{segments}\t"));
        if secs > 0.0 {
            parts.push(format!("tail audio\t{secs:.1}\ts"));
        }
    }
    if let Some(ms) = span("correction_started", "correction_finished") {
        parts.push(format!("correction\t{:.2}\ts", ms / 1000.0));
    }
    if let Some(via) = ctx.corrected_by.borrow().as_deref() {
        // A failure is red, with the reason as a note: the whisper text was pasted uncorrected.
        let colour = if via == "failed" { "\tbad" } else { "" };
        parts.push(format!("corrected by\t{via}\t{colour}"));
    }
    if let Some(streak) = ctx.correct_failures.borrow().as_ref() {
        parts.push(failure_note(streak));
    }
    // Every paid request since recording began, pause passes included.
    let cost =
        crate::usage::dictation_usd(&ctx.state_dir(), ctx.command_started - audio_secs - 1.0);
    parts.push(format!("cost\t${cost:.4}\t"));
    if let Some(ms) = span("text_ready", "delivery_returned") {
        parts.push(format!("paste\t{:.2}\ts", ms / 1000.0));
    }
    parts.push(format!("audio\t{audio_secs:.1}\ts"));
    // Progress towards a real fine-tuning run (~3 h of labelled audio).
    let (total, labelled) = crate::history::training_audio_cached(
        &ctx.paths.rundir,
        &ctx.history.dir,
        &ctx.state_dir().join("bench"),
        if entry.is_some() { audio_secs } else { 0.0 },
    );
    parts.push(format!("all audio\t{:.2}\th", total / 3600.0));
    parts.push(format!("labelled\t{:.2} / 3\th", labelled / 3600.0));
    crate::usage::record_dictation(&ctx.state_dir(), &crate::usage::Dictation {
        ts: now_unix(),
        id: entry.and_then(|e| e.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        audio_secs,
        setup: ctx.final_label(),
        early_used: live_ms.is_none() && at("early_pass_used").is_some(),
        total_ms: total_secs * 1000.0,
        recognizer_ms: live_ms.or_else(|| {
            at("early_pass_used")
                .is_none()
                .then(|| span("transcription_started", "transcription_finished"))
                .flatten()
        }),
        correction_ms: at("early_pass_used").is_none().then(|| span("correction_started", "correction_finished")).flatten(),
        paste_ms: span("text_ready", "delivery_returned"),
        segments: tail.map_or(0, |t| t.0),
        tail_secs: tail.map(|t| t.1),
    });
    // One stage per line: the card shows only these, so they must be readable at a glance.
    let mut stats = parts.join("\n");
    if let Some(id) = entry.and_then(|e| e.file_name()) {
        stats += &format!("\n{}", id.to_string_lossy());
    }
    let secs = ctx.c("DICTATE_OSD_DONE_MS", "8000").parse::<f64>().unwrap_or(5000.0) / 1000.0;
    let msg = OverlayMessage {
        phase: crate::overlay::Phase::Success,
        label: label.into(),
        text: text.into(),
        buffering: false,
        tentative: String::new(),
        engine: ctx.final_label(),
        stats,
        raw: raw.into(),
        audio: String::new(),
        channels: 1,
        channel: 0,
        duration: secs,
        expires: now_unix() + secs,
    };
    let _ = JsonFileOverlay { state_path: ctx.overlay_path.clone() }.show(&msg);
}

/// What the audio → text half of `stop` produced for one clip.
pub enum TextOutcome {
    Silence(Option<f32>),
    NoSpeech,
    Noise(String),
    Ready { raw: String, text: String },
}

/// Silence gate, transcription, cleanup, noise blocklist and style for one
/// mono 16 kHz wav — everything `stop` does between capture and delivery,
/// shared with `replay`. History statuses and transcripts are written only
/// when `entry` is given; overlay notices are left to the caller.
pub(crate) fn transcribe_to_text(ctx: &Ctx, wav: &Path, entry: Option<&Path>, mode: &str, early: Option<EarlyPass>)
    -> Result<TextOutcome> {
    let pass = FinalPass::new(ctx, "final");

    // Measured in-process for our own 16 kHz clips; ffmpeg cost ~100 ms here.
    let peak = match wav::read_mono16(wav) {
        Ok(s) => Some(wav::peak_db(&s)),
        Err(_) => ctx.audio().measure_peak_db(wav),
    };
    let feed: PathBuf = if ctx.c("DICTATE_FILTER", "").is_empty() {
        wav.to_path_buf()
    } else if apply_filter(wav, &ctx.paths.wav_proc, &ctx.c("DICTATE_FILTER", ""), &ctx.log) {
        ctx.paths.wav_proc.clone()
    } else {
        append_log(&ctx.log, "warning: filter chain failed, feeding raw audio to whisper");
        wav.to_path_buf()
    };

    if is_silence(peak, pass.min_peak) {
        if let Some(e) = entry {
            ctx.history.set_status(e, "silence");
        }
        return Ok(TextOutcome::Silence(peak));
    }

    ctx.mark("audio_checked");
    if let Some(e) = &entry {
        ctx.history.set_status(e, "transcribing");
    }
    ctx.mark("transcription_started");
    // Incremental: the daemon's segments end at `until`; only the rest of
    // the clip is recognized now, with their text as context.
    let tail = early.as_ref().and_then(|e| Some((e.until?, wav::read_mono16(&feed).ok()?)))
        .filter(|(until, samples)| until < &samples.len());
    let raw_text = match (&early, ctx.engine()) {
        (Some(e), _) if tail.is_some() => {
            let (until, samples) = tail.unwrap();
            ctx.mark("early_segments_used");
            ctx.tail.set(Some((e.segments, (samples.len() - until) as f64 / wav::RATE as f64)));
            let context = e.corrected.as_deref().unwrap_or(&e.clean);
            match pass.recognize_wav(&feed, until, &samples[until..], Some(context)) {
                Ok(t) => Ok(crate::segment::join(&e.raw, &t)),
                Err(err) => {
                    append_log(&ctx.log, &format!("note: tail pass failed, recognizing the whole clip: {err:#}"));
                    ctx.tail.set(None);
                    pass.recognize_wav(&feed, 0, &samples, None)
                }
            }
        }
        (Some(e), _) => {
            ctx.mark("early_pass_used");
            ctx.live_ms.set(e.live_ms);
            ctx.tail.set((e.segments > 0).then_some((e.segments, 0.0)));
            Ok(e.raw.clone())
        }
        (None, Engine::Parakeet) => {
            let pc = ParakeetConfig {
                model: ctx.parakeet_model(),
                threads: ctx.c("DICTATE_THREADS", "8").parse().unwrap_or(8),
                bin: "parakeet-cli".into(),
            };
            transcribe::transcribe_parakeet(&feed, &pc, &ctx.log)
        }
        (None, Engine::Whisper) => match wav::read_mono16(&feed) {
            Ok(samples) => pass.recognize_wav(&feed, 0, &samples, None),
            Err(_) => transcribe::transcribe_whisper(&feed, &pass.whisper, &ctx.log),
        },
    };
    let Ok(raw_text) = raw_text else {
        if let Some(e) = entry {
            ctx.history.set_status(e, "transcription-failed");
        }
        anyhow::bail!("dictate: transcription failed");
    };
    ctx.mark("transcription_finished");
    let raw = text::clean_whisper_text(&raw_text);
    if raw.is_empty() {
        if let Some(e) = entry {
            ctx.history.set_status(e, "no-speech");
        }
        return Ok(TextOutcome::NoSpeech);
    }
    if let Some(e) = entry {
        ctx.history.save_text(e, &raw, "transcript.raw.txt");
        if ctx.c("DICTATE_FINAL", "whisper") == "transcribe" && !pass.used_fallback() {
            ctx.history.save_text(e, &raw, "transcript.cohere.raw.txt");
        }
        // A pause pass may have used the fallback, so only a pass made here
        // is known to be ElevenLabs' own text (fine-tuning trains on it).
        if ctx.c("DICTATE_FINAL", "whisper") == "elevenlabs" && early.is_none() && !pass.used_fallback() {
            ctx.history.save_text(e, &raw, "transcript.elevenlabs.raw.txt");
        }
    }

    let mut text = raw.clone();
    if mode == "llm"
        && ctx.c("DICTATE_LLM", "0") == "1"
        && !ctx.cfg.get("DICTATE_LLM_KEY").unwrap_or("").is_empty()
        && !ctx.cfg.get("DICTATE_LLM_URL").unwrap_or("").is_empty()
        && !ctx.cfg.get("DICTATE_LLM_MODEL").unwrap_or("").is_empty()
    {
        if let Some(e) = &entry {
            ctx.history.set_status(e, "llm-cleaning");
        }
        notify(ctx, "\u{23f3} Polishing wording", &text,
            (ctx.c("DICTATE_LLM_TIMEOUT", "15").parse::<u64>().unwrap_or(15) + 5) * 1000);
        let cleaned = llm_cleanup(ctx, &text);
        if !cleaned.is_empty() && cleaned != text {
            if let Some(e) = &entry {
                ctx.history.save_text(e, &cleaned, "transcript.cleaned.txt");
            }
            text = cleaned;
        }
    }

    let noise = ctx.c("DICTATE_NOISE", text::DEFAULT_NOISE_PHRASES);
    if text::is_noise(&text, &noise) {
        if let Some(e) = entry {
            ctx.history.set_status(e, "discarded-noise");
        }
        return Ok(TextOutcome::Noise(text));
    }

    // Deterministic user-defined replacements (`final-fixes.txt` next to `keys.env`)
    // run in <0.1 ms before optional cloud correction so obvious fixes never need
    // an LLM roundtrip and short utterances skipped by the gate stay clean.
    if !cfg!(test) {
        let fixed_local = crate::boost::PreviewFixes::load_final().apply(&text);
        if !fixed_local.is_empty() && fixed_local != text {
            text = fixed_local;
        }
    }

    ctx.mark("correction_started");
    let min_words: usize = ctx.c("DICTATE_CORRECT_MIN_WORDS", "0").parse().unwrap_or(0);
    let mishearings_path = crate::correct::keys_file().with_file_name("mishearings.txt");
    let skip_cloud_correct = ctx.c("DICTATE_CORRECT", "0") == "1"
        && min_words > 0
        && !crate::correct::needs_correction(&text, min_words, &mishearings_path);
    let corrected = match early
        .filter(|e| e.clean == text)
        .and_then(|e| Some((e.corrected?, e.corrected_by)))
    {
        Some((fixed, via)) => Some(Ok(crate::correct::Corrected {
            text: fixed,
            via: via.unwrap_or_else(|| "pause pass".into()),
        })),
        None if skip_cloud_correct => Some(Ok(crate::correct::Corrected {
            text: text.clone(),
            via: "local".into(),
        })),
        None => {
            if entry.is_some() && !cfg!(test) && ctx.c("DICTATE_CORRECT", "0") == "1" {
                let timeout = std::time::Duration::from_secs_f64(
                    ctx.c("DICTATE_CORRECT_TIMEOUT", "5").parse().unwrap_or(5.0),
                );
                let recent = ctx.correction_context();
                daemon::request_correct(&ctx.paths, &text, &ctx.terms(), &recent, timeout)
                    .or_else(|| pass.correct(&text))
            } else {
                pass.correct(&text)
            }
        }
    };
    if let Some(corrected) = corrected {
        *ctx.corrected_by.borrow_mut() = Some(match &corrected {
            Ok(c) => c.via.clone(),
            Err(_) => "failed".into(),
        });
        // Only real dictations (`replay` passes no entry) count towards the streak.
        if entry.is_some() {
            let err = corrected.as_ref().err().map(|e| format!("{e:#}"));
            *ctx.correct_failures.borrow_mut() = crate::correct::record_outcome(&ctx.state_dir(), err.as_deref());
        }
        match corrected {
            Ok(crate::correct::Corrected { text: fixed, .. }) => {
                if fixed != text {
                    if let Some(e) = entry {
                        ctx.history.save_text(e, &fixed, "transcript.corrected.txt");
                    }
                    text = fixed;
                }
            }
            Err(e) => append_log(&ctx.log, &format!("note: correction skipped, keeping whisper text: {e:#}")),
        }
        ctx.mark("correction_finished");
    }

    // Spoken macros ("scratch that", "new paragraph", "bullet point") run after
    // correction and before restyle so restyle preserves explicit newlines/bullets.
    text = text::apply_voice_macros(&text, ctx.c("DICTATE_VOICE_MACROS", "1") == "1");
    if text.trim().is_empty() {
        if let Some(e) = entry {
            ctx.history.set_status(e, "no-speech");
        }
        return Ok(TextOutcome::NoSpeech);
    }

    // Deterministic code/path/flag backticking (`home.nix`, `src/main.rs`, `--release`)
    // when formatting is enabled so even locally-gated utterances get clean Markdown.
    let local_format =
        ctx.c("DICTATE_CORRECT_FORMAT", "1") != "0" && ctx.c("DICTATE_LOCAL_FORMAT", "1") == "1";
    text = text::format_code_spans(&text, local_format);

    // Style last: the blocklist above matches whisper's own wording.
    text = text::restyle(&text, ctx.c("DICTATE_STYLE", "0") == "1", &ctx.terms());
    if text.trim().is_empty() {
        if let Some(e) = entry {
            ctx.history.set_status(e, "no-speech");
        }
        return Ok(TextOutcome::NoSpeech);
    }
    if let Some(e) = entry {
        ctx.history.save_text(e, &text, "transcript.txt");
        ctx.history.set_status(e, "ready");
    }
    ctx.mark("text_ready");
    Ok(TextOutcome::Ready { raw, text })
}

enum FinalTranscribe {
    /// Inside `dictate-daemon`: call the resident model directly in memory.
    InProcess(std::sync::Arc<daemon::FinalModel>),
    /// In CLI `stop`/`replay`/`segbench`: ask the resident daemon over its socket.
    Daemon(Box<Paths>),
}

/// The final pass after capture: resident `transcribe.cpp` model (e.g. Cohere
/// Transcribe 2.0), ElevenLabs, or whisper, then optional correction. The
/// daemon also runs it while you pause, so a dictation that ends in a pause
/// is ready the moment the key comes up (`EarlyPass`).
pub struct FinalPass {
    whisper: WhisperConfig,
    /// `DICTATE_FINAL=transcribe`: resident offline `transcribe.cpp` model
    /// (e.g. Cohere Transcribe 2.0); whisper stays the fallback on failure.
    /// Also set as the fallback for `scribe` (`Ctx::uses_final_model`).
    transcribe: Option<(FinalTranscribe, String, String)>,
    /// `DICTATE_FINAL=elevenlabs`: recognize with ElevenLabs instead of
    /// whisper; `transcribe`, then whisper, take over when a request fails.
    scribe: Option<std::result::Result<crate::elevenlabs::Scribe, String>>,
    /// Daemon socket context for routing `dictate stop`'s ElevenLabs call over
    /// `dictate-daemon`'s warm HTTP/TLS pool (`None` inside the daemon itself).
    scribe_daemon: Option<(Paths, String, Vec<String>)>,
    /// `None`: correction is off; `Err`: on but unusable (missing key).
    corrector: Option<std::result::Result<Corrector, String>>,
    /// Set to `true` if the `DICTATE_FINAL` recognizer failed on this clip and another was used.
    fallback_used: std::sync::atomic::AtomicBool,
    log: PathBuf,
    scratch: PathBuf,
    min_peak: f64,
}

/// What the daemon recognized during the pauses: the whole dictation when
/// the last pause was its end, or (`DICTATE_INCREMENTAL`) the segments
/// before the last cut, leaving `stop` only the audio after `until`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub struct EarlyPass {
    pub raw: String,
    /// The correction of `clean`, used only if the final text still matches
    /// `clean` when correction comes up (nothing rewrote it in between).
    pub clean: String,
    pub corrected: Option<String>,
    /// The endpoint that made `corrected` (see `Corrected::via`).
    #[serde(default)]
    pub corrected_by: Option<String>,
    /// Samples covered: `None` (or the clip length) when the pass covers the
    /// whole clip, else `stop` recognizes `samples[until..]` and appends it.
    #[serde(default)]
    pub until: Option<usize>,
    /// Pause segments recognized (incremental passes only).
    #[serde(default)]
    pub segments: usize,
    /// Present when `openai-live` produced this transcript: `commit -> completed` ms.
    #[serde(default)]
    pub live_ms: Option<f64>,
}

impl FinalPass {
    /// `purpose` labels its paid requests in the usage log: `early` for the
    /// daemon's pause passes, `final` after release.
    pub fn new(ctx: &Ctx, purpose: &'static str) -> Self {
        Self::with_engine(ctx, purpose, None)
    }

    /// Same as [`Self::new`], optionally attaching the daemon's resident
    /// in-process `FinalModel` so pause/edit passes avoid socket/WAV I/O.
    pub fn with_engine(
        ctx: &Ctx,
        purpose: &'static str,
        model: Option<std::sync::Arc<daemon::FinalModel>>,
    ) -> Self {
        let meter = crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, purpose);
        let lang = ctx.c("DICTATE_LANG", "auto");
        let mut whisper = WhisperConfig::new(
            &ctx.server(), &ctx.model(),
            &lang, &ctx.c("DICTATE_PROMPT", ""),
            ctx.c("DICTATE_THREADS", "8").parse().unwrap_or(8));
        if ctx.c("DICTATE_VAD", "0") == "1" {
            let vm = ctx.vad_model();
            if Path::new(&vm).exists() {
                whisper.vad_model = Some(vm);
                whisper.vad_threshold = ctx.c("DICTATE_VAD_THRESHOLD", "0.5");
            }
        }
        let recent_context = ctx.correction_context();
        let corrector = (ctx.c("DICTATE_CORRECT", "0") == "1")
            .then(|| Corrector::from_config(&ctx.cfg, &ctx.terms())
                .map(|c| Corrector { meter: Some(meter.clone()), recent_context, ..c })
                .map_err(|e| format!("{e:#}")));
        let final_mode = ctx.c("DICTATE_FINAL", "whisper");
        let in_daemon = model.is_some() || purpose != "final";
        let transcribe = ctx.uses_final_model().then(|| {
            let backend = match model {
                Some(model) => FinalTranscribe::InProcess(model),
                None => FinalTranscribe::Daemon(Box::new(ctx.paths.clone())),
            };
            (backend, lang, ctx.final_style())
        });
        let terms_for_scribe = (final_mode == "elevenlabs").then(|| ctx.terms());
        let screen_for_scribe = (final_mode == "elevenlabs").then(|| ctx.screen_terms().to_vec());
        let scribe = (final_mode == "elevenlabs").then(|| {
            crate::elevenlabs::Scribe::from_config(
                &ctx.cfg,
                terms_for_scribe.as_deref().unwrap_or(""),
                screen_for_scribe.as_deref().unwrap_or(&[]),
            )
            .map(|mut s| {
                s.meter = Some(meter.clone());
                s
            })
            .map_err(|e| format!("{e:#}"))
        });
        let scribe_daemon = (!in_daemon && final_mode == "elevenlabs").then(|| {
            (
                ctx.paths.clone(),
                terms_for_scribe.unwrap_or_default(),
                screen_for_scribe.unwrap_or_default(),
            )
        });
        Self {
            whisper,
            transcribe,
            scribe,
            scribe_daemon,
            corrector,
            fallback_used: std::sync::atomic::AtomicBool::new(false),
            log: ctx.log.clone(),
            scratch: ctx.paths.datadir.clone(),
            min_peak: ctx.c("DICTATE_MIN_PEAK", "-45").parse().unwrap_or(-45.0),
        }
    }

    pub fn used_fallback(&self) -> bool {
        self.fallback_used.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Recognize an on-disk mono16 WAV (optionally starting at `from_sample`),
    /// avoiding a scratch WAV rewrite when delegating to the resident daemon.
    pub fn recognize_wav(
        &self,
        wav: &Path,
        from_sample: usize,
        samples: &[i16],
        context: Option<&str>,
    ) -> Result<String> {
        if let (Some(Ok(scribe)), Some((paths, terms, screen))) = (&self.scribe, &self.scribe_daemon) {
            if let Some(res) = daemon::request_elevenlabs(
                paths,
                wav,
                from_sample,
                terms,
                screen,
                scribe.timeout(),
            ) {
                match res {
                    Ok(text) => return Ok(text),
                    Err(e) => {
                        append_log(
                            &self.log,
                            &format!("note: elevenlabs failed, using the local fallback: {e:#}"),
                        );
                        self.fallback_used.store(true, std::sync::atomic::Ordering::Relaxed);
                        return self.recognize_after_scribe(samples, context);
                    }
                }
            }
        }
        if let (None, Some((FinalTranscribe::Daemon(paths), lang, style))) = (&self.scribe, &self.transcribe) {
            match daemon::request_transcribe(paths, wav, from_sample, lang, style) {
                Some(Ok(text)) => return Ok(text),
                Some(Err(e)) => append_log(
                    &self.log,
                    &format!("note: daemon final transcribe failed, using whisper: {e:#}"),
                ),
                None => append_log(
                    &self.log,
                    "note: daemon final transcribe unavailable, using whisper",
                ),
            }
            return self.recognize_fallback(samples, context);
        }
        self.recognize(samples, context)
    }

    /// Whisper's text for 16 kHz mono samples. Long clips go in pieces cut
    /// at pauses (see `wav::WHISPER_PIECE_SECS`), and silent pieces are
    /// skipped: whisper invents "Thank you." for silence.
    pub fn whisper(&self, samples: &[i16]) -> Result<String> {
        self.recognize(samples, None)
    }

    /// Recognize a segment of 16 kHz mono samples. Uses ElevenLabs or the
    /// resident `transcribe.cpp` model when configured, in that order,
    /// falling back to whisper on failure.
    pub fn recognize(&self, samples: &[i16], context: Option<&str>) -> Result<String> {
        if let Some(scribe) = &self.scribe {
            let res = scribe.as_ref().map_err(|e| anyhow::anyhow!("{e}")).and_then(|s| s.transcribe(samples));
            match res {
                Ok(text) => return Ok(text),
                Err(e) => append_log(&self.log, &format!("note: elevenlabs failed, using the local fallback: {e:#}")),
            }
            self.fallback_used.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.recognize_after_scribe(samples, context)
    }

    fn recognize_after_scribe(&self, samples: &[i16], context: Option<&str>) -> Result<String> {
        if let Some((backend, lang, style)) = &self.transcribe {
            let res = match backend {
                FinalTranscribe::InProcess(model) => Some(model.transcribe(samples, lang, style)),
                FinalTranscribe::Daemon(paths) => {
                    use std::sync::atomic::{AtomicU64, Ordering};
                    static REQ: AtomicU64 = AtomicU64::new(0);
                    let n = REQ.fetch_add(1, Ordering::Relaxed);
                    let tmp = self.scratch.join(format!(
                        "dictate-final-{}-{n}.wav",
                        std::process::id()
                    ));
                    if wav::write_mono16(&tmp, samples).is_ok() {
                        let out = daemon::request_transcribe(paths, &tmp, 0, lang, style);
                        let _ = std::fs::remove_file(&tmp);
                        out
                    } else {
                        None
                    }
                }
            };
            match res {
                Some(Ok(text)) => return Ok(text),
                Some(Err(e)) => append_log(
                    &self.log,
                    &format!("note: final transcribe failed, using whisper: {e:#}"),
                ),
                None => append_log(
                    &self.log,
                    "note: final transcribe unavailable, using whisper",
                ),
            }
        }
        self.recognize_fallback(samples, context)
    }

    fn recognize_fallback(&self, samples: &[i16], context: Option<&str>) -> Result<String> {
        if self.transcribe.is_some() {
            self.fallback_used
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        static PIECE: AtomicU64 = AtomicU64::new(0);
        let pieces = wav::split_at_pauses(samples, wav::WHISPER_PIECE_SECS);
        let single = pieces.len() == 1;
        let mut texts: Vec<String> = Vec::new();
        for range in pieces {
            if !single && is_silence(Some(wav::peak_db(&samples[range.clone()])), self.min_peak) {
                continue;
            }
            let n = PIECE.fetch_add(1, Ordering::Relaxed);
            let piece = self.scratch.join(format!("dictate-piece-{}-{n}.wav", std::process::id()));
            wav::write_mono16(&piece, &samples[range])?;
            let text = match context {
                None => transcribe::transcribe_whisper(&piece, &self.whisper, &self.log),
                Some(before) => {
                    let before = texts.iter().fold(before.to_string(), |a, t| crate::segment::join(&a, &text::clean_whisper_text(t)));
                    let cfg = WhisperConfig {
                        prompt: crate::segment::prompt_with_context(&self.whisper.prompt, &before),
                        ..self.whisper.clone()
                    };
                    transcribe::transcribe_whisper(&piece, &cfg, &self.log)
                }
            };
            let _ = std::fs::remove_file(&piece);
            texts.push(text?);
        }
        Ok(texts.join(" "))
    }

    /// `None` when correction is off.
    pub fn correct(&self, text: &str) -> Option<Result<crate::correct::Corrected>> {
        Some(match self.corrector.as_ref()? {
            Ok(c) => c.correct_via(text),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        })
    }
}

/// Where the daemon leaves an early pass for `stop`.
pub fn early_pass_path(paths: &Paths) -> PathBuf {
    paths.datadir.join("dictate-early.json")
}

/// Optional experimental ffmpeg filter chain (bash `$FILTER`); empty default.
fn apply_filter(wav: &Path, out: &Path, filter: &str, log: &Path) -> bool {
    let logfile = std::fs::OpenOptions::new().create(true).append(true).open(log).ok();
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(wav)
        .args(["-af", filter, "-c:a", "pcm_s16le", "-y"])
        .arg(out);
    if let Some(f) = logfile {
        cmd.stderr(f);
    } else {
        cmd.stderr(std::process::Stdio::null());
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

fn ffprobe_duration(wav: &Path) -> f64 {
    std::process::Command::new("ffprobe")
        .args(["-v", "quiet", "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(wav)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0.0)
}

/// Legacy LLM cleanup: any failure returns the raw text unchanged.
fn llm_cleanup(ctx: &Ctx, raw: &str) -> String {
    let url = ctx.cfg.get("DICTATE_LLM_URL").unwrap_or("");
    let model = ctx.cfg.get("DICTATE_LLM_MODEL").unwrap_or("");
    let key = ctx.cfg.get("DICTATE_LLM_KEY").unwrap_or("");
    let prompt = ctx.c("DICTATE_PROMPT", "");
    let timeout = ctx.c("DICTATE_LLM_TIMEOUT", "15");
    let body = serde_json::json!({
        "model": model, "temperature": 0.0, "max_tokens": 2048,
        "thinking": {"type": "enabled", "effort": "low"},
        "messages": [
            {"role": "system", "content": format!("You fix speech-to-text transcripts of a software developer dictating. Correct misrecognized technical terms, fix spelling and punctuation. Only change a word when you are CERTAIN it is a misrecognition of known vocabulary or an obvious speech-to-text error; otherwise copy it exactly. Project-specific terms and names are usually correct - do not fix them. Never change the wording, never add or remove content, never answer or comment. Output ONLY the corrected text, nothing else. Known vocabulary: {prompt}")},
            {"role": "user", "content": raw}
        ]
    });
    // Payload via stdin (`-d @-`, like bash): long dictations must not
    // ride argv (ARG_MAX), and the body has no business in `ps`. (Bash
    // already exposes the key header on argv; we keep that parity.)
    let out = (|| {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new("curl")
            .args(["-sf", "--connect-timeout", "2", "--max-time", &timeout, url])
            .args(["-H", &format!("Authorization: Bearer {key}"), "-H", "Content-Type: application/json"])
            .args(["-d", "@-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        child.stdin.as_mut()?.write_all(body.to_string().as_bytes()).ok()?;
        drop(child.stdin.take());
        child.wait_with_output().ok()
    })();
    let Some(out) = out else {
        append_log(&ctx.log, "note: llm cleanup failed/timed out, keeping raw text");
        return raw.to_string();
    };
    if !out.status.success() {
        append_log(&ctx.log, "note: llm cleanup failed/timed out, keeping raw text");
        return raw.to_string();
    }
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(_) => {
            append_log(&ctx.log, "note: llm cleanup failed/timed out, keeping raw text");
            return raw.to_string();
        }
    };
    match v.pointer("/choices/0/message/content").and_then(|c| c.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            append_log(&ctx.log, "note: llm cleanup failed/timed out, keeping raw text");
            raw.to_string()
        }
    }
}

// ------------------------------------------------------------------- retry

/// `dictate retry [id]`: deliver a saved transcript (bash `history_retry`).
pub fn cmd_retry(ctx: &Ctx, id: Option<&str>) -> Result<()> {
    let entry = match id {
        Some(wanted) => ctx.history.resolve(wanted)
            .map_err(|_| anyhow::anyhow!("dictate: history entry not found or prefix is ambiguous: {wanted}"))?,
        None => ctx.history.latest_with_transcript()?,
    };
    let text = std::fs::read_to_string(entry.join("transcript.txt"))
        .context("dictate: no saved transcript found; use 'dictate history' and 'dictate show ID'")?;
    // The file ends in a newline, which a shell would take as Enter.
    let text = text.trim_end().to_string();
    if text.trim().is_empty() {
        anyhow::bail!("dictate: no saved transcript found; use 'dictate history' and 'dictate show ID'");
    }
    if ctx.c("DICTATE_NOTYPE", "0") == "1" {
        ctx.clipboard().set(&text)?;
        notify(ctx, "\u{1f4cb} recovered dictation", &text,
            ctx.c("DICTATE_OSD_DONE_MS", "1000").parse().unwrap_or(1000));
    } else {
        let outcome = deliver_with(ctx, &text, None, true);
        record_learning_delivery(
            ctx,
            &entry,
            &text,
            outcome.destination,
            outcome.ending,
            outcome.x.as_ref(),
            true,
        );
    }
    println!("retried {}", entry.file_name().and_then(|n| n.to_str()).unwrap_or("?"));
    Ok(())
}

// ------------------------------------------------------------------ toggle

pub fn cmd_toggle(ctx: &Ctx) -> Result<()> {
    if state::read_live_pid(&ctx.paths.pidfile).is_some()
        || daemon::request(&ctx.paths, "status").as_deref() == Some("recording")
    {
        cmd_stop(ctx)
    } else {
        cmd_start(ctx, false)
    }
}

// ------------------------------------------------------- preview worker

/// Hidden `preview-worker` subprocess: live transcript while recording.
/// Ports `preview_loop` + gate wiring. Sequential requests only; stops when
/// the pidfile disappears or after 180s. Timing TSV rewritten at startup.
pub fn run_preview_worker(ctx: &Ctx) -> Result<()> {
    use crate::preview::{format_timing_row, EnergyGate, TIMING_HEADER};
    use std::io::Write;
    let _ = std::fs::write(&ctx.paths.preview_timing, TIMING_HEADER);
    let interval: f64 = ctx.c("DICTATE_STREAM_INTERVAL", "0").parse().unwrap_or(0.0);
    let pause: f64 = ctx.c("DICTATE_STREAM_PAUSE", "0.005").parse().unwrap_or(0.005);
    let gate_enabled = ctx.c("DICTATE_STREAM_GATE", "1") == "1";
    let gate_db: f32 = ctx.c("DICTATE_STREAM_GATE_DB", "-48").parse().unwrap_or(-48.0);
    let mut gate = EnergyGate::new(ctx.channels(), ctx.chan(), gate_db)
        .unwrap_or_else(|_| EnergyGate::new(1, 0, gate_db).unwrap());
    let mut file_offset: u64 = 0;
    let mut last = String::new();
    let mut previous = 0.0f64;
    let deadline = now_unix() + 180.0;
    let mut tick_started = now_unix();
    let server = ctx.server();
    let lang = ctx.c("DICTATE_LANG", "auto");
    let prompt = ctx.c("DICTATE_PROMPT", "");
    let style = ctx.c("DICTATE_STYLE", "0") == "1";
    let max_ms = ctx.max_secs() * 1000;

    let row = |started: f64, prep: f64, req: f64, fin: f64, gap: f64, updated: bool, status: &str| {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&ctx.paths.preview_timing) {
            let _ = f.write_all(format_timing_row(started, prep, req, fin, gap, updated, status).as_bytes());
        }
    };

    while now_unix() < deadline {
        // Cadence: optional start-to-start target, else pause-after-work.
        let delay = if interval != 0.0 {
            (interval - (now_unix() - tick_started)).max(pause).max(0.0)
        } else {
            pause.max(0.0)
        };
        if delay > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(delay));
        }
        if !ctx.paths.pidfile.exists() {
            break;
        }
        // Energy gate with its own 40ms quiet poll (preview_gate.py parity):
        // silence waits here without consuming the start-to-start interval.
        if gate_enabled && !wait_for_voice(ctx, &mut gate, &mut file_offset, deadline) {
            break;
        }
        if !ctx.paths.pidfile.exists() {
            break;
        }
        tick_started = now_unix();
        if std::fs::metadata(&ctx.paths.raw).map(|m| m.len() == 0).unwrap_or(true) {
            continue;
        }
        // Copy first: the recorder keeps appending; ffmpeg must not read a
        // torn final frame from the growing file.
        let snap = ctx.paths.datadir.join("dictate-preview.pcm");
        let wav = ctx.paths.datadir.join("dictate-preview.wav");
        let t0 = now_unix();
        let prepared_ok = std::fs::copy(&ctx.paths.raw, &snap).is_ok()
            && ctx.audio().mono16_with_channels(&snap, &wav, ctx.chan(), ctx.channels(), &ctx.log).is_ok();
        let t1 = now_unix();
        if !prepared_ok {
            let gap = if previous > 0.0 { (t0 - previous) * 1000.0 } else { 0.0 };
            row(t0, (t1 - t0) * 1000.0, 0.0, 0.0, gap, false, "prepare_error");
            previous = t0;
            continue;
        }
        let out = std::process::Command::new("curl")
            .args(["-sf", "--connect-timeout", "1", "--max-time", "5",
                &format!("{server}/inference"),
                "-F", &format!("file=@{}", wav.display()),
                "-F", "response_format=json",
                "--form-string", &format!("language={lang}"),
                "--form-string", &format!("prompt={prompt}")])
            .output();
        let t2 = now_unix();
        let mut txt = match out {
            Ok(o) if o.status.success() => {
                transcribe::parse_inference_text(&String::from_utf8_lossy(&o.stdout))
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                    .unwrap_or_default()
            }
            _ => {
                let gap = if previous > 0.0 { (t0 - previous) * 1000.0 } else { 0.0 };
                row(t0, (t1 - t0) * 1000.0, (t2 - t1) * 1000.0, 0.0, gap, false, "request_error");
                previous = t0;
                continue;
            }
        };
        txt = txt.trim().to_string();
        if !txt.is_empty() {
            txt = text::restyle(&txt, style, &prompt);
        }
        let t3 = now_unix();
        let mut updated = false;
        if !txt.is_empty() && txt != last {
            notify(ctx, &format!("\u{1f3a4} {txt}"), "", max_ms);
            last = txt;
            updated = true;
        }
        let gap = if previous > 0.0 { (t0 - previous) * 1000.0 } else { 0.0 };
        row(t0, (t1 - t0) * 1000.0, (t2 - t1) * 1000.0, (t3 - t2) * 1000.0, gap, updated, "ok");
        previous = t0;
    }
    Ok(())
}

/// Block (40ms polls) until the energy gate fires, the recording ends, or
/// the deadline passes. Truncation (recorder restarted under us) resets both
/// the file offset and the gate's voice/settle state, so a pending settle
/// can never fire on the new file. Mirrors `preview_gate.py`'s inner loop.
fn wait_for_voice(
    ctx: &Ctx,
    gate: &mut crate::preview::EnergyGate,
    file_offset: &mut u64,
    deadline: f64,
) -> bool {
    loop {
        if !ctx.paths.pidfile.exists() || now_unix() >= deadline {
            return false;
        }
        let end = std::fs::metadata(&ctx.paths.raw).map(|m| m.len()).unwrap_or(0);
        if end < *file_offset {
            *file_offset = 0;
            gate.reset();
        }
        let frame_bytes = (ctx.channels() as u64) * 2;
        // Bound catch-up work to the last 2s (96000 frames at 48kHz).
        let start = (*file_offset).max(end.saturating_sub(96000 * frame_bytes));
        let samples = bytes_to_i16(&read_range(&ctx.paths.raw, start, end));
        *file_offset = end;
        if gate.scan(&samples, now_unix()) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(0.04));
    }
}

fn read_range(path: &Path, start: u64, end: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    if end <= start {
        return vec![];
    }
    let Ok(mut f) = std::fs::File::open(path) else { return vec![] };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return vec![];
    }
    let mut buf = vec![0u8; (end - start) as usize];
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => break,
        }
    }
    buf.truncate(got);
    buf
}

fn bytes_to_i16(data: &[u8]) -> Vec<i16> {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_silence_gates() {
        assert!(is_too_short(0.49));
        assert!(!is_too_short(0.5));
        assert!(is_silence(Some(-50.0), -45.0));
        assert!(!is_silence(Some(-40.0), -45.0));
        assert!(!is_silence(None, -45.0));
    }

    #[test]
    fn uid_and_overlay_path_sane() {
        let uid = uid_string();
        assert!(!uid.is_empty());
        assert!(uid.chars().all(|c| c.is_ascii_digit()), "{uid}");
        assert!(overlay_state_path(Path::new("/tmp")).ends_with("state.json"));
    }

    #[test]
    fn server_up_checks_http_liveness_in_process() {
        use std::io::{Read, Write};
        assert!(!server_up(""));

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        assert!(!server_up(&closed_url));

        for status in ["200 OK", "404 Not Found"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = conn.read(&mut buf);
                let _ = write!(conn, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            });
            assert!(server_up(&url), "expected server_up true for {status}");
        }
    }

    #[test]
    fn history_bounds_come_from_merged_config() {
        use crate::config::{Env, load_from_env};
        use crate::paths::Paths;
        let tmp = tempfile::tempdir().unwrap();
        // Config-file values (not process env) must drive prune bounds.
        let mut env = Env::with_vars([
            ("DICTATE_HISTORY_DAYS".into(), "7".into()),
            ("DICTATE_HISTORY_MAX".into(), "11".into()),
        ]);
        env.xdg_config_home = Some(tmp.path().to_string_lossy().into_owned());
        env.home = Some(tmp.path().to_string_lossy().into_owned());
        let cfg = load_from_env(&env).unwrap();
        let paths = Paths {
            rundir: tmp.path().into(),
            datadir: tmp.path().join("d"),
            state_dir: tmp.path().join("s"),
            history_dir: tmp.path().join("h"),
            history_enabled: true,
            pidfile: tmp.path().join("p"),
            startfile: tmp.path().join("st"),
            wav: tmp.path().join("w"),
            wav_proc: tmp.path().join("wp"),
            raw: tmp.path().join("r"),
            log: tmp.path().join("l"),
            release_timing: tmp.path().join("rt"),
            preview_timing: tmp.path().join("pt"),
            preview_pidfile: tmp.path().join("pp"),
            modefile: tmp.path().join("m"),
        };
        let ctx = Ctx::new(cfg, paths, true).unwrap();
        assert_eq!(ctx.history.max_days, 7);
        assert_eq!(ctx.history.max_entries, 11);
        // Unusable storage degrades to disabled, never fatal.
        let empty = crate::config::Env::default();
        let ctx2 = Ctx::new(
            load_from_env(&empty).unwrap(),
            Paths::resolve(&empty).unwrap(),
            false,
        )
        .unwrap();
        assert!(!ctx2.history.enabled);
    }
}
