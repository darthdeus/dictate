//! OpenAI Realtime live transcription (`DICTATE_FINAL=openai-live`).
//!
//! Streams 16 kHz mono PCM (upsampled 2:3 to 24 kHz as required by the
//! Realtime API) over `wss://api.openai.com/v1/realtime?intent=transcription`
//! using `gpt-live-transcribe` while the user holds the talk key.
//!
//! Incoming `conversation.item.input_audio_transcription.delta` events update
//! the live overlay in real time; on key release `input_audio_buffer.commit`
//! returns the final transcript (`completed`) with low tail latency. If the
//! socket fails or times out, `finish()` returns `None` so `dictate stop`
//! seamlessly falls back to the local model (Cohere 2.0 / Whisper).

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::config::Config;
use crate::pipeline::{append_log, Ctx};
use crate::wav::{self, RATE};

pub const URL: &str = "wss://api.openai.com/v1/realtime?intent=transcription";
pub const DEFAULT_MODEL: &str = "gpt-live-transcribe";
const MAX_KEYWORD_CHARS: usize = 64;
const MAX_KEYWORDS: usize = 500;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

enum Cmd {
    Audio(Vec<i16>),
    Reset,
    Commit { audio_secs: f64 },
    Cancel,
}

/// Completed live transcript plus the `commit -> completed` wait time in ms.
pub struct LiveResult {
    pub transcript: String,
    pub commit_ms: f64,
}

/// Handle owned by `daemon::process_capture` for one recording.
pub struct LiveSession {
    tx: Sender<Cmd>,
    preview: Arc<Mutex<String>>,
    dirty: Arc<AtomicBool>,
    handle: Option<JoinHandle<Option<LiveResult>>>,
}

impl LiveSession {
    /// Starts a live transcription WebSocket session in the background if
    /// `DICTATE_FINAL=openai-live` and `OPENAI_API_KEY` is available.
    pub fn start(ctx: &Ctx) -> Option<Self> {
        if ctx.c("DICTATE_FINAL", "whisper") != "openai-live" {
            return None;
        }
        let key = match crate::correct::key("OPENAI_API_KEY") {
            Ok(k) => k,
            Err(e) => {
                append_log(&ctx.log, &format!("note: openai-live unavailable: {e:#}"));
                return None;
            }
        };
        let model = ctx.c("DICTATE_OPENAI_MODEL", DEFAULT_MODEL);
        let lang = ctx.c("DICTATE_LANG", "en");
        let lang = if lang == "auto" { String::new() } else { lang };
        let prompt = ctx.c("DICTATE_PROMPT", "");
        let base_terms = ctx.terms();
        let want_screen = ctx.c("DICTATE_SCREEN_TERMS", "0") == "1";
        let rundir = ctx.paths.rundir.clone();
        let timeout = Duration::from_secs_f64(
            ctx.c("DICTATE_OPENAI_TIMEOUT", "5")
                .parse::<f64>()
                .unwrap_or(5.0)
                .clamp(1.0, 30.0),
        );
        let meter = crate::usage::Meter::new(&ctx.state_dir(), &ctx.cfg, "final");
        let log = ctx.log.clone();

        let (tx, rx) = mpsc::channel();
        let preview = Arc::new(Mutex::new(String::new()));
        let dirty = Arc::new(AtomicBool::new(false));
        let preview_w = Arc::clone(&preview);
        let dirty_w = Arc::clone(&dirty);

        let handle = std::thread::spawn(move || {
            let screen = if want_screen {
                load_screen_terms(&rundir)
            } else {
                Vec::new()
            };
            let keywords = sanitize_keywords(&base_terms, &screen, MAX_KEYWORDS);
            let cfg = SessionCfg {
                key,
                model,
                lang,
                keywords,
                prompt,
                timeout,
                meter,
                log: log.clone(),
            };
            match run_session(cfg, rx, preview_w, dirty_w) {
                Ok(res) => res,
                Err(e) => {
                    append_log(
                        &log,
                        &format!("note: openai-live failed, using the local fallback: {e:#}"),
                    );
                    None
                }
            }
        });

        Some(Self {
            tx,
            preview,
            dirty,
            handle: Some(handle),
        })
    }

    /// Queues a 16 kHz mono PCM chunk for streaming (non-blocking).
    pub fn push(&self, mono: &[i16]) {
        if !mono.is_empty() {
            let _ = self.tx.send(Cmd::Audio(mono.to_vec()));
        }
    }

    /// Clears the server audio buffer after a mid-dictation edit cut.
    pub fn reset(&self) {
        if let Ok(mut p) = self.preview.lock() {
            p.clear();
        }
        self.dirty.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Cmd::Reset);
    }

    /// True if new delta text arrived since the last check.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }

    /// Accumulated live delta text so far (empty until the first delta arrives).
    pub fn preview_text(&self) -> String {
        self.preview
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Cancels the session without committing (for `dictate cancel` or silent/short clips).
    pub fn cancel(mut self) {
        let _ = self.tx.send(Cmd::Cancel);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Commits all buffered audio and waits for the final transcript.
    /// Returns `None` if the clip is too short/silent or OpenAI failed.
    pub fn finish(mut self, audio: &[i16], min_peak_db: f64) -> Option<LiveResult> {
        let audio_secs = audio.len() as f64 / RATE as f64;
        if audio_secs < 0.5 || (wav::peak_db(audio) as f64) < min_peak_db {
            let _ = self.tx.send(Cmd::Cancel);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            return None;
        }
        let _ = self.tx.send(Cmd::Commit { audio_secs });
        self.handle.take().and_then(|h| h.join().ok().flatten())
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Cancel);
    }
}

struct SessionCfg {
    key: String,
    model: String,
    lang: String,
    keywords: Vec<String>,
    prompt: String,
    timeout: Duration,
    meter: crate::usage::Meter,
    log: std::path::PathBuf,
}

fn load_screen_terms(rundir: &std::path::Path) -> Vec<String> {
    if cfg!(test) {
        return Vec::new();
    }
    if let Ok(raw) = std::fs::read_to_string(crate::target::locked_target_path(rundir)) {
        if let Ok(t) = serde_json::from_str::<crate::target::LockedTarget>(&raw) {
            if let Some(pane) = t.tmux_pane.as_deref().filter(|s| !s.is_empty()) {
                return crate::target::screen_terms(
                    pane,
                    t.pane_path.as_deref().map(std::path::Path::new),
                );
            }
        }
    }
    crate::x11::X::connect()
        .ok()
        .and_then(|x| x.active_window_pid())
        .and_then(|pid| {
            let pane = crate::target::active_tmux_pane(pid)?;
            let dir = crate::target::tmux_pane_path(pid);
            Some(crate::target::screen_terms(&pane, dir.as_deref()))
        })
        .unwrap_or_default()
}

/// Stateful 2:3 linear upsampler from 16 kHz to 24 kHz mono PCM16.
#[derive(Default)]
pub struct Upsampler16To24 {
    carry: Option<i16>,
}

impl Upsampler16To24 {
    /// Appends 16 kHz samples and returns 24 kHz PCM16 little-endian bytes.
    pub fn push(&mut self, input: &[i16]) -> Vec<u8> {
        if input.is_empty() {
            return Vec::new();
        }
        let mut combined = Vec::with_capacity(input.len() + usize::from(self.carry.is_some()));
        if let Some(c) = self.carry.take() {
            combined.push(c);
        }
        combined.extend_from_slice(input);
        let pairs = combined.len() / 2;
        if combined.len() % 2 == 1 {
            self.carry = combined.last().copied();
        }
        let mut bytes = Vec::with_capacity(pairs * 3 * 2);
        for i in 0..pairs {
            let a = combined[2 * i] as i32;
            let b = combined[2 * i + 1] as i32;
            let c = combined.get(2 * i + 2).copied().map_or(b, i32::from);
            let s0 = a as i16;
            let s1 = ((a + 2 * b) / 3) as i16;
            let s2 = ((2 * b + c) / 3) as i16;
            bytes.extend_from_slice(&s0.to_le_bytes());
            bytes.extend_from_slice(&s1.to_le_bytes());
            bytes.extend_from_slice(&s2.to_le_bytes());
        }
        bytes
    }

    pub fn reset(&mut self) {
        self.carry = None;
    }
}

fn tcp_stream_mut(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Option<&mut TcpStream> {
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::Rustls(tls) => Some(tls.get_mut()),
        _ => None,
    }
}

fn set_read_timeout(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, d: Option<Duration>) {
    if let Some(tcp) = tcp_stream_mut(ws) {
        let _ = tcp.set_read_timeout(d);
    }
}

fn is_timeout_err(err: &tungstenite::Error) -> bool {
    matches!(
        err,
        tungstenite::Error::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
    )
}

fn build_session_update(cfg: &SessionCfg) -> serde_json::Value {
    let mut transcription = serde_json::Map::new();
    transcription.insert("model".into(), serde_json::Value::String(cfg.model.clone()));
    if !cfg.lang.is_empty() {
        transcription.insert(
            "languages".into(),
            serde_json::Value::Array(vec![serde_json::Value::String(cfg.lang.clone())]),
        );
    }
    if !cfg.keywords.is_empty() {
        transcription.insert(
            "keywords".into(),
            serde_json::Value::Array(
                cfg.keywords
                    .iter()
                    .map(|k| serde_json::Value::String(k.clone()))
                    .collect(),
            ),
        );
    }
    if !cfg.prompt.trim().is_empty() {
        transcription.insert(
            "prompt".into(),
            serde_json::Value::String(cfg.prompt.clone()),
        );
    }
    serde_json::json!({
        "type": "session.update",
        "session": {
            "type": "transcription",
            "audio": {
                "input": {
                    "format": { "type": "audio/pcm", "rate": 24000 },
                    "transcription": serde_json::Value::Object(transcription),
                    "turn_detection": null
                }
            }
        }
    })
}

fn send_audio_chunk(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    upsampler: &mut Upsampler16To24,
    mono: &[i16],
) -> Result<()> {
    let pcm24 = upsampler.push(mono);
    if pcm24.is_empty() {
        return Ok(());
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&pcm24);
    let msg = serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": encoded,
    });
    ws.send(Message::Text(msg.to_string().into()))
        .context("sending audio chunk")?;
    Ok(())
}

fn connect_ws(api_key: &str) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
    let mut req = URL.into_client_request().context("building websocket request")?;
    let auth = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .context("invalid OPENAI_API_KEY header")?;
    req.headers_mut().insert("Authorization", auth);
    let (mut ws, _) = tungstenite::connect(req).context("connecting to OpenAI Realtime API")?;
    set_read_timeout(&mut ws, Some(CONNECT_TIMEOUT));
    Ok(ws)
}

fn read_json_event(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Result<Option<serde_json::Value>> {
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let v: serde_json::Value =
                    serde_json::from_str(&text).context("parsing server event")?;
                return Ok(Some(v));
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => bail!("server closed websocket"),
            Ok(_) => {}
            Err(e) if is_timeout_err(&e) => return Ok(None),
            Err(e) => return Err(e).context("reading websocket"),
        }
    }
}

fn extract_error(ev: &serde_json::Value) -> String {
    ev.pointer("/error/message")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| ev.to_string())
}

fn run_session(
    cfg: SessionCfg,
    rx: Receiver<Cmd>,
    preview: Arc<Mutex<String>>,
    dirty: Arc<AtomicBool>,
) -> Result<Option<LiveResult>> {
    let mut ws = connect_ws(&cfg.key)?;
    // Expect `session.created`, then configure with `session.update`.
    let created = read_json_event(&mut ws)?.context("timed out waiting for session.created")?;
    if created.get("type").and_then(|v| v.as_str()) == Some("error") {
        bail!("{}", extract_error(&created));
    }
    let update = build_session_update(&cfg);
    ws.send(Message::Text(update.to_string().into()))
        .context("sending session.update")?;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let Some(ev) = read_json_event(&mut ws)? else {
            if Instant::now() >= deadline {
                bail!("timed out waiting for session.updated");
            }
            continue;
        };
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("session.updated") => break,
            Some("error") => bail!("{}", extract_error(&ev)),
            _ => {
                if Instant::now() >= deadline {
                    bail!("timed out waiting for session.updated");
                }
            }
        }
    }

    // Switch to short poll reads so one thread interleaves audio uploads and live deltas.
    set_read_timeout(&mut ws, Some(Duration::from_millis(20)));
    let mut upsampler = Upsampler16To24::default();
    let mut committed_at: Option<(Instant, f64)> = None;
    let mut sent_any_audio = false;

    loop {
        // Drain every queued audio/control command before polling incoming events.
        loop {
            match rx.try_recv() {
                Ok(Cmd::Audio(samples)) => {
                    if committed_at.is_none() {
                        send_audio_chunk(&mut ws, &mut upsampler, &samples)?;
                        sent_any_audio = true;
                    }
                }
                Ok(Cmd::Reset) => {
                    if committed_at.is_none() {
                        upsampler.reset();
                        sent_any_audio = false;
                        ws.send(Message::Text(r#"{"type":"input_audio_buffer.clear"}"#.into()))
                            .context("clearing audio buffer")?;
                    }
                }
                Ok(Cmd::Commit { audio_secs }) => {
                    if !sent_any_audio {
                        let _ = ws.close(None);
                        return Ok(None);
                    }
                    ws.send(Message::Text(r#"{"type":"input_audio_buffer.commit"}"#.into()))
                        .context("committing audio buffer")?;
                    committed_at = Some((Instant::now(), audio_secs));
                }
                Ok(Cmd::Cancel) => {
                    let _ = ws.close(None);
                    return Ok(None);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if committed_at.is_none() {
                        let _ = ws.close(None);
                        return Ok(None);
                    }
                    break;
                }
            }
        }

        if let Some((t_commit, audio_secs)) = committed_at {
            if t_commit.elapsed() >= cfg.timeout {
                let elapsed_ms = t_commit.elapsed().as_secs_f64() * 1000.0;
                cfg.meter.record(crate::usage::ApiCall {
                    api: "openai-live".into(),
                    model: cfg.model.clone(),
                    audio_secs,
                    ms: elapsed_ms,
                    ok: false,
                    usd: audio_secs / 3600.0 * cfg.meter.openai_hour,
                    ..Default::default()
                });
                let _ = ws.close(None);
                bail!("timed out waiting for completed after {:.1}s", cfg.timeout.as_secs_f64());
            }
        }

        if let Some(ev) = read_json_event(&mut ws)? {
            match ev.get("type").and_then(|v| v.as_str()) {
                Some("conversation.item.input_audio_transcription.delta") => {
                    if let Some(delta) = ev.get("delta").and_then(|v| v.as_str()) {
                        if !delta.is_empty() {
                            if let Ok(mut p) = preview.lock() {
                                p.push_str(delta);
                            }
                            dirty.store(true, Ordering::SeqCst);
                        }
                    }
                }
                Some("conversation.item.input_audio_transcription.completed") => {
                    let transcript = ev
                        .get("transcript")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let (commit_ms, audio_secs) = match committed_at {
                        Some((t, secs)) => (t.elapsed().as_secs_f64() * 1000.0, secs),
                        None => (0.0, 0.0),
                    };
                    let billed_secs = ev
                        .pointer("/usage/seconds")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(audio_secs);
                    cfg.meter.record(crate::usage::ApiCall {
                        api: "openai-live".into(),
                        model: cfg.model.clone(),
                        audio_secs: billed_secs,
                        ms: commit_ms,
                        ok: true,
                        usd: billed_secs / 3600.0 * cfg.meter.openai_hour,
                        ..Default::default()
                    });
                    append_log(
                        &cfg.log,
                        &format!(
                            "{} openai-live: completed in {commit_ms:.0} ms ({billed_secs:.1}s billed)",
                            crate::history::local_iso_now()
                        ),
                    );
                    let _ = ws.close(None);
                    return Ok(Some(LiveResult {
                        transcript,
                        commit_ms,
                    }));
                }
                Some("error") => {
                    let msg = extract_error(&ev);
                    if let Some((t, secs)) = committed_at {
                        cfg.meter.record(crate::usage::ApiCall {
                            api: "openai-live".into(),
                            model: cfg.model.clone(),
                            audio_secs: secs,
                            ms: t.elapsed().as_secs_f64() * 1000.0,
                            ok: false,
                            usd: secs / 3600.0 * cfg.meter.openai_hour,
                            ..Default::default()
                        });
                    }
                    let _ = ws.close(None);
                    bail!("{msg}");
                }
                _ => {}
            }
        }
    }
}

/// Sanitizes glossary + screen terms for OpenAI Realtime `keywords`:
/// single-line, no `<`, `>`, `\r`, `\n`, deduplicated case-insensitively.
pub fn sanitize_keywords(terms: &str, screen: &[String], max: usize) -> Vec<String> {
    crate::target::merge_terms(terms, screen)
        .split(',')
        .map(|t| {
            t.replace(['<', '>', '\r', '\n'], "")
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty() && t.chars().count() <= MAX_KEYWORD_CHARS)
        .take(max)
        .collect()
}

pub fn model_from_config(cfg: &Config) -> String {
    cfg.get_or("DICTATE_OPENAI_MODEL", DEFAULT_MODEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsampler_produces_exact_three_to_two_ratio_across_chunks() {
        let mut up = Upsampler16To24::default();
        // 160 ms at 16 kHz = 2560 samples -> 3840 samples at 24 kHz (7680 bytes).
        let chunk = vec![1000i16; 2560];
        let out = up.push(&chunk);
        assert_eq!(out.len(), 3840 * 2);
        for &pair in out.as_chunks::<2>().0 {
            assert_eq!(i16::from_le_bytes(pair), 1000);
        }

        // Odd chunk boundary carries smoothly into the next chunk.
        let mut up2 = Upsampler16To24::default();
        let a = up2.push(&[0, 300, 600]);
        let b = up2.push(&[900]);
        assert_eq!(a.len() + b.len(), 6 * 2);
    }

    #[test]
    fn sanitize_keywords_strips_disallowed_chars_and_dedups() {
        let screen = vec!["<bad>".into(), "locika".into(), "gi_probe".into()];
        let out = sanitize_keywords("Locika, Rust, bad\nline", &screen, 10);
        assert_eq!(out, vec!["Locika", "Rust", "badline", "bad", "gi_probe"]);
    }

    /// Manual end-to-end check against the real OpenAI Realtime endpoint.
    #[test]
    #[ignore]
    fn smoke_test_live_websocket() {
        let key = crate::correct::key("OPENAI_API_KEY").expect("OPENAI_API_KEY");
        let hist = crate::pipeline::Ctx::from_env().unwrap().history.dir;
        let wav = std::fs::read_dir(&hist)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("audio.wav"))
            .find(|p| std::fs::metadata(p).is_ok_and(|m| (40_000..160_000).contains(&m.len())))
            .expect("short wav in history");
        let samples = crate::wav::read_mono16(&wav).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let (tx, rx) = mpsc::channel();
        let preview = Arc::new(Mutex::new(String::new()));
        let dirty = Arc::new(AtomicBool::new(false));
        let scfg = SessionCfg {
            key,
            model: DEFAULT_MODEL.to_string(),
            lang: "en".to_string(),
            keywords: vec!["dictate".into(), "Locika".into()],
            prompt: String::new(),
            timeout: Duration::from_secs(10),
            meter: crate::usage::Meter::new(tmp.path(), &cfg, "final"),
            log: tmp.path().join("smoke.log"),
        };
        let p2 = Arc::clone(&preview);
        let d2 = Arc::clone(&dirty);
        let h = std::thread::spawn(move || run_session(scfg, rx, p2, d2));
        for chunk in samples.chunks(2560) {
            tx.send(Cmd::Audio(chunk.to_vec())).unwrap();
            std::thread::sleep(Duration::from_millis(60));
        }
        tx.send(Cmd::Commit {
            audio_secs: samples.len() as f64 / RATE as f64,
        })
        .unwrap();
        let res = h.join().unwrap().unwrap().expect("LiveResult");
        eprintln!(
            "smoke_test_live_websocket: commit_ms={:.0} preview={:?} transcript={:?}",
            res.commit_ms,
            preview.lock().unwrap().as_str(),
            res.transcript
        );
        assert!(!res.transcript.is_empty());
    }
}
