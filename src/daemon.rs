//! Resident streaming engine. `dictate daemon` keeps the Nemotron streaming
//! model loaded and warm (the first load compiles Vulkan shaders, which takes
//! seconds) and owns the mic while recording, publishing the committed text
//! and the still-revisable tentative tail to the overlay as you speak.
//! Committed text only ever grows, so words on screen never flip back.
//!
//! `start`/`stop` reach it over a unix socket and fall back to the
//! per-process pipeline (whisper snapshot preview) when it is not running.
//! On `stop` it writes the clip to `Paths::wav`, and the `stop` process runs
//! the final pass (whisper, optional correction) and delivers, since it has
//! the X session that typing and the clipboard need.
//!
//! While you pause mid-recording it already runs that final pass
//! (`EarlyWorker`): by default only on the audio since the previous pause
//! (`segment`), else on all the audio so far. `stop` then replies
//! `ok <seconds> early` and leaves the result at `early_pass_path`: if the
//! pause was the end the stop process only has to paste, otherwise it
//! recognizes just the audio after the last cut.
//!
//! Protocol, one request line and one reply line:
//!   start  -> ok | busy | error <why>
//!   stop   -> ok <seconds> [early] | idle | error <why>
//!   cancel -> ok | idle    (the recording is discarded)
//!   edit-start, edit-end -> ok | idle
//!   status -> recording | idle
//!
//! Mid-dictation edit: between `edit-start` and `edit-end` you speak an
//! instruction about what you dictated so far ("no, make that Tuesday").
//! At `edit-end` the audio before it and the instruction are cut off the
//! recording; in the background whisper recognizes both and the correction
//! model applies the instruction (`Corrector::edit`), and the result is the
//! fixed start of the dictation (the "base"), shown on the overlay. The live
//! stream and pause passes start over on the audio after the cut. `stop`
//! leaves the base at `edit_base_path` for the stop process to put in front
//! of what it recognizes.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use transcribe_cpp::{
    Model, ParakeetStreamOptions, RunOptions, Session, SessionOptions, StreamExtension,
    StreamOptions, TimestampKind, TranscriptStyle,
};

use crate::overlay::{JsonFileOverlay, OverlayBackend, OverlayMessage, Phase};
use crate::paths::Paths;
use crate::pipeline::{append_log, early_pass_path, now_unix, Ctx, EarlyPass, FinalPass};
use crate::wav::{self, RATE};

/// Audio per `feed`: 160 ms, the model's native step at right context 1.
const CHUNK_MS: usize = 160;

pub fn socket_path(paths: &Paths) -> PathBuf {
    paths.rundir.join("dictate-daemon.sock")
}

/// The clip so far as mono PCM, for the overlay's level meter. It outlives a
/// daemon that dies or fails mid-recording, so those words are not lost.
fn clip_path(paths: &Paths) -> PathBuf {
    paths.rundir.join("dictate-stream.pcm")
}

/// Moves the clip an ended or failed daemon left behind to the wav `to`;
/// false when there is none. Only call this when no daemon is recording.
pub fn save_unfinished_clip(paths: &Paths, to: &Path) -> Result<bool> {
    let clip = clip_path(paths);
    let Ok(bytes) = std::fs::read(&clip) else { return Ok(false) };
    let samples: Vec<i16> = bytes.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)).collect();
    if !samples.is_empty() {
        wav::write_mono16(to, &samples)?;
    }
    let _ = std::fs::remove_file(&clip);
    Ok(!samples.is_empty())
}

/// Sends one request; `None` when no daemon is listening.
pub fn request(paths: &Paths, line: &str) -> Option<String> {
    let mut s = UnixStream::connect(socket_path(paths)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    writeln!(s, "{line}").ok()?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).ok()?;
    Some(reply.trim().to_string())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CorrectReq {
    text: String,
    terms: String,
    #[serde(default)]
    recent_context: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CorrectReply {
    #[serde(default)]
    ok: Option<crate::correct::Corrected>,
    #[serde(default)]
    err: Option<String>,
}

/// Asks the resident daemon to run LLM correction over its warm HTTP/TLS
/// connection pool. Returns `None` if the daemon is unavailable (or an older
/// build that does not understand `correct`), so the caller falls back to
/// running `Corrector` in-process.
pub fn request_correct(
    paths: &Paths,
    text: &str,
    terms: &str,
    recent_context: &[String],
    timeout: Duration,
) -> Option<Result<crate::correct::Corrected>> {
    let payload = serde_json::to_string(&CorrectReq {
        text: text.to_string(),
        terms: terms.to_string(),
        recent_context: recent_context.to_vec(),
    })
    .ok()?;
    let mut s = UnixStream::connect(socket_path(paths)).ok()?;
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_read_timeout(Some(timeout.saturating_add(Duration::from_secs(5))));
    writeln!(s, "correct {payload}").ok()?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).ok()?;
    let parsed: CorrectReply = serde_json::from_str(reply.trim()).ok()?;
    if let Some(c) = parsed.ok {
        return Some(Ok(c));
    }
    parsed.err.map(|e| Err(anyhow::anyhow!("{e}")))
}

fn handle_correct_request(mut conn: UnixStream, ctx: Ctx, req: CorrectReq) {
    let meter = crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, "final");
    let res = crate::correct::Corrector::from_config(&ctx.cfg, &req.terms)
        .map(|c| crate::correct::Corrector {
            meter: Some(meter),
            recent_context: req.recent_context,
            ..c
        })
        .and_then(|c| c.correct_via(&req.text));
    let reply = match res {
        Ok(c) => CorrectReply { ok: Some(c), err: None },
        Err(e) => CorrectReply { ok: None, err: Some(format!("{e:#}")) },
    };
    if let Ok(json) = serde_json::to_string(&reply) {
        let _ = writeln!(conn, "{json}");
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ElevenLabsReq {
    wav: String,
    #[serde(default)]
    from_sample: usize,
    terms: String,
    #[serde(default)]
    screen_terms: Vec<String>,
}

/// Asks the resident daemon to run ElevenLabs Scribe over its warm HTTP/TLS
/// connection pool. Returns `None` if the daemon is unavailable (or an older
/// build that does not understand `elevenlabs`), so the caller falls back to
/// running `Scribe` in-process.
pub fn request_elevenlabs(
    paths: &Paths,
    wav: &Path,
    from_sample: usize,
    terms: &str,
    screen_terms: &[String],
    timeout: Duration,
) -> Option<Result<String>> {
    let payload = serde_json::to_string(&ElevenLabsReq {
        wav: wav.display().to_string(),
        from_sample,
        terms: terms.to_string(),
        screen_terms: screen_terms.to_vec(),
    })
    .ok()?;
    let mut s = UnixStream::connect(socket_path(paths)).ok()?;
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_read_timeout(Some(timeout.saturating_add(Duration::from_secs(5))));
    writeln!(s, "elevenlabs {payload}").ok()?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).ok()?;
    let parsed: TranscribeReply = serde_json::from_str(reply.trim()).ok()?;
    if let Some(text) = parsed.ok {
        return Some(Ok(text));
    }
    parsed.err.map(|e| Err(anyhow::anyhow!("{e}")))
}

fn handle_elevenlabs_request(mut conn: UnixStream, ctx: Ctx, req: ElevenLabsReq) {
    let meter = crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, "final");
    let res = wav::read_mono16(Path::new(&req.wav)).and_then(|samples| {
        if req.from_sample >= samples.len() {
            return Ok(String::new());
        }
        let mut scribe = crate::elevenlabs::Scribe::from_config(&ctx.cfg, &req.terms, &req.screen_terms)?;
        scribe.meter = Some(meter);
        scribe.transcribe(&samples[req.from_sample..])
    });
    let reply = match res {
        Ok(text) => TranscribeReply { ok: Some(text), err: None },
        Err(e) => TranscribeReply { ok: None, err: Some(format!("{e:#}")) },
    };
    if let Ok(json) = serde_json::to_string(&reply) {
        let _ = writeln!(conn, "{json}");
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TranscribeReq {
    wav: String,
    #[serde(default)]
    from_sample: usize,
    #[serde(default)]
    language: String,
    #[serde(default)]
    style: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TranscribeReply {
    #[serde(default)]
    ok: Option<String>,
    #[serde(default)]
    err: Option<String>,
}

/// Maps `DICTATE_FINAL_STYLE` (`clean` | `verbatim` | `default`) to `transcribe-cpp`.
pub fn parse_transcript_style(style: &str) -> TranscriptStyle {
    match style.trim().to_ascii_lowercase().as_str() {
        "clean" => TranscriptStyle::Clean,
        "verbatim" => TranscriptStyle::Verbatim,
        _ => TranscriptStyle::Default,
    }
}

/// Resident offline final-pass recognizer (e.g. Cohere Transcribe 2.0) kept
/// warm in VRAM inside `dictate-daemon`, shared by in-process pause/edit passes
/// and non-blocking `transcribe <json>` socket requests from `dictate stop`.
pub struct FinalEngine {
    session: Mutex<Session>,
    model_path: PathBuf,
    arch: String,
    backend: String,
}

impl FinalEngine {
    pub fn load(model_path: &Path, lang: &str, style: &str, n_threads: Option<i32>) -> Result<Self> {
        let model = Model::load(model_path)
            .with_context(|| format!("loading final model {}", model_path.display()))?;
        let arch = model.arch().to_string();
        let backend = model.backend().to_string();
        let threads = n_threads.unwrap_or_else(|| default_final_threads(&backend));
        let mut session = model.session_with(&SessionOptions {
            n_threads: threads,
            ..Default::default()
        })?;
        let lang_opt = (!lang.is_empty() && lang != "auto").then(|| lang.to_string());
        let style_val = parse_transcript_style(style);
        // Compile Vulkan encoder/decoder pipelines across short, medium, and
        // long duration buckets at startup so the first real dictation hits
        // steady-state ~40-100 ms instead of a multi-second shader JIT spike.
        let opts = RunOptions {
            language: lang_opt,
            timestamps: TimestampKind::None,
            transcript_style: style_val,
            ..Default::default()
        };
        for secs in [1.5_f64, 5.0, 12.0, 25.0] {
            let n = (RATE as f64 * secs) as usize;
            let silence = vec![0.0f32; n];
            let _ = session.run(&silence, &opts);
        }
        Ok(Self {
            session: Mutex::new(session),
            model_path: model_path.to_path_buf(),
            arch,
            backend,
        })
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    pub fn arch(&self) -> &str {
        &self.arch
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn transcribe(&self, samples: &[i16], lang: &str, style: &str) -> Result<String> {
        // Cohere Transcribe 2 rejects audio shorter than two frame hops (320 samples / 20 ms).
        if samples.len() < 320 {
            return Ok(String::new());
        }
        let pcm: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
        let opts = RunOptions {
            language: (!lang.is_empty() && lang != "auto").then(|| lang.to_string()),
            timestamps: TimestampKind::None,
            transcript_style: parse_transcript_style(style),
            ..Default::default()
        };
        let mut guard = self.session.lock().unwrap();
        let transcript = guard.run(&pcm, &opts)?;
        Ok(transcript.text)
    }
}

/// The resident offline model and when it loads. As the final recognizer it
/// loads when the daemon starts. As the ElevenLabs fallback it stays out of
/// VRAM until a request needs it: that request gets an error, so whisper takes
/// that one clip, and the model is loaded and kept for the next ones.
pub struct FinalModel {
    path: PathBuf,
    lang: String,
    style: String,
    threads: Option<i32>,
    log: PathBuf,
    asked: AtomicBool,
    engine: OnceLock<Option<FinalEngine>>,
}

impl FinalModel {
    /// `None` when the configuration has no use for the model.
    fn for_ctx(ctx: &Ctx) -> Option<Arc<Self>> {
        if !ctx.uses_final_model() {
            return None;
        }
        let model = Arc::new(Self {
            path: PathBuf::from(ctx.final_model()),
            lang: ctx.c("DICTATE_LANG", "auto"),
            style: ctx.final_style(),
            threads: configured_threads(ctx, "DICTATE_FINAL_THREADS"),
            log: ctx.log.clone(),
            asked: AtomicBool::new(false),
            engine: OnceLock::new(),
        });
        if ctx.c("DICTATE_FINAL", "whisper") == "transcribe" {
            model.start_loading();
        }
        Some(model)
    }

    /// In the background: it takes several times as long as the preview model
    /// and dictation can go on without it.
    fn start_loading(self: &Arc<Self>) {
        if self.asked.swap(true, Ordering::SeqCst) {
            return;
        }
        let model = Arc::clone(self);
        std::thread::spawn(move || {
            let t = Instant::now();
            let engine = FinalEngine::load(&model.path, &model.lang, &model.style, model.threads);
            let msg = match &engine {
                Ok(eng) => format!(
                    "dictate daemon: final {} ({}) on {} ready in {:.1}s",
                    eng.arch(),
                    model.path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                    eng.backend(),
                    t.elapsed().as_secs_f64()
                ),
                Err(e) => format!("dictate daemon: could not load final model {}: {e:#}", model.path.display()),
            };
            eprintln!("{msg}");
            if engine.is_err() {
                append_log(&model.log, &msg);
            }
            let _ = model.engine.set(engine.ok());
        });
    }

    pub fn transcribe(self: &Arc<Self>, samples: &[i16], lang: &str, style: &str) -> Result<String> {
        self.start_loading();
        match self.engine.get() {
            Some(Some(engine)) => engine.transcribe(samples, lang, style),
            Some(None) => anyhow::bail!("the final model could not be loaded"),
            None => anyhow::bail!("the final model is still loading"),
        }
    }

    fn status(&self) -> String {
        match self.engine.get() {
            Some(Some(eng)) => format!("ok {} ({} on {})", eng.model_path().display(), eng.arch(), eng.backend()),
            Some(None) => "none".to_string(),
            None if self.asked.load(Ordering::SeqCst) => "loading".to_string(),
            None => "on-demand".to_string(),
        }
    }
}

/// Asks the resident daemon to recognize `wav[from_sample..]` using its warm
/// in-VRAM final model (`DICTATE_FINAL=transcribe`). Returns `None` if no
/// daemon is running or it does not understand `transcribe`, so the caller can
/// fall back to Whisper.
pub fn request_transcribe(
    paths: &Paths,
    wav: &Path,
    from_sample: usize,
    language: &str,
    style: &str,
) -> Option<Result<String>> {
    let payload = serde_json::to_string(&TranscribeReq {
        wav: wav.display().to_string(),
        from_sample,
        language: language.to_string(),
        style: style.to_string(),
    })
    .ok()?;
    let mut s = UnixStream::connect(socket_path(paths)).ok()?;
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    writeln!(s, "transcribe {payload}").ok()?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).ok()?;
    let parsed: TranscribeReply = serde_json::from_str(reply.trim()).ok()?;
    if let Some(text) = parsed.ok {
        return Some(Ok(text));
    }
    parsed.err.map(|e| Err(anyhow::anyhow!("{e}")))
}

fn handle_transcribe_request(mut conn: UnixStream, model: Arc<FinalModel>, req: TranscribeReq) {
    let res = wav::read_mono16(Path::new(&req.wav)).and_then(|samples| {
        if req.from_sample >= samples.len() {
            return Ok(String::new());
        }
        model.transcribe(&samples[req.from_sample..], &req.language, &req.style)
    });
    let reply = match res {
        Ok(text) => TranscribeReply { ok: Some(text), err: None },
        Err(e) => TranscribeReply { ok: None, err: Some(format!("{e:#}")) },
    };
    if let Ok(json) = serde_json::to_string(&reply) {
        let _ = writeln!(conn, "{json}");
    }
}

fn stream_model(ctx: &Ctx) -> String {
    ctx.cfg.get("DICTATE_STREAM_MODEL").map(str::to_string).unwrap_or_else(|| {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{home}/.local/share/transcribe/nemotron-speech-streaming-en-0.6b-Q8_0.gguf")
    })
}

/// Default CPU threads for streaming preview: 1 when running on a GPU backend
/// (avoids spawning and hybrid-polling 8 worker threads per 160 ms chunk in
/// transcribe.cpp's RNN-T decoder), or 0 (library auto) on CPU-only systems.
fn default_stream_threads(backend: &str) -> i32 {
    if backend.eq_ignore_ascii_case("cpu") {
        0
    } else {
        1
    }
}

/// Default CPU threads for the resident offline final model: cap to 4 on GPU
/// backends so CPU-fallback ops (e.g. Cohere pre-encode depthwise convs) don't
/// starve interactive/game threads; 0 (library auto) on CPU-only systems.
fn default_final_threads(backend: &str) -> i32 {
    if backend.eq_ignore_ascii_case("cpu") {
        0
    } else {
        4
    }
}

fn configured_threads(ctx: &Ctx, key: &str) -> Option<i32> {
    ctx.cfg
        .get(key)
        .and_then(|v| v.trim().parse::<i32>().ok())
        .filter(|&n| n >= 0)
}

/// Lookahead of the streaming model: 0, 1, 6 or 13 frames (80, 160, 560,
/// 1120 ms). More lookahead is a little more accurate and that much slower.
fn right_context(ctx: &Ctx) -> i32 {
    ctx.cfg.get_or("DICTATE_STREAM_RIGHT", "1").parse().unwrap_or(1)
}

fn stream_options(right: i32) -> StreamOptions {
    StreamOptions {
        family: Some(StreamExtension::ParakeetStream(ParakeetStreamOptions {
            att_context_right: Some(right),
        })),
        ..Default::default()
    }
}

struct Recording {
    recorder: u32,
    _reload_lock: std::fs::File,
    /// `Paths::pidfile`, holding the recorder's pid while recording: the
    /// polybar clock reads its age to show (and flag stuck) recordings.
    pidfile: PathBuf,
    stop: Arc<OnceLock<Instant>>,
    wav: PathBuf,
    /// `clip_path`, deleted once `wav` holds the recording.
    clip: PathBuf,
    early_path: PathBuf,
    edit_base: PathBuf,
    /// Timestamp edit requests and retarget flags from the socket thread.
    signals: Arc<LiveSignals>,
    thread: JoinHandle<(Session, Result<Captured>)>,
}

/// The clip after the last edit, the pause pass that covers it if one
/// finished, and the edited text before it.
type Captured = (Vec<i16>, Option<EarlyPass>, Option<String>);
type EditMarks = Mutex<VecDeque<(Instant, bool)>>;

#[derive(Default)]
struct LiveSignals {
    edits: EditMarks,
    retarget: AtomicBool,
    divert: AtomicBool,
    cancelled: AtomicBool,
    /// The configured microphone is not connected.
    mic_missing: AtomicBool,
}

/// `dictate daemon`: serve until killed. `load_ctx` is called per recording,
/// so config edits apply to the next dictation without a restart.
pub fn run(load_ctx: &dyn Fn() -> Result<Ctx>) -> Result<()> {
    let ctx = load_ctx()?;
    let t = Instant::now();
    let model = Model::load(stream_model(&ctx)).with_context(|| format!("loading {}", stream_model(&ctx)))?;
    let stream_threads = configured_threads(&ctx, "DICTATE_STREAM_THREADS")
        .unwrap_or_else(|| default_stream_threads(&model.backend()));
    let mut session = Some(model.session_with(&SessionOptions {
        n_threads: stream_threads,
        ..Default::default()
    })?);
    warm_up(session.as_mut().unwrap(), right_context(&ctx))?;
    eprintln!(
        "dictate daemon: {} on {} (threads={stream_threads}) ready in {:.1}s",
        model.arch(),
        model.backend(),
        t.elapsed().as_secs_f64()
    );

    let final_model = FinalModel::for_ctx(&ctx);

    let sock = socket_path(&ctx.paths);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    let mut recording: Option<Recording> = None;
    let mut standby = Standby::spawn(&ctx);
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let mut line = String::new();
        if BufReader::new(&conn).read_line(&mut line).is_err() {
            continue;
        }
        let trimmed = line.trim();
        if let Some(payload) = trimmed.strip_prefix("transcribe ") {
            match serde_json::from_str::<TranscribeReq>(payload) {
                Ok(req) => match &final_model {
                    Some(model) => {
                        let model = Arc::clone(model);
                        std::thread::spawn(move || handle_transcribe_request(conn, model, req));
                        continue;
                    }
                    None => {
                        if let Ok(json) = serde_json::to_string(&TranscribeReply {
                            ok: None,
                            err: Some("the daemon has no final model".into()),
                        }) {
                            let _ = writeln!(conn, "{json}");
                        }
                        continue;
                    }
                },
                Err(e) => {
                    if let Ok(json) = serde_json::to_string(&TranscribeReply {
                        ok: None,
                        err: Some(format!("invalid transcribe request: {e}")),
                    }) {
                        let _ = writeln!(conn, "{json}");
                    }
                    continue;
                }
            }
        }
        if let Some(payload) = trimmed.strip_prefix("elevenlabs ") {
            match serde_json::from_str::<ElevenLabsReq>(payload) {
                Ok(req) => match load_ctx() {
                    Ok(c) => {
                        std::thread::spawn(move || handle_elevenlabs_request(conn, c, req));
                        continue;
                    }
                    Err(e) => {
                        if let Ok(json) = serde_json::to_string(&TranscribeReply {
                            ok: None,
                            err: Some(format!("{e:#}")),
                        }) {
                            let _ = writeln!(conn, "{json}");
                        }
                        continue;
                    }
                },
                Err(e) => {
                    if let Ok(json) = serde_json::to_string(&TranscribeReply {
                        ok: None,
                        err: Some(format!("invalid elevenlabs request: {e}")),
                    }) {
                        let _ = writeln!(conn, "{json}");
                    }
                    continue;
                }
            }
        }
        if let Some(payload) = trimmed.strip_prefix("correct ") {
            match serde_json::from_str::<CorrectReq>(payload) {
                Ok(req) => match load_ctx() {
                    Ok(c) => {
                        std::thread::spawn(move || handle_correct_request(conn, c, req));
                        continue;
                    }
                    Err(e) => {
                        if let Ok(json) = serde_json::to_string(&CorrectReply {
                            ok: None,
                            err: Some(format!("{e:#}")),
                        }) {
                            let _ = writeln!(conn, "{json}");
                        }
                        continue;
                    }
                },
                Err(e) => {
                    if let Ok(json) = serde_json::to_string(&CorrectReply {
                        ok: None,
                        err: Some(format!("invalid correct request: {e}")),
                    }) {
                        let _ = writeln!(conn, "{json}");
                    }
                    continue;
                }
            }
        }
        let reply = match trimmed {
            "start" if recording.is_some() => "busy".to_string(),
            "start" => {
                let s = session.take().expect("the session is home while idle");
                match load_ctx() {
                    Err(e) => {
                        session = Some(s);
                        format!("error {e:#}")
                    }
                    Ok(c) => match start(c, s, final_model.clone(), standby.take()) {
                        Ok(r) => {
                            recording = Some(r);
                            "ok".to_string()
                        }
                        Err((s, e)) => {
                            session = Some(s);
                            format!("error {e:#}")
                        }
                    },
                }
            }
            "stop" => match recording.take() {
                None => "idle".to_string(),
                Some(r) => {
                    let (s, reply) = stop(r);
                    session = Some(s);
                    reply
                }
            },
            "cancel" => match recording.take() {
                None => "idle".to_string(),
                Some(r) => {
                    session = Some(cancel(r));
                    "ok".to_string()
                }
            },
            "edit-start" | "edit-end" => match &recording {
                None => "idle".to_string(),
                Some(r) => {
                    r.signals.edits.lock().unwrap().push_back((Instant::now(), line.trim() == "edit-start"));
                    "ok".to_string()
                }
            },
            "retarget" => match &recording {
                None => "idle".to_string(),
                Some(r) => {
                    r.signals.retarget.store(true, Ordering::SeqCst);
                    "ok".to_string()
                }
            },
            "divert" => match &recording {
                None => "idle".to_string(),
                Some(r) => {
                    r.signals.divert.store(true, Ordering::SeqCst);
                    "ok".to_string()
                }
            },
            "status" => if recording.is_some() { "recording" } else { "idle" }.to_string(),
            "final-status" => final_model.as_ref().map_or_else(|| "none".to_string(), |m| m.status()),
            other => format!("error unknown request {other:?}"),
        };
        let _ = writeln!(conn, "{reply}");
        if recording.is_none() && !standby.as_ref().is_some_and(Standby::alive) {
            standby = load_ctx().ok().and_then(|c| Standby::spawn(&c));
        }
    }
    Ok(())
}

/// The recorder command for `ctx`: raw s16 frames of every channel on stdout.
fn recorder_args(ctx: &Ctx) -> Vec<String> {
    let mic = ctx.mic();
    let target = (mic != "auto").then(|| ["--target".to_string(), mic]);
    let format = ["--rate", &RATE.to_string(), "--channels", &ctx.channels().to_string(),
        "--format", "s16", "--container", "raw", "-"].map(String::from);
    target.into_iter().flatten().chain(format).collect()
}

fn spawn_recorder(ctx: &Ctx) -> std::io::Result<Child> {
    Command::new("pw-record").args(recorder_args(ctx))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log_stdio(&ctx.log))
        .spawn()
}

/// A standby's reader: on claim it returns the recorder's stdout and the audio
/// kept so far, or `None` when the recorder ended.
type Handover = JoinHandle<Option<(ChildStdout, Vec<u8>)>>;

/// A recorder running between dictations (`DICTATE_PREROLL_MS`), so a clip
/// can begin just before the key press: starting `pw-record` on the press
/// loses the first ~0.1 s, often the start of the first word. Only the last
/// moment of audio is held, in memory; the press takes over the recorder.
struct Standby {
    child: Child,
    args: Vec<String>,
    claim: Arc<AtomicBool>,
    /// Milliseconds after `started` of the last audio read.
    heard: Arc<AtomicUsize>,
    started: Instant,
    thread: Handover,
}

/// A standby silent for longer than this lost its device.
const STANDBY_STALE: Duration = Duration::from_millis(500);

impl Standby {
    fn spawn(ctx: &Ctx) -> Option<Self> {
        let ms = ctx.c("DICTATE_PREROLL_MS", "0").parse::<usize>().unwrap_or(0).min(2000);
        if ms == 0 {
            return None;
        }
        let mut child = spawn_recorder(ctx).ok()?;
        let mut out = child.stdout.take()?;
        let frame = ctx.channels() as usize * 2;
        let keep = RATE as usize * ms / 1000 * frame;
        let claim = Arc::new(AtomicBool::new(false));
        let heard = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let (claimed, last) = (claim.clone(), heard.clone());
        let thread = std::thread::spawn(move || {
            let kept = keep_tail(&mut out, frame, keep, || {
                last.store(started.elapsed().as_millis() as usize, Ordering::SeqCst);
                claimed.load(Ordering::SeqCst)
            })?;
            Some((out, kept))
        });
        Some(Self { child, args: recorder_args(ctx), claim, heard, started, thread })
    }

    fn alive(&self) -> bool {
        let heard = Duration::from_millis(self.heard.load(Ordering::SeqCst) as u64);
        !self.thread.is_finished() && self.started.elapsed().saturating_sub(heard) < STANDBY_STALE
    }

    /// Whether it records what `ctx` asks for and still gets audio.
    fn usable(&self, ctx: &Ctx) -> bool {
        self.args == recorder_args(ctx) && self.alive() && self.heard.load(Ordering::SeqCst) > 0
    }

    fn discard(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.thread.join();
    }
}

/// Reads `out`, keeping its last `keep` bytes, until `claimed` (asked after
/// each read) says to hand over. The kept part begins on a frame boundary, so
/// reading on from `out` continues it. `None` when the recorder ended.
fn keep_tail(out: &mut impl Read, frame: usize, keep: usize, mut claimed: impl FnMut() -> bool) -> Option<Vec<u8>> {
    let mut kept: Vec<u8> = Vec::with_capacity(keep * 2 + 65536);
    let mut buf = vec![0u8; 65536];
    let trim = |kept: &mut Vec<u8>| {
        let extra = kept.len().saturating_sub(keep) / frame * frame;
        kept.drain(..extra);
    };
    loop {
        match out.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => kept.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        if claimed() {
            trim(&mut kept);
            return Some(kept);
        }
        if kept.len() > keep * 2 {
            trim(&mut kept);
        }
    }
}

/// Runs a short silent stream so the GPU pipelines for streaming and for
/// `finalize` compile now rather than during the first dictation.
fn warm_up(session: &mut Session, right: i32) -> Result<()> {
    let mut stream = session.stream(&RunOptions::default(), &stream_options(right))?;
    let chunk = vec![0f32; RATE as usize * CHUNK_MS / 1000];
    for _ in 0..12 {
        stream.feed(&chunk)?;
    }
    stream.finalize()?;
    Ok(())
}

/// Spawns the recorder and the capture thread. On failure the session comes
/// back with the error, so the daemon keeps serving.
fn start(
    ctx: Ctx,
    session: Session,
    final_model: Option<Arc<FinalModel>>,
    standby: Option<Standby>,
) -> std::result::Result<Recording, (Session, anyhow::Error)> {
    let channels = ctx.channels() as usize;
    let chan = ctx.chan() as usize;
    if chan >= channels {
        return Err((session, anyhow::anyhow!("DICTATE_CHAN {chan} is not below DICTATE_CHANNELS {channels}")));
    }
    let reload_lock = match crate::state::hold_reload_lock(&ctx.paths.rundir) {
        Ok(lock) => lock,
        Err(err) => return Err((session, err)),
    };
    // This recording reuses the file.
    crate::pipeline::archive_unfinished(&ctx);
    let recorder_started = Instant::now();
    let (child, preroll) = match standby {
        Some(s) if s.usable(&ctx) => {
            s.claim.store(true, Ordering::SeqCst);
            (s.child, Some(s.thread))
        }
        other => {
            if let Some(s) = other {
                s.discard();
            }
            match spawn_recorder(&ctx) {
                Ok(c) => (c, None),
                Err(e) => return Err((session, anyhow::anyhow!("cannot run pw-record: {e}"))),
            }
        }
    };
    let stop = Arc::new(OnceLock::new());
    let recorder = child.id();
    let pidfile = ctx.paths.pidfile.clone();
    let _ = std::fs::write(&pidfile, recorder.to_string());
    let wav = ctx.paths.wav.clone();
    let early_path = early_pass_path(&ctx.paths);
    let _ = std::fs::remove_file(&early_path);
    let edit_base = edit_base_path(&ctx.paths);
    let _ = std::fs::remove_file(&edit_base);
    let flag = stop.clone();
    let flag_seen = stop.clone();
    let signals = Arc::new(LiveSignals::default());
    let live_signals = signals.clone();
    // Beside the recording: asking must not delay it.
    let (mic, log, mic_signals) = (ctx.mic(), ctx.log.clone(), signals.clone());
    std::thread::spawn(move || {
        if crate::audio::mic_missing(&mic) {
            append_log(&log, &format!("{} daemon: {mic} is not connected; recording from another microphone", crate::history::local_iso_now()));
            mic_signals.mic_missing.store(true, Ordering::SeqCst);
        }
    });
    let clip = clip_path(&ctx.paths);
    let thread = std::thread::spawn(move || {
        let mut session = session;
        let recorder = Recorder { child, preroll, started: recorder_started, channels, chan };
        let res = capture(&ctx, &mut session, recorder, flag, &live_signals, final_model);
        if let Err(e) = &res {
            append_log(&ctx.log, &format!("dictate daemon: capture failed: {e:#}"));
            // Say so while the key is held, not after a minute of talking.
            if flag_seen.get().is_none() {
                crate::pipeline::alert(&ctx, "dictate: recording stopped", &format!("{e:#}"));
            }
        }
        (session, res)
    });
    Ok(Recording { recorder, _reload_lock: reload_lock, pidfile, stop, wav, clip, early_path, edit_base, signals, thread })
}

fn stop(r: Recording) -> (Session, String) {
    // No more preview updates: the stop process takes over the overlay.
    let _ = r.stop.set(Instant::now());
    // SIGINT makes pw-record flush and exit; the reader then sees EOF.
    crate::state::send_int(r.recorder);
    let (session, res) = r.thread.join().expect("dictate daemon: capture thread panicked");
    let _ = std::fs::remove_file(&r.pidfile);
    let reply = match res.and_then(|(audio, early, base)| {
        wav::write_mono16(&r.wav, &audio)?;
        let _ = std::fs::remove_file(&r.clip);
        if let Some(base) = base {
            std::fs::write(&r.edit_base, base)?;
        }
        let early = match early {
            Some(e) => std::fs::write(&r.early_path, serde_json::to_vec(&e)?).is_ok(),
            None => false,
        };
        Ok((audio.len() as f64 / RATE as f64, early))
    }) {
        Ok((secs, true)) => format!("ok {secs:.2} early"),
        Ok((secs, false)) => format!("ok {secs:.2}"),
        Err(e) => format!("error {e:#}"),
    };
    (session, reply)
}

/// Ends a recording like `stop` but keeps nothing: no wav, no early pass.
fn cancel(r: Recording) -> Session {
    r.signals.cancelled.store(true, Ordering::SeqCst);
    let _ = r.stop.set(Instant::now());
    crate::state::send_int(r.recorder);
    let (session, _) = r.thread.join().expect("dictate daemon: capture thread panicked");
    let _ = std::fs::remove_file(&r.pidfile);
    let _ = std::fs::remove_file(&r.clip);
    session
}

struct Recorder {
    child: Child,
    /// A claimed standby's reader, about to hand over its audio and stdout.
    preroll: Option<Handover>,
    started: Instant,
    channels: usize,
    chan: usize,
}

struct AudioChunk {
    mono: Vec<i16>,
    captured_at: Instant,
}

struct RecorderRead {
    samples: usize,
    first_chunk: Option<Instant>,
    longest_read: Duration,
    ended_at: Instant,
}

/// Drain the recorder independently of preview and edit work. The sample
/// limit also bounds the memory queued when the preview falls behind.
fn read_recorder(
    mut out: impl Read,
    channels: usize,
    chan: usize,
    max_samples: usize,
    chunks: Sender<AudioChunk>,
    mut clip: Option<std::fs::File>,
) -> std::io::Result<RecorderRead> {
    let frame = channels * 2;
    let mut buf = vec![0u8; RATE as usize * CHUNK_MS / 1000 * frame];
    let mut samples = 0;
    let mut longest_read = Duration::ZERO;
    let mut first_chunk = None;
    while samples < max_samples {
        let wanted = buf.len().min((max_samples - samples).saturating_mul(frame));
        let mut filled = 0;
        let read_started = Instant::now();
        while filled < wanted {
            match out.read(&mut buf[filled..wanted]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let captured_at = Instant::now();
        longest_read = longest_read.max(captured_at - read_started);
        let mono: Vec<i16> = buf[..filled].chunks_exact(frame)
            .map(|f| i16::from_le_bytes([f[2 * chan], f[2 * chan + 1]]))
            .collect();
        if !mono.is_empty() {
            if let Some(f) = clip.as_mut() {
                let bytes: Vec<u8> = mono.iter().flat_map(|s| s.to_le_bytes()).collect();
                let _ = f.write_all(&bytes);
            }
            first_chunk.get_or_insert(captured_at);
            samples += mono.len();
            if chunks.send(AudioChunk { mono, captured_at }).is_err() {
                break;
            }
        }
        if filled < wanted {
            break;
        }
    }
    Ok(RecorderRead { samples, first_chunk, longest_read, ended_at: Instant::now() })
}

const PREVIEW_RESUME_LAG: Duration = Duration::from_millis(250);

fn preview_max_lag(ctx: &Ctx) -> Duration {
    let ms = ctx.c("DICTATE_PREVIEW_MAX_LAG_MS", "2500").parse::<u64>().unwrap_or(2500);
    Duration::from_millis(ms)
}

/// True when preview queue lag exceeds `max_lag` and live streaming should
/// pause so Nemotron stops contending with the GPU.
fn should_pause_preview(
    max_lag: Duration,
    preview_paused: bool,
    in_instruction: bool,
    queue_wait: Duration,
) -> bool {
    max_lag > Duration::ZERO && !preview_paused && !in_instruction && queue_wait > max_lag
}

/// True when a paused preview's queue has caught back up to real time and
/// live streaming can restart on a fresh stream.
fn should_resume_preview(preview_paused: bool, queue_wait: Duration) -> bool {
    preview_paused && queue_wait <= PREVIEW_RESUME_LAG
}

/// Combine any text preserved before a lag pause with the active stream's
/// output. While paused, `stream` still holds the pre-pause text already
/// folded into `prefix`, so only `prefix` is shown until the stream restarts.
fn combine_preview(prefix: &str, preview_paused: bool, committed: &str, tentative: &str) -> (String, String) {
    if preview_paused {
        return (prefix.to_string(), String::new());
    }
    if prefix.trim().is_empty() {
        return (committed.to_string(), tentative.to_string());
    }
    let combined_committed = crate::segment::join(prefix, committed);
    let combined_tentative = if !tentative.is_empty()
        && !tentative.starts_with(char::is_whitespace)
        && (committed.trim().is_empty() || committed.ends_with(char::is_whitespace))
    {
        format!(" {tentative}")
    } else {
        tentative.to_string()
    };
    (combined_committed, combined_tentative)
}

/// Best-effort read of the locked target label from `dictate-target.json`
/// without coupling `daemon.rs` to `target.rs`.
fn read_target_label(rundir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(rundir.join("dictate-target.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("label")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn listening_label(base: &str, target_label: Option<&str>) -> String {
    match target_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(target) => format!("{base} \u{b7} {target}"),
        None => base.to_string(),
    }
}

fn active_label(base: &str, target_label: Option<&str>, buffering: bool, buffer_part: usize) -> String {
    if buffering {
        if base == crate::audio::MIC_MISSING {
            format!("Buffering \u{b7} part {buffer_part} \u{b7} {base}")
        } else {
            format!("Buffering \u{b7} part {buffer_part}")
        }
    } else {
        listening_label(base, target_label)
    }
}

fn capture(
    ctx: &Ctx,
    session: &mut Session,
    recorder: Recorder,
    stop: Arc<OnceLock<Instant>>,
    signals: &LiveSignals,
    final_model: Option<Arc<FinalModel>>,
) -> Result<Captured> {
    let Recorder { mut child, preroll, started: recorder_started, channels, chan } = recorder;
    let (out, before) = match preroll {
        Some(t) => t.join().ok().flatten().context("the standby recorder ended")?,
        None => (child.stdout.take().context("recorder has no stdout")?, Vec::new()),
    };
    let preroll_secs = (before.len() / (channels * 2)) as f64 / RATE as f64;
    let out = std::io::Cursor::new(before).chain(out);
    let recorder_pid = child.id();
    let max_samples = (ctx.max_secs() as usize).saturating_mul(RATE as usize);
    let level_path = clip_path(&ctx.paths);
    let level = std::fs::File::create(&level_path).ok();
    let (sender, chunks) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let result = read_recorder(out, channels, chan, max_samples, sender, level);
        let _ = child.kill();
        let _ = child.wait();
        result
    });
    let captured = process_capture(ctx, session, chunks, &level_path, &stop, signals, final_model);
    if captured.is_err() && !reader.is_finished() {
        crate::state::send_int(recorder_pid);
    }
    let read = reader.join().expect("dictate daemon: recorder reader panicked");
    let captured = captured?;
    let read = read.context("reading recorder audio")?;
    if stop.get().is_none() {
        let why = if read.samples == max_samples {
            format!("the {} s limit is reached; release the key to transcribe it", ctx.max_secs())
        } else {
            format!("the recorder ended after {:.1} s; release the key to transcribe that", read.samples as f64 / RATE as f64)
        };
        crate::pipeline::alert(ctx, "dictate: recording stopped", &why);
    }
    let stop_requested = stop.get().copied().filter(|requested| *requested <= read.ended_at);
    let capture_window = stop_requested.unwrap_or(read.ended_at) - recorder_started;
    let received_secs = read.samples as f64 / RATE as f64;
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    append_log(&ctx.log, &format!(
        "{} daemon: recorder window {:.3}s, PCM received {received_secs:.3}s before edits ({preroll_secs:.3}s of it before the press), first chunk {:.0} ms, longest read {:.0} ms, ended at {}",
        crate::history::local_iso_now(), capture_window.as_secs_f64(),
        read.first_chunk.map(|at| ms(at - recorder_started)).unwrap_or(-1.0), ms(read.longest_read),
        if read.samples == max_samples {
            "recording limit"
        } else if stop_requested.is_some() {
            "EOF after stop request"
        } else {
            "EOF before stop request"
        },
    ));
    Ok(captured)
}

/// Build the final clip and feed the live preview from the queued samples.
fn process_capture(
    ctx: &Ctx,
    session: &mut Session,
    chunks: Receiver<AudioChunk>,
    level_path: &Path,
    stop: &OnceLock<Instant>,
    signals: &LiveSignals,
    final_model: Option<Arc<FinalModel>>,
) -> Result<Captured> {
    let setup_started = Instant::now();
    let mut buffering = crate::buffer::is_buffering(&ctx.paths.rundir);
    let mut buffer_part = if buffering {
        crate::buffer::load(&ctx.state_dir()).len() + 1
    } else {
        0
    };
    let mut target_label = if buffering {
        None
    } else {
        read_target_label(&ctx.paths.rundir)
    };
    let overlay = Publisher { ctx, level_path, stop };
    let mut mic_missing = signals.mic_missing.load(Ordering::SeqCst);
    let listening = |missing: bool| if missing { crate::audio::MIC_MISSING } else { "Listening" };
    overlay.show_as(
        &active_label(listening(mic_missing), target_label.as_deref(), buffering, buffer_part),
        "",
        "",
        buffering,
    );

    let live_stream = ctx.c("DICTATE_STREAM", "1") == "1";
    let (run, opts) = (RunOptions::default(), stream_options(right_context(ctx)));
    let mut stream = if live_stream { Some(session.stream(&run, &opts)?) } else { None };
    let mut audio: Vec<i16> = Vec::with_capacity(RATE as usize * 60);
    let mut early = EarlyWorker::with_engine(ctx, final_model.clone());
    let live_api = crate::openai_live::LiveSession::start(ctx);
    let fixes = crate::boost::PreviewFixes::load();
    let max_lag = preview_max_lag(ctx);
    let mut preview_paused = !live_stream;
    let mut preview_pauses = 0usize;
    let mut preview_prefix = String::new();
    let mut kept_after_stop = 0usize;
    let mut longest_processing = Duration::ZERO;
    let mut longest_queue_wait = Duration::ZERO;
    let mut slow_chunks = 0usize;
    let mut editor = Editor::default();
    // While an edit instruction is spoken: where it starts in `audio`, and
    // how much of the stream's committed text came before it.
    let mut instruction: Option<(usize, usize)> = None;
    let setup_time = setup_started.elapsed();
    for AudioChunk { mono, captured_at } in chunks {
        let processing_started = Instant::now();
        let queue_wait = processing_started.saturating_duration_since(captured_at);
        longest_queue_wait = longest_queue_wait.max(queue_wait);
        audio.extend_from_slice(&mono);
        let mut redraw = false;
        if signals.retarget.swap(false, Ordering::SeqCst) {
            target_label = if buffering {
                None
            } else {
                read_target_label(&ctx.paths.rundir)
            };
            redraw = true;
        }
        if signals.divert.swap(false, Ordering::SeqCst) {
            buffering = true;
            target_label = None;
            buffer_part = crate::buffer::load(&ctx.state_dir()).len() + 1;
            redraw = true;
        }
        if !mic_missing && signals.mic_missing.load(Ordering::SeqCst) {
            mic_missing = true;
            redraw = true;
        }
        let ready_marks = {
            let mut marks = signals.edits.lock().unwrap();
            let ready = marks.iter().take_while(|(at, _)| *at <= captured_at).count();
            marks.drain(..ready).collect::<Vec<_>>()
        };
        for (_, start) in ready_marks {
            match (start, instruction) {
                (true, None) => {
                    let before = stream.as_ref().map_or(0, |s| s.text().committed.len());
                    instruction = Some((audio.len(), before));
                }
                (false, Some((from, _))) => {
                    instruction = None;
                    editor.apply(ctx, &mut audio, from, final_model.clone());
                    // What follows the cut is a fresh dictation.
                    early = EarlyWorker::with_engine(ctx, final_model.clone());
                    if let Some(ref l) = live_api {
                        l.reset();
                    }
                    preview_prefix.clear();
                    if stop.get().is_none() && live_stream {
                        drop(stream);
                        stream = Some(session.stream(&run, &opts)?);
                        preview_paused = false;
                    }
                }
                _ => {}
            }
            redraw = true;
        }
        if instruction.is_none() && !signals.cancelled.load(Ordering::SeqCst) {
            if let Some(ref l) = live_api {
                l.push(&mono);
            }
        }
        // On release, keep the queued audio and let the final pass recognize
        // it. Any edit markers already in the queue still apply.
        if stop.get().is_some() {
            kept_after_stop += mono.len();
            if instruction.is_none() {
                early.observe_speech(&audio);
            }
            continue;
        }
        redraw |= editor.poll();
        if live_stream {
            if should_pause_preview(max_lag, preview_paused, instruction.is_some(), queue_wait) {
                if let Some(s) = stream.as_ref() {
                    let t = s.text();
                    let live = format!("{}{}", t.committed, t.tentative);
                    preview_prefix = crate::segment::join(&preview_prefix, &live);
                }
                preview_paused = true;
                preview_pauses += 1;
                redraw = true;
            } else if should_resume_preview(preview_paused, queue_wait) {
                drop(stream);
                stream = Some(session.stream(&run, &opts)?);
                if let Some((_, before)) = &mut instruction {
                    *before = 0;
                }
                preview_paused = false;
                redraw = true;
            }
        }
        let (live_committed, live_tentative) = match stream.as_ref() {
            Some(s) => {
                let t = s.text();
                combine_preview(&preview_prefix, preview_paused, &t.committed, &t.tentative)
            }
            None => (preview_prefix.clone(), String::new()),
        };
        // The instruction is not dictation: pause passes skip it.
        let early_changed = instruction.is_none() && early.heard(&audio, &live_committed, &live_tentative);
        let stream_changed = if preview_paused {
            false
        } else if let Some(s) = stream.as_mut() {
            let pcm: Vec<f32> = mono.iter().map(|&s| s as f32 / 32768.0).collect();
            let update = s.feed(&pcm)?;
            update.committed_changed || update.tentative_changed
        } else {
            false
        };
        let live_api_changed = live_api.as_ref().is_some_and(|l| l.take_dirty());
        if stream_changed || early_changed || live_api_changed || redraw {
            match instruction {
                Some((_, before)) => {
                    let said = match stream.as_ref() {
                        Some(s) => {
                            let t = s.text();
                            format!("{}{}", t.committed.get(before..).unwrap_or(""), t.tentative)
                        }
                        None => String::new(),
                    };
                    overlay.show_as("Edit instruction", &editor.text(), &fixes.apply(&said), buffering);
                }
                None => {
                    let live_api_text = live_api
                        .as_ref()
                        .map(|l| l.preview_text())
                        .unwrap_or_default();
                    let (committed, tentative) = if !live_api_text.trim().is_empty() {
                        (live_api_text, String::new())
                    } else {
                        let (live_committed, live_tentative) = match stream.as_ref() {
                            Some(s) => {
                                let t = s.text();
                                combine_preview(&preview_prefix, preview_paused, &t.committed, &t.tentative)
                            }
                            None => (preview_prefix.clone(), String::new()),
                        };
                        early.preview(&live_committed, &live_tentative)
                    };
                    let committed = crate::segment::join(&editor.text(), &fixes.apply(&committed));
                    let label = if editor.pending() {
                        "Applying edit".to_string()
                    } else if preview_paused && live_stream {
                        active_label("Listening (catching up)", target_label.as_deref(), buffering, buffer_part)
                    } else {
                        active_label(listening(mic_missing), target_label.as_deref(), buffering, buffer_part)
                    };
                    overlay.show_as(&label, &committed, &fixes.apply(&tentative), buffering);
                }
            }
        }
        let processing = processing_started.elapsed();
        longest_processing = longest_processing.max(processing);
        slow_chunks += usize::from(processing > Duration::from_millis(CHUNK_MS as u64));
    }
    // Released while still speaking the instruction: it ends here.
    if let Some((from, _)) = instruction {
        editor.apply(ctx, &mut audio, from, final_model.clone());
        early = EarlyWorker::with_engine(ctx, final_model);
    }
    // No `stream.finalize()`: its text would be unused, and it took up to
    // 640 ms of the release (2026-10-22). Dropping the stream resets it.
    drop(stream);
    let t = Instant::now();
    let min_peak = ctx.c("DICTATE_MIN_PEAK", "-45").parse().unwrap_or(-45.0);
    let early = if let Some(l) = live_api {
        if signals.cancelled.load(Ordering::SeqCst) {
            l.cancel();
            None
        } else {
            l.finish(&audio, min_peak).map(|res| {
                let clean = crate::text::clean_whisper_text(&res.transcript);
                EarlyPass {
                    raw: res.transcript,
                    clean,
                    live_ms: Some(res.commit_ms),
                    ..Default::default()
                }
            })
        }
    } else {
        early.finish(&ctx.log, &audio)
    };
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    append_log(&ctx.log, &format!(
        "{} daemon: {:.1}s captured; preview setup {:.0} ms, longest queue wait {:.0} ms, longest processing {:.0} ms ({slow_chunks} chunks over {CHUNK_MS} ms), preview pauses {preview_pauses}, {:.0} ms of audio drained after stop, early finish {:.0} ms",
        crate::history::local_iso_now(), audio.len() as f64 / RATE as f64, ms(setup_time),
        ms(longest_queue_wait), ms(longest_processing), kept_after_stop as f64 * 1000.0 / RATE as f64, ms(t.elapsed()),
    ));
    Ok((audio, early, editor.finish(&ctx.log)))
}

/// The mid-dictation edits of one recording: the edited text so far, and
/// the edit being made in the background.
#[derive(Default)]
struct Editor {
    base: Option<String>,
    running: Option<JoinHandle<String>>,
}

impl Editor {
    /// Cuts the dictation before `from` and the instruction after it off
    /// `audio`, and starts applying the instruction in the background.
    fn apply(
        &mut self,
        ctx: &Ctx,
        audio: &mut Vec<i16>,
        from: usize,
        final_model: Option<Arc<FinalModel>>,
    ) {
        let dictation = audio[..from].to_vec();
        let instruction: Vec<i16> = audio.drain(..).skip(from).collect();
        // Edits apply in order: this one starts from the previous result.
        let previous = self.wait();
        let pass = FinalPass::with_engine(ctx, "edit", final_model);
        // In the background while you keep talking: waiting beats losing it.
        let corrector = crate::correct::Corrector::from_config(&ctx.cfg, &ctx.terms()).map(|c| crate::correct::Corrector {
            timeout: c.timeout.max(Duration::from_secs(8)),
            meter: Some(crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, "edit")),
            ..c
        });
        let log = ctx.log.clone();
        self.running = Some(std::thread::spawn(move || {
            // Whisper hears "..." in silence: no letters is nothing said.
            let recognize = |samples: &[i16], context: Option<&str>| {
                pass.recognize(samples, context).map(|t| crate::text::clean_whisper_text(&t))
                    .map(|t| if t.chars().any(char::is_alphanumeric) { t } else { String::new() })
            };
            let spoken = recognize(&dictation, previous.as_deref()).unwrap_or_else(|e| {
                append_log(&log, &format!("dictate daemon: edit: recognizing the dictation failed: {e:#}"));
                String::new()
            });
            let text = crate::segment::join(previous.as_deref().unwrap_or(""), &spoken);
            let edited = recognize(&instruction, None).and_then(|said| {
                append_log(&log, &format!("dictate daemon: edit instruction: {said}"));
                if said.trim().is_empty() || text.trim().is_empty() {
                    return Ok(text.clone());
                }
                corrector?.edit(&text, &said)
            });
            edited.unwrap_or_else(|e| {
                append_log(&log, &format!("dictate daemon: edit failed, keeping the text: {e:#}"));
                text
            })
        }));
    }

    /// Takes a finished edit's result; true when the text changed.
    fn poll(&mut self) -> bool {
        if self.running.as_ref().is_some_and(|t| t.is_finished()) {
            self.base = self.running.take().and_then(|t| t.join().ok());
            return true;
        }
        false
    }

    fn wait(&mut self) -> Option<String> {
        if let Some(t) = self.running.take() {
            self.base = t.join().ok();
        }
        self.base.clone()
    }

    fn pending(&self) -> bool {
        self.running.is_some()
    }

    /// What the overlay shows before the live text.
    fn text(&self) -> String {
        self.base.clone().unwrap_or_default()
    }

    fn finish(mut self, log: &Path) -> Option<String> {
        let t = Instant::now();
        let base = self.wait();
        if base.is_some() {
            append_log(log, &format!("dictate daemon: edited base ready {:.0} ms after stop", t.elapsed().as_secs_f64() * 1000.0));
        }
        base
    }
}

/// Where `stop` leaves the edited start of the dictation.
pub fn edit_base_path(paths: &Paths) -> PathBuf {
    paths.datadir.join("dictate-edit-base.txt")
}

/// Runs the final pass in the background whenever the speaker pauses.
///
/// Whole mode (`DICTATE_INCREMENTAL=0`): each pass covers the audio so far.
/// A pass whose snapshot covers all the speech is used at stop; one
/// overtaken by new speech is dropped, and the next pause starts another.
///
/// Incremental mode (the default, see `segment`): each pass recognizes only
/// the audio since the last cut, up to a new cut inside the pause, and
/// appends it to the text so far. The cut is kept once the segment holds
/// `DICTATE_SEGMENT_MIN_MS` of audio up to its last speech: whisper is less
/// accurate on short pieces. A pass over less is speculative: it is used if
/// the pause turns out to be the end, and otherwise dropped, its audio going
/// again into the next segment. Kept segments tile the recording; speech
/// resuming during a pass only lands in the next one.
///
/// Either way correction (on the whole text) is skipped when speech resumed
/// during the pass, which keeps Groq requests (rate-limited per minute) to
/// about one per pause.
struct EarlyWorker {
    pass: Option<Arc<FinalPass>>,
    incremental: bool,
    correct: bool,
    /// A chunk whose peak is at or above this (dBFS) is speech.
    level: f32,
    pause_samples: usize,
    min_segment: usize,
    /// End of the last speech chunk, shared with the running pass.
    speech_end: Arc<AtomicUsize>,
    running: Option<Running>,
    /// The latest pass that covers the speech so far (whole mode), or the
    /// kept segments (incremental).
    done: Option<Done>,
    /// Incremental: the kept segments plus a speculative one after them.
    speculative: Option<Done>,
    /// `speech_end` when the last incremental pass started: one pass per
    /// pause, and a failed one is retried only after new speech (or at stop).
    tried_at: usize,
    spoke: bool,
}

struct Running {
    /// Audio the pass covers: `[0, len)`.
    len: usize,
    /// Incremental: whether its cut is kept.
    keep: bool,
    thread: JoinHandle<Option<Done>>,
}

/// A finished pass.
struct Done {
    /// The audio length it covers.
    len: usize,
    /// How many words of the live text it replaces in the preview.
    words: usize,
    pass: EarlyPass,
    /// What the preview shows for it: the correction, or when that was
    /// skipped, the previous segments' shown text plus the new segment.
    shown: String,
}

impl EarlyWorker {
    #[cfg(test)]
    fn new(ctx: &Ctx) -> Self {
        Self::with_engine(ctx, None)
    }

    fn with_engine(ctx: &Ctx, final_model: Option<Arc<FinalModel>>) -> Self {
        let on = ctx.c("DICTATE_EARLY", "1") == "1"
            && ctx.c("DICTATE_FINAL", "whisper") != "openai-live";
        Self {
            pass: on.then(|| Arc::new(FinalPass::with_engine(ctx, "early", final_model))),
            incremental: ctx.c("DICTATE_INCREMENTAL", "1") == "1",
            correct: ctx.c("DICTATE_EARLY_CORRECT", "1") == "1",
            level: ctx.c("DICTATE_EARLY_LEVEL", "-30").parse().unwrap_or(-30.0),
            pause_samples: ctx.c("DICTATE_EARLY_PAUSE_MS", "500").parse::<usize>().unwrap_or(500) * RATE as usize / 1000,
            min_segment: ctx.min_segment(),
            speech_end: Arc::new(AtomicUsize::new(0)),
            running: None,
            done: None,
            speculative: None,
            tried_at: 0,
            spoke: false,
        }
    }

    /// Where the kept segments end (the last cut).
    fn cut(&self) -> usize {
        self.done.as_ref().map_or(0, |d| d.len)
    }

    /// Track speech even when the preview is skipped, so a saved early pass
    /// cannot hide queued speech from the final recognizer.
    fn observe_speech(&mut self, audio: &[i16]) -> bool {
        let tail = &audio[audio.len().saturating_sub(crate::segment::CHUNK)..];
        let is_speech = self.pass.is_some() && !tail.is_empty() && wav::peak_db(tail) >= self.level;
        if is_speech {
            self.spoke = true;
            self.speech_end.store(audio.len(), Ordering::SeqCst);
        }
        is_speech
    }

    /// Called after each chunk is appended to `audio`, with the live text so
    /// far; true when a pass just finished (the preview changes).
    fn heard(&mut self, audio: &[i16], committed: &str, tentative: &str) -> bool {
        let Some(pass) = self.pass.clone() else { return false };
        if self.observe_speech(audio) {
            return self.collect();
        }
        let finished = self.collect();
        let speech_end = self.speech_end.load(Ordering::SeqCst);
        let covered = if self.incremental {
            self.cut().max(self.tried_at)
        } else {
            self.cut().max(self.running.as_ref().map_or(0, |r| r.len))
        };
        if !self.spoke || self.running.is_some() || covered >= speech_end || audio.len() - speech_end < self.pause_samples {
            return finished;
        }
        let words = committed.split_whitespace().count() + tentative.split_whitespace().count();
        let speech = self.speech_end.clone();
        let correct = self.correct;
        let len = if self.incremental { crate::segment::cut_in_pause(audio, speech_end) } else { audio.len() };
        let thread = if self.incremental {
            self.tried_at = speech_end;
            let (prev, shown) = self.done.as_ref().map(|d| (d.pass.clone(), d.shown.clone())).unwrap_or_default();
            let samples = audio[self.cut()..len].to_vec();
            std::thread::spawn(move || {
                let context = prev.corrected.as_deref().unwrap_or(&prev.clean);
                let segment = pass.recognize(&samples, Some(context)).ok()?;
                let raw = crate::segment::join(&prev.raw, &segment);
                let clean = crate::text::clean_whisper_text(&raw);
                let (corrected, corrected_by) =
                    if !correct || clean.is_empty() || speech.load(Ordering::SeqCst) > len {
                        (None, None)
                    } else {
                        pass.correct(&clean)
                            .and_then(Result::ok)
                            .map_or((None, None), |c| (Some(c.text), Some(c.via)))
                    };
                let shown = corrected.clone().unwrap_or_else(|| {
                    crate::segment::join(&shown, &crate::text::clean_whisper_text(&segment))
                });
                let pass = EarlyPass {
                    raw,
                    clean,
                    corrected,
                    corrected_by,
                    until: Some(len),
                    segments: prev.segments + 1,
                    live_ms: None,
                };
                Some(Done {
                    len,
                    words,
                    pass,
                    shown,
                })
            })
        } else {
            let samples = audio.to_vec();
            std::thread::spawn(move || {
                let raw = pass.whisper(&samples).ok()?;
                let clean = crate::text::clean_whisper_text(&raw);
                let (corrected, corrected_by) =
                    if !correct || clean.is_empty() || speech.load(Ordering::SeqCst) > len {
                        (None, None)
                    } else {
                        pass.correct(&clean)
                            .and_then(Result::ok)
                            .map_or((None, None), |c| (Some(c.text), Some(c.via)))
                    };
                let shown = corrected.clone().unwrap_or_else(|| clean.clone());
                Some(Done {
                    len,
                    words,
                    pass: EarlyPass {
                        raw,
                        clean,
                        corrected,
                        corrected_by,
                        ..Default::default()
                    },
                    shown,
                })
            })
        };
        let keep = !self.incremental || speech_end - self.cut() >= self.min_segment;
        self.running = Some(Running { len, keep, thread });
        finished
    }

    /// Takes a finished pass; true if it produced a result.
    fn collect(&mut self) -> bool {
        if !self.running.as_ref().is_some_and(|r| r.thread.is_finished()) {
            return false;
        }
        self.join()
    }

    /// Waits for the running pass, if any; true if it produced a result.
    fn join(&mut self) -> bool {
        let Some(r) = self.running.take() else { return false };
        let Ok(Some(d)) = r.thread.join() else { return false };
        if r.keep {
            self.speculative = None;
            self.done = Some(d);
        } else {
            self.speculative = Some(d);
        }
        true
    }

    /// The pass the preview shows: the speculative one when it is the latest.
    fn latest(&self) -> Option<&Done> {
        match (&self.done, &self.speculative) {
            (Some(d), Some(s)) if d.len >= s.len => Some(d),
            (_, Some(s)) => Some(s),
            (d, None) => d.as_ref(),
        }
    }

    /// The preview: the latest pass's corrected text in place of the live
    /// words it covered, then the live words spoken since.
    fn preview(&self, committed: &str, tentative: &str) -> (String, String) {
        let Some(Done { words, shown, .. }) = self.latest() else { return (committed.into(), tentative.into()) };
        let c: Vec<&str> = committed.split_whitespace().collect();
        let t: Vec<&str> = tentative.split_whitespace().collect();
        let mut out = shown.to_string();
        for w in c.iter().skip(*words) {
            out.push(' ');
            out.push_str(w);
        }
        let tail = t.iter().skip(words.saturating_sub(c.len())).copied().collect::<Vec<_>>().join(" ");
        (out, if tail.is_empty() { tail } else { format!(" {tail}") })
    }

    /// The pass to use at stop. Whole mode: one covering all the speech,
    /// waiting for it if it is still running. Incremental: the latest pass
    /// (waiting for a running one, which started earlier than any pass
    /// `stop` could start), speculative or kept: `until` is the clip's end
    /// when no speech followed it, else `stop` recognizes the rest after the
    /// kept segments.
    fn finish(mut self, log: &Path, audio: &[i16]) -> Option<EarlyPass> {
        let speech_end = self.speech_end.load(Ordering::SeqCst);
        let secs = |n: usize| n as f64 / RATE as f64;
        let t = Instant::now();
        if self.running.as_ref().is_some_and(|r| self.incremental || r.len >= speech_end) {
            self.join();
        }
        let waited = t.elapsed().as_secs_f64() * 1000.0;
        let used = if !self.spoke {
            None
        } else if self.incremental {
            let ends = |d: &Done| speech_end <= d.len;
            match (self.done.take(), self.speculative.take()) {
                (_, Some(s)) if ends(&s) => Some((s.len, EarlyPass { until: Some(audio.len()), ..s.pass })),
                (Some(d), _) => Some((d.len, EarlyPass { until: Some(if ends(&d) { audio.len() } else { d.len }), ..d.pass })),
                (None, _) => None,
            }
        } else {
            self.done.take().filter(|d| d.len >= speech_end).map(|d| (d.len, d.pass))
        };
        if self.pass.is_some() && self.spoke {
            let what = match &used {
                Some((len, e)) if self.incremental => format!(
                    "early segments used ({} covering {:.1} of {:.1} s, tail {}, waited {waited:.0} ms, corrected {})",
                    e.segments, secs(*len), secs(audio.len()),
                    if e.until == Some(audio.len()) { "silent".to_string() } else { format!("{:.1} s", secs(audio.len() - len)) },
                    e.corrected.is_some()),
                Some((len, e)) => format!("early pass used ({:.1} of {:.1} s, waited {waited:.0} ms, corrected {})",
                    secs(*len), secs(audio.len()), e.corrected.is_some()),
                None => format!("no early pass (speech until {:.1} of {:.1} s)", secs(speech_end), secs(audio.len())),
            };
            append_log(log, &format!("{} daemon: {what}", crate::history::local_iso_now()));
        }
        used.map(|(_, e)| e)
    }
}

struct Publisher<'a> {
    ctx: &'a Ctx,
    level_path: &'a Path,
    stop: &'a OnceLock<Instant>,
}

impl Publisher<'_> {
    fn show_as(&self, label: &str, committed: &str, tentative: &str, buffering: bool) {
        if self.stop.get().is_some() {
            return;
        }
        let max = self.ctx.max_secs() as f64;
        let msg = OverlayMessage {
            phase: Phase::Recording,
            label: label.into(),
            text: committed.trim_start().to_string(),
            buffering,
            engine: live_label(self.ctx),
            stats: String::new(),
            raw: String::new(),
            tentative: if committed.trim().is_empty() { tentative.trim_start() } else { tentative }.to_string(),
            audio: self.level_path.display().to_string(),
            channels: 1,
            channel: 0,
            duration: max,
            expires: now_unix() + max,
        };
        let _ = JsonFileOverlay { state_path: self.ctx.overlay_path.clone() }.show(&msg);
    }
}

fn live_label(ctx: &Ctx) -> String {
    let model = stream_model(ctx);
    let stem = Path::new(&model).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let lookahead = (right_context(ctx) + 1) * 80;
    format!("Rust \u{b7} live: {} ({lookahead} ms lookahead)", stem.replace("-speech-streaming", ""))
}

fn log_stdio(log: &Path) -> Stdio {
    std::fs::OpenOptions::new().create(true).append(true).open(log).map(Stdio::from).unwrap_or_else(|_| Stdio::null())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_drains_the_pipe_without_a_preview_consumer() {
        let (input, mut writer) = UnixStream::pair().unwrap();
        writer.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        let (sender, chunks) = mpsc::channel();
        let samples = 1_000_123;
        let reader = std::thread::spawn(move || read_recorder(input, 2, 1, samples + 1, sender, None));

        // Larger than the socket buffer, with an incomplete final frame.
        // The preview takes nothing off the queue until the recorder reaches EOF.
        let mut interleaved = [1u8, 0, 2, 0].repeat(samples);
        interleaved.push(7);
        writer.write_all(&interleaved).unwrap();
        drop(writer);

        assert_eq!(reader.join().unwrap().unwrap().samples, samples);
        let queued: Vec<i16> = chunks.into_iter().flat_map(|chunk| chunk.mono).collect();
        assert_eq!(queued, vec![2; samples]);
    }

    #[test]
    fn recorder_caps_the_queued_audio_at_the_sample_limit() {
        let input = [2u8, 0].repeat(5);
        let (sender, chunks) = mpsc::channel();
        let read = read_recorder(input.as_slice(), 1, 0, 3, sender, None).unwrap();
        assert_eq!(read.samples, 3);
        assert_eq!(chunks.into_iter().next().unwrap().mono, vec![2; 3]);
    }

    #[test]
    fn a_clip_left_by_a_dead_daemon_becomes_a_wav_once() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ctx(tmp.path(), "", 0).paths;
        let file = std::fs::File::create(clip_path(&paths)).unwrap();
        let (sender, chunks) = mpsc::channel();
        read_recorder([1u8, 0, 2, 0].repeat(4).as_slice(), 2, 1, 9, sender, Some(file)).unwrap();
        assert_eq!(chunks.into_iter().flat_map(|c| c.mono).collect::<Vec<_>>(), vec![2; 4]);

        let to = tmp.path().join("saved.wav");
        assert!(save_unfinished_clip(&paths, &to).unwrap());
        assert_eq!(wav::read_mono16(&to).unwrap(), vec![2; 4]);
        assert!(!save_unfinished_clip(&paths, &to).unwrap());

        // A wav that cannot be written keeps the clip.
        std::fs::write(clip_path(&paths), [1u8, 0]).unwrap();
        assert!(save_unfinished_clip(&paths, &tmp.path().join("gone/x.wav")).is_err());
        assert!(clip_path(&paths).exists());
    }

    #[test]
    fn preview_backoff_respects_threshold_disable_and_state() {
        let max_lag = Duration::from_millis(2500);
        assert!(!should_pause_preview(Duration::ZERO, false, false, Duration::from_secs(10)));
        assert!(!should_pause_preview(max_lag, false, false, Duration::from_millis(1000)));
        assert!(!should_pause_preview(max_lag, false, false, Duration::from_millis(2500)));
        assert!(should_pause_preview(max_lag, false, false, Duration::from_millis(2501)));
        assert!(!should_pause_preview(max_lag, true, false, Duration::from_secs(5)));
        assert!(!should_pause_preview(max_lag, false, true, Duration::from_secs(5)));

        assert!(!should_resume_preview(false, Duration::from_millis(0)));
        assert!(!should_resume_preview(true, Duration::from_millis(251)));
        assert!(should_resume_preview(true, Duration::from_millis(250)));
        assert!(should_resume_preview(true, Duration::from_millis(50)));

        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(preview_max_lag(&ctx(tmp.path(), "", 0)), Duration::from_millis(2500));
        assert_eq!(
            preview_max_lag(&ctx_with(tmp.path(), "", 0, &[("DICTATE_PREVIEW_MAX_LAG_MS", "0")])),
            Duration::ZERO,
        );
        assert_eq!(
            preview_max_lag(&ctx_with(tmp.path(), "", 0, &[("DICTATE_PREVIEW_MAX_LAG_MS", "4000")])),
            Duration::from_millis(4000),
        );
    }

    #[test]
    fn preview_prefix_combines_cleanly_across_pause_and_resume() {
        assert_eq!(
            combine_preview("", false, "hello", " world"),
            ("hello".to_string(), " world".to_string()),
        );
        // While paused, stale stream text is ignored because it is already in prefix.
        assert_eq!(
            combine_preview("hello world", true, "hello", " world"),
            ("hello world".to_string(), String::new()),
        );
        // After resume on a fresh stream, prefix is prepended with clean spacing.
        assert_eq!(
            combine_preview("hello world", false, "", "again"),
            ("hello world".to_string(), " again".to_string()),
        );
        assert_eq!(
            combine_preview("hello world", false, "next", "ing"),
            ("hello world next".to_string(), "ing".to_string()),
        );
        assert_eq!(
            combine_preview("hello world", false, "next ", "word"),
            ("hello world next".to_string(), " word".to_string()),
        );
    }

    #[test]
    fn target_label_reads_optional_badge_and_formats_listening_label() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_target_label(tmp.path()), None);
        assert_eq!(listening_label("Listening", None), "Listening");
        assert_eq!(listening_label("Listening (catching up)", Some("   ")), "Listening (catching up)");

        std::fs::write(tmp.path().join("dictate-target.json"), r#"{"label":"agy (%42)","wid":123}"#).unwrap();
        assert_eq!(read_target_label(tmp.path()).as_deref(), Some("agy (%42)"));
        assert_eq!(listening_label("Listening", Some("agy (%42)")), "Listening \u{b7} agy (%42)");
        assert_eq!(
            listening_label("Listening (catching up)", Some("Google-chrome")),
            "Listening (catching up) \u{b7} Google-chrome",
        );

        std::fs::write(tmp.path().join("dictate-target.json"), r#"{"label":"   "}"#).unwrap();
        assert_eq!(read_target_label(tmp.path()), None);

        std::fs::write(tmp.path().join("dictate-target.json"), "not json").unwrap();
        assert_eq!(read_target_label(tmp.path()), None);
    }

    /// Per request: samples received and the prompt.
    type Seen = Arc<Mutex<Vec<(usize, String)>>>;

    /// A whisper-server stand-in answering `s0`, `s1`, ... after `delay_ms`.
    fn fake_server(delay_ms: u64) -> (String, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut c) = conn else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let head_end = loop {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(i + 4);
                    }
                };
                let Some(head_end) = head_end else { continue };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
                if head.contains("expect: 100-continue") {
                    let _ = c.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                while buf.len() < head_end + len {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = &buf[head_end..];
                let riff = body.windows(4).position(|w| w == b"RIFF").unwrap();
                let data_len = u32::from_le_bytes(body[riff + 40..riff + 44].try_into().unwrap()) as usize;
                let text = String::from_utf8_lossy(body);
                let prompt = text.split("name=\"prompt\"\r\n\r\n").nth(1)
                    .and_then(|p| p.split("\r\n--").next()).unwrap_or("").to_string();
                std::thread::sleep(Duration::from_millis(delay_ms));
                let mut seen = log.lock().unwrap();
                let reply = format!("{{\"text\":\"s{}\"}}", seen.len());
                seen.push((data_len / 2, prompt));
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        (url, seen)
    }

    fn ctx_with(dir: &Path, server: &str, min_ms: u32, extra: &[(&str, &str)]) -> Ctx {
        let mut vars = vec![
            ("DICTATE_SERVER".into(), server.into()),
            ("DICTATE_PROMPT".into(), "Glossary.".into()),
            ("DICTATE_SEGMENT_MIN_MS".into(), min_ms.to_string()),
            ("DICTATE_MODEL".into(), dir.join("no-model.bin").to_string_lossy().into_owned()),
        ];
        vars.extend(extra.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        let mut env = crate::config::Env::with_vars(vars);
        env.xdg_config_home = Some(dir.to_string_lossy().into_owned());
        env.home = Some(dir.to_string_lossy().into_owned());
        let cfg = crate::config::load_from_env(&env).unwrap();
        let p = |n: &str| dir.join(n);
        let paths = Paths {
            rundir: dir.into(), datadir: dir.into(), state_dir: dir.into(), history_dir: p("h"), history_enabled: false,
            pidfile: p("p"), startfile: p("st"), wav: p("w"), wav_proc: p("wp"), raw: p("r"), log: p("l"),
            release_timing: p("rt"), preview_timing: p("pt"), preview_pidfile: p("pp"), modefile: p("m"),
        };
        Ctx::new(cfg, paths, false).unwrap()
    }

    fn ctx(dir: &Path, server: &str, min_ms: u32) -> Ctx {
        ctx_with(dir, server, min_ms, &[])
    }

    fn fake_corrector() -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut c) = conn else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(i + 4);
                    }
                };
                let Some(head_end) = head_end else { continue };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                let len: usize = head.lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                count.fetch_add(1, Ordering::SeqCst);
                let reply = r#"{"choices":[{"message":{"content":"{\"fixes\":[]}"}}]}"#;
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, hits)
    }

    fn tone(secs: f64) -> Vec<i16> {
        (0..(secs * RATE as f64) as usize).map(|i| if i % 2 == 0 { 8000 } else { -8000 }).collect()
    }

    fn quiet(secs: f64) -> Vec<i16> {
        vec![0; (secs * RATE as f64) as usize]
    }

    /// Feeds `audio[from..]` 160 ms at a time; `wait` joins each pass as soon
    /// as it starts, as if recognition were instant.
    fn feed(w: &mut EarlyWorker, audio: &[i16], from: usize, wait: bool) {
        let mut len = from;
        while len < audio.len() {
            len = (len + crate::segment::CHUNK).min(audio.len());
            w.heard(&audio[..len], "", "");
            if wait {
                w.join();
            }
        }
    }

    #[test]
    fn segments_tile_the_recording() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, seen) = fake_server(0);
        let ctx = ctx(tmp.path(), &url, 0);
        let mut audio = tone(1.5);
        audio.extend(quiet(1.0));
        audio.extend(tone(2.0));
        audio.extend(quiet(1.0));
        audio.extend(tone(1.0));
        audio.extend(quiet(0.2));
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio, 0, true);
        let e = w.finish(&ctx.log, &audio).unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(e.segments, 2);
        assert_eq!(e.raw, "s0 s1");
        let until = e.until.unwrap();
        assert!(until < audio.len(), "speech after the last cut leaves a tail");
        assert_eq!(seen.iter().map(|s| s.0).sum::<usize>(), until, "segments cover [0, until) once");
        let at = |n: usize| n as f64 / RATE as f64;
        assert!((1.5..2.5).contains(&at(seen[0].0)), "first cut in the first pause: {}", at(seen[0].0));
        assert_eq!(seen[0].1, "Glossary.");
        assert_eq!(seen[1].1, "Glossary. s0", "the previous text follows the prompt");
    }

    #[test]
    fn silent_tail_needs_nothing_more() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, seen) = fake_server(0);
        let ctx = ctx(tmp.path(), &url, 0);
        let mut audio = tone(1.0);
        audio.extend(quiet(0.8));
        audio.extend(tone(1.0));
        audio.extend(quiet(1.2));
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio, 0, true);
        let e = w.finish(&ctx.log, &audio).unwrap();
        assert_eq!(e.until, Some(audio.len()), "no speech after the last cut: nothing left for stop");
        assert_eq!((e.segments, e.raw.as_str()), (2, "s0 s1"));
        let sent: usize = seen.lock().unwrap().iter().map(|s| s.0).sum();
        assert!(sent < audio.len() && sent > audio.len() - RATE as usize, "{sent}");
    }

    #[test]
    fn queued_speech_after_stop_is_left_for_final_recognition() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, _) = fake_server(0);
        let ctx = ctx(tmp.path(), &url, 0);
        let mut audio = tone(1.0);
        audio.extend(quiet(1.0));
        let mut worker = EarlyWorker::new(&ctx);
        feed(&mut worker, &audio, 0, true);
        let cut = worker.cut();
        assert!(cut > 0);

        audio.extend(tone(0.16));
        assert!(worker.observe_speech(&audio));
        let pass = worker.finish(&ctx.log, &audio).unwrap();
        assert_eq!(pass.until, Some(cut));
        assert!(cut < audio.len());
    }

    #[test]
    fn speech_during_a_pass_goes_to_the_next() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, seen) = fake_server(300);
        let ctx = ctx(tmp.path(), &url, 0);
        let mut audio = tone(1.0);
        audio.extend(quiet(0.8));
        audio.extend(tone(1.0));
        audio.extend(quiet(1.2));
        audio.extend(tone(0.5));
        // All of it arrives while the first pass runs: that pass keeps its
        // cut, nothing else starts, and stop gets the rest as the tail.
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio, 0, false);
        let e = w.finish(&ctx.log, &audio).unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!((e.segments, e.raw.as_str()), (1, "s0"));
        assert_eq!(e.until, Some(seen[0].0));
        assert!(e.corrected.is_none());
    }

    #[test]
    fn short_segments_are_speculative() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, seen) = fake_server(0);
        let ctx = ctx(tmp.path(), &url, 2000);
        let mut audio = tone(1.0);
        audio.extend(quiet(0.8)); // 1 s of speech: speculative pass, dropped
        audio.extend(tone(1.5));
        audio.extend(quiet(0.8)); // 2.5 s since the start: kept
        let kept = audio.len();
        audio.extend(tone(1.0));
        audio.extend(quiet(0.8)); // speculative again, and the end
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio[..kept], 0, true);
        assert_eq!(w.done.as_ref().map(|d| d.pass.raw.as_str()), Some("s1"), "the kept segment replaces the speculative one");
        let resumed = audio.len() - (0.8 * RATE as f64) as usize;
        feed(&mut w, &audio[..resumed], kept, true);
        // Stopping during speech: the kept segment, the rest is the tail.
        let e = w.finish(&ctx.log, &audio[..resumed]).unwrap();
        assert_eq!((e.raw.as_str(), e.until), ("s1", Some(seen.lock().unwrap()[1].0)));
        let seen = seen.lock().unwrap().clone();
        assert!(seen[0].0 < seen[1].0, "the kept segment resends the speculative audio");
    }

    #[test]
    fn speculative_pass_ends_the_dictation() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (url, _) = fake_server(0);
        let ctx = ctx(tmp.path(), &url, 6000);
        let mut audio = tone(1.0);
        audio.extend(quiet(1.0));
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio, 0, true);
        let e = w.finish(&ctx.log, &audio).unwrap();
        assert_eq!((e.raw.as_str(), e.until, e.segments), ("s0", Some(audio.len()), 1));
    }

    #[test]
    fn failed_segment_leaves_its_audio_to_stop() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        // Nothing listens here and whisper-cli has no model: every pass fails.
        let ctx = ctx(tmp.path(), "http://127.0.0.1:9", 0);
        let mut audio = tone(1.0);
        audio.extend(quiet(1.0));
        let mut w = EarlyWorker::new(&ctx);
        feed(&mut w, &audio, 0, true);
        assert!(w.finish(&ctx.log, &audio).is_none(), "no segment: stop recognizes the whole clip");
    }

    #[test]
    fn early_correct_zero_skips_llm_during_pause_passes() {
        let _guard = crate::FAKE_EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (whisper_url, _) = fake_server(0);
        let (correct_url, hits) = fake_corrector();
        let mut audio = tone(1.0);
        audio.extend(quiet(1.0));

        // Incremental mode with DICTATE_EARLY_CORRECT=0: Whisper runs, LLM does not.
        let c = ctx_with(tmp.path(), &whisper_url, 0, &[
            ("DICTATE_CORRECT", "1"),
            ("DICTATE_CORRECT_URL", &correct_url),
            ("DICTATE_CORRECT_KEY", "PATH"),
            ("DICTATE_CORRECT_FALLBACK", "0"),
            ("DICTATE_EARLY_CORRECT", "0"),
        ]);
        let mut w = EarlyWorker::new(&c);
        feed(&mut w, &audio, 0, true);
        assert_eq!(w.preview("", ""), ("s0".to_string(), String::new()));
        let e = w.finish(&c.log, &audio).unwrap();
        assert_eq!((e.raw.as_str(), e.clean.as_str(), e.segments), ("s0", "s0", 1));
        assert!(e.corrected.is_none());
        assert!(e.corrected_by.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Whole mode with DICTATE_EARLY_CORRECT=0: Whisper runs, LLM does not.
        let c = ctx_with(tmp.path(), &whisper_url, 0, &[
            ("DICTATE_CORRECT", "1"),
            ("DICTATE_CORRECT_URL", &correct_url),
            ("DICTATE_CORRECT_KEY", "PATH"),
            ("DICTATE_CORRECT_FALLBACK", "0"),
            ("DICTATE_INCREMENTAL", "0"),
            ("DICTATE_EARLY_CORRECT", "0"),
        ]);
        let mut w = EarlyWorker::new(&c);
        feed(&mut w, &audio, 0, true);
        assert_eq!(w.preview("", ""), ("s1".to_string(), String::new()));
        let e = w.finish(&c.log, &audio).unwrap();
        assert_eq!((e.raw.as_str(), e.clean.as_str()), ("s1", "s1"));
        assert!(e.corrected.is_none());
        assert!(e.corrected_by.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Default (DICTATE_EARLY_CORRECT=1): LLM correction runs during the pause pass.
        let c = ctx_with(tmp.path(), &whisper_url, 0, &[
            ("DICTATE_CORRECT", "1"),
            ("DICTATE_CORRECT_URL", &correct_url),
            ("DICTATE_CORRECT_KEY", "PATH"),
            ("DICTATE_CORRECT_FALLBACK", "0"),
        ]);
        let mut w = EarlyWorker::new(&c);
        feed(&mut w, &audio, 0, true);
        let e = w.finish(&c.log, &audio).unwrap();
        assert_eq!(e.corrected.as_deref(), Some("s2"));
        assert_eq!(e.corrected_by.as_deref(), Some("correct"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn request_correct_roundtrip_and_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ctx_with(tmp.path(), "", 0, &[]);
        // No socket -> None (caller falls back to local Corrector).
        assert!(request_correct(&c.paths, "hi", "Rust", &[], Duration::from_secs(1)).is_none());

        // Mock socket replying with CorrectReply JSON.
        let sock = socket_path(&c.paths);
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                let payload = line.trim().strip_prefix("correct ").unwrap();
                let req: CorrectReq = serde_json::from_str(payload).unwrap();
                assert_eq!(req.terms, "Rust");
                if idx == 0 {
                    assert_eq!(req.recent_context, vec!["prev"]);
                    let reply = CorrectReply {
                        ok: Some(crate::correct::Corrected {
                            text: format!("{}!", req.text),
                            via: "groq".into(),
                        }),
                        err: None,
                    };
                    writeln!(conn, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                } else {
                    // Simulate older daemon replying unknown request -> client returns None.
                    writeln!(conn, "error unknown request").unwrap();
                }
            }
        });

        let ok = request_correct(
            &c.paths,
            "hello",
            "Rust",
            &["prev".to_string()],
            Duration::from_secs(2),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.text, "hello!");
        assert_eq!(ok.via, "groq");

        let fallback = request_correct(&c.paths, "hello", "Rust", &[], Duration::from_secs(2));
        assert!(fallback.is_none());
        server.join().unwrap();
    }

    #[test]
    fn keep_tail_hands_over_the_last_whole_frames() {
        /// Reads of awkward sizes, so chunks end in the middle of a frame.
        struct Uneven(std::io::Cursor<Vec<u8>>, usize);
        impl Read for Uneven {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1 = self.1 % 7 + 1;
                let n = self.1.min(buf.len());
                self.0.read(&mut buf[..n])
            }
        }
        let frame = 4;
        let pcm: Vec<u8> = (0..200u8).flat_map(|i| [i, 1, 2, 3]).collect();
        for reads in [1, 5, 50, 97] {
            let mut out = Uneven(std::io::Cursor::new(pcm.clone()), 0);
            let mut n = 0;
            let mut all = keep_tail(&mut out, frame, 40, || { n += 1; n == reads }).unwrap();
            assert!(all.len() < 40 + frame, "{}", all.len());
            out.read_to_end(&mut all).unwrap();
            assert_eq!(all.len() % frame, 0);
            assert!(pcm.ends_with(&all), "misaligned after {reads} reads");
        }
        let mut out = std::io::Cursor::new(pcm);
        assert!(keep_tail(&mut out, frame, 40, || false).is_none(), "a dead recorder hands over nothing");
    }

    #[test]
    fn request_transcribe_roundtrip_and_style_parse() {
        assert_eq!(parse_transcript_style("clean"), TranscriptStyle::Clean);
        assert_eq!(parse_transcript_style("VERBATIM"), TranscriptStyle::Verbatim);
        assert_eq!(parse_transcript_style("default"), TranscriptStyle::Default);

        let tmp = tempfile::tempdir().unwrap();
        let c = ctx_with(tmp.path(), "", 0, &[]);
        assert!(request_transcribe(&c.paths, Path::new("/tmp/a.wav"), 0, "en", "clean").is_none());

        let sock = socket_path(&c.paths);
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                let payload = line.trim().strip_prefix("transcribe ").unwrap();
                let req: TranscribeReq = serde_json::from_str(payload).unwrap();
                assert_eq!(req.language, "en");
                assert_eq!(req.style, "clean");
                if idx == 0 {
                    assert_eq!(req.from_sample, 1600);
                    let reply = TranscribeReply { ok: Some("final text".into()), err: None };
                    writeln!(conn, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                } else {
                    writeln!(conn, "error unknown request").unwrap();
                }
            }
        });

        let ok = request_transcribe(&c.paths, Path::new("/tmp/a.wav"), 1600, "en", "clean")
            .unwrap()
            .unwrap();
        assert_eq!(ok, "final text");
        let fallback = request_transcribe(&c.paths, Path::new("/tmp/a.wav"), 0, "en", "clean");
        assert!(fallback.is_none());
        server.join().unwrap();
    }

    #[test]
    fn the_elevenlabs_fallback_loads_only_when_a_request_needs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let model = |mode: &str| {
            let extra = [("DICTATE_FINAL", mode), ("DICTATE_FINAL_MODEL", "/nonexistent/final.gguf")];
            FinalModel::for_ctx(&ctx_with(tmp.path(), "", 0, &extra))
        };
        assert!(model("whisper").is_none());
        assert_ne!(model("transcribe").unwrap().status(), "on-demand");

        let fallback = model("elevenlabs").unwrap();
        assert_eq!(fallback.status(), "on-demand");
        assert!(fallback.transcribe(&[0; 1600], "en", "clean").is_err());
        let asked = Instant::now();
        while fallback.engine.get().is_none() {
            assert!(asked.elapsed() < Duration::from_secs(20), "the request did not load the model");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fallback.status(), "none");
    }

    #[test]
    fn thread_defaults_avoid_cpu_pool_storm_on_gpu_backends() {
        assert_eq!(default_stream_threads("Vulkan0"), 1);
        assert_eq!(default_stream_threads("MTL0"), 1);
        assert_eq!(default_stream_threads("CPU"), 0);
        assert_eq!(default_stream_threads("cpu"), 0);
        assert_eq!(default_final_threads("Vulkan0"), 4);
        assert_eq!(default_final_threads("CPU"), 0);

        let tmp = tempfile::tempdir().unwrap();
        let c = ctx_with(tmp.path(), "", 0, &[("DICTATE_STREAM_THREADS", "2"), ("DICTATE_FINAL_THREADS", "3")]);
        assert_eq!(configured_threads(&c, "DICTATE_STREAM_THREADS"), Some(2));
        assert_eq!(configured_threads(&c, "DICTATE_FINAL_THREADS"), Some(3));
        let bad = ctx_with(tmp.path(), "", 0, &[("DICTATE_STREAM_THREADS", "-1")]);
        assert_eq!(configured_threads(&bad, "DICTATE_STREAM_THREADS"), None);
    }
}
