//! Diagnostics, server, calibration, replay, and benchmark subcommands:
//! `demo`, `doctor`, `level`, `meter`, `serve`, `scan`, `bench`, `segbench`,
//! and `replay`.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::audio;
use crate::pipeline::{
    notify, now_unix, server_up, transcribe_to_text, uid_string, Ctx, FinalPass, TextOutcome,
};
use crate::state;
use crate::text;
use crate::transcribe::{self, Engine, ParakeetConfig};
use crate::wav;

// ------------------------------------------------------------------ replay

/// `replay [n]`: run the newest `n` saved dictations back through the same
/// audio → text path as `stop` and compare against the transcript saved at
/// the time. Read-only: no history writes, overlay, or delivery. Entries
/// cleaned by the LLM pass are skipped, since replay never calls it.
///
/// A difference is not automatically a regression — prompt, model, or
/// config may have changed since the recording — but on unchanged config it
/// should be rare. Returns the exit code: 0 identical, 1 any difference.
pub fn cmd_replay(ctx: &Ctx, n: usize) -> Result<i32> {
    let (mut total, mut same) = (0, 0);
    for entry in ctx.history.entries()? {
        if total == n {
            break;
        }
        let wav = entry.join("audio.wav");
        let Ok(saved) = std::fs::read_to_string(entry.join("transcript.txt")) else { continue };
        if !wav.is_file() || entry.join("transcript.cleaned.txt").exists() {
            continue;
        }
        total += 1;
        let id = entry.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let started = now_unix();
        let now = match transcribe_to_text(ctx, &wav, None, "fast", None) {
            Ok(TextOutcome::Ready { text, .. }) => text,
            Ok(TextOutcome::Silence(_)) => "<silence>".into(),
            Ok(TextOutcome::NoSpeech) => "<no speech>".into(),
            Ok(TextOutcome::Noise(t)) => format!("<noise: {t}>"),
            Err(e) => format!("<error: {e:#}>"),
        };
        let ms = (now_unix() - started) * 1000.0;
        if now.trim() == saved.trim() {
            same += 1;
            println!("same  {id}  {ms:5.0}ms");
        } else {
            println!("DIFF  {id}  {ms:5.0}ms");
            println!("      saved: {}", saved.trim());
            println!("      now:   {}", now.trim());
        }
    }
    println!("{same}/{total} identical");
    Ok(if same == total { 0 } else { 1 })
}

// -------------------------------------------------------------------- demo

/// Visual-only walkthrough: no mic, transcribe, clipboard, or typing.
pub fn cmd_demo(ctx: &Ctx) -> Result<()> {
    if state::read_live_pid(&ctx.paths.pidfile).is_some() {
        anyhow::bail!("Finish the current recording before running the demo.");
    }
    let done: u64 = ctx.c("DICTATE_OSD_DONE_MS", "1000").parse().unwrap_or(1000);
    notify(ctx, "\u{1f3a4} recording\u{2026}", "", 30000);
    std::thread::sleep(std::time::Duration::from_secs(1));
    notify(ctx, "\u{1f3a4} A quieter panel, with room to follow your thoughts.", "", 30000);
    std::thread::sleep(std::time::Duration::from_secs(2));
    notify(ctx, "\u{1f3a4} A quieter panel, with room to follow your thoughts. Live text stays readable as you keep speaking.", "", 30000);
    std::thread::sleep(std::time::Duration::from_secs(2));
    notify(ctx, "\u{23f3} Transcribing", "", 30000);
    std::thread::sleep(std::time::Duration::from_secs(2));
    notify(ctx, "\u{23f3} Polishing wording", "A quieter panel, with room to follow your thoughts.", 30000);
    std::thread::sleep(std::time::Duration::from_secs(2));
    notify(ctx, "A quieter panel, with room to follow your thoughts.", "", done);
    Ok(())
}

// ------------------------------------------------------------------- doctor

/// Full `dictate doctor` port. Returns exit code (0 ok, 1 problems).
/// Levels mirror bash: `ok`, non-fatal `warn`, fatal `MISS` (rc=1).
pub fn cmd_doctor(ctx: &Ctx) -> i32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Level {
        Ok,
        Warn,
        Miss,
    }
    let mut rc = 0;
    let mut show = |level: Level, msg: String| {
        if level == Level::Miss {
            rc = 1;
        }
        let tag = match level {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Miss => "MISS",
        };
        println!("  {tag}    {msg}");
    };
    for b in ["ffmpeg", "ffprobe", "xdotool", "pactl", "jq", "curl", "python3", "timeout", "flock", "pgrep", "pkill", "awk", "sha256sum"] {
        let found = crate::doctor::lookup_in_path(b);
        show(if found { Level::Ok } else { Level::Miss }, b.to_string());
    }
    if crate::doctor::lookup_in_path("pw-record") {
        show(Level::Ok, "pw-record (PipeWire capture)".into());
    } else {
        show(Level::Warn, "pw-record missing — ffmpeg PulseAudio capture will be used".into());
    }
    if crate::doctor::lookup_in_path("dunstify") || crate::doctor::lookup_in_path("notify-send") {
        show(Level::Ok, "desktop notifications (failure fallback)".into());
    } else {
        show(Level::Warn, "no desktop notification command — overlay failures only reach the log".into());
    }
    if ctx.c("DICTATE_OSD_BACKEND", "gtk") == "gtk" {
        show(
            if crate::doctor::lookup_in_path("nix-build") { Level::Ok } else { Level::Miss },
            "nix-build (GTK overlay runtime)".into(),
        );
    } else {
        // Non-fatal: the feh image backend is bash-only (see README port
        // notes); text delivery still works, only the overlay stays dark.
        show(Level::Warn, "DICTATE_OSD_BACKEND=feh is bash-only; this binary shows no overlay".into());
    }
    let (engine_bin, engine_label, model) = match ctx.engine() {
        Engine::Parakeet => ("parakeet-cli", "parakeet-cli (selected engine)", ctx.parakeet_model()),
        Engine::Whisper => ("whisper-cli", "whisper-cli (selected engine)", ctx.model()),
    };
    show(
        if crate::doctor::lookup_in_path(engine_bin) { Level::Ok } else { Level::Miss },
        engine_label.into(),
    );
    if Path::new(&model).exists() {
        show(Level::Ok, format!("model {model}"));
    } else {
        show(Level::Miss, format!("model {model}"));
        println!("        install whisper.cpp and download a compatible ggml model");
        println!("        see the project README for setup instructions");
    }
    if ctx.c("DICTATE_VAD", "0") == "1" {
        // Same default as stop: an unset key still resolves to the standard
        // Silero model instead of reporting a missing empty path.
        let vm = ctx.vad_model();
        show(
            if Path::new(&vm).exists() { Level::Ok } else { Level::Miss },
            format!("vad   enabled, {vm}"),
        );
    } else {
        show(Level::Ok, "vad   disabled (enable with DICTATE_VAD=1 if needed)".into());
    }
    let sm = ctx.stream_model();
    if Path::new(&sm).exists() {
        show(Level::Ok, format!("stream model {sm}"));
    } else {
        show(Level::Warn, format!("stream model missing: {sm}"));
    }
    if ctx.uses_final_model() {
        let fm = ctx.final_model();
        if Path::new(&fm).exists() {
            show(Level::Ok, format!("final model {fm} (style={})", ctx.final_style()));
        } else {
            show(Level::Miss, format!("final model {fm}"));
        }
        match crate::daemon::request(&ctx.paths, "final-status").as_deref() {
            Some("loading") => show(Level::Ok, "daemon: the final model is still loading; dictation already works".into()),
            Some("on-demand") => show(Level::Ok, "daemon: the fallback model loads when ElevenLabs fails".into()),
            Some(s) if s.starts_with("ok ") => {
                show(Level::Ok, format!("final daemon resident: {}", s.trim_start_matches("ok ")));
            }
            Some("none") => {
                show(Level::Warn, "final daemon has no resident final model — restart dictate-daemon".into());
            }
            _ => {
                show(Level::Warn, "dictate-daemon not running — final pass will fall back to whisper".into());
            }
        }
    }
    if ctx.engine() == Engine::Parakeet {
        show(Level::Ok, "server not used by parakeet engine".into());
    } else if server_up(&ctx.server()) {
        show(Level::Ok, format!("server {} (resident)", ctx.server()));
    } else if ctx.uses_final_model() {
        show(Level::Ok, format!("server {} not running (using resident transcribe final model)", ctx.server()));
    } else {
        show(Level::Warn, format!("server {} unreachable — falling back to whisper-cli", ctx.server()));
        println!("        start it with: dictate serve");
    }
    // Disk space (>1GiB free required).
    let df = std::process::Command::new("df")
        .args(["-Pk", &ctx.paths.datadir.display().to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    show(
        if crate::doctor::df_has_space(&df) { Level::Ok } else { Level::Miss },
        format!("space on {}", ctx.paths.datadir.display()),
    );
    // History.
    if ctx.history.enabled {
        show(
            if ctx.paths.history_dir.is_dir() { Level::Ok } else { Level::Miss },
            format!("history {}", ctx.paths.history_dir.display()),
        );
    } else {
        show(Level::Warn, "history disabled — failed pastes and audio will not be retained".into());
    }
    // Stray recorders.
    let strays = state::stray_recorder_pids(&uid_string(), state::RECORDER_PATTERN);
    if strays.is_empty() {
        show(Level::Ok, "no stray recorders".into());
    } else {
        show(Level::Miss, format!("stray recorder(s) still running: {strays:?}"));
        println!("        they hold disk even after deletion — fix: dictate stop");
    }
    // Mic present in pactl sources.
    let mic_ok = mic_present(&ctx.mic());
    show(if mic_ok { Level::Ok } else { Level::Miss }, format!("mic   {}", ctx.mic()));
    if !mic_ok {
        println!("        available sources:");
        if let Ok(o) = std::process::Command::new("pactl").args(["list", "short", "sources"]).output() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Some(name) = line.split_whitespace().nth(1) {
                    println!("          {name}");
                }
            }
        }
    }
    // The example keyd integration sends F19 for a press/release binding;
    // `dictate hotkey` clears its keysyms while it listens. Informational;
    // start/stop/toggle do not require it.
    let line = std::process::Command::new("xmodmap").args(["-pke"]).output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines()
            .find(|l| l.starts_with("keycode 197 ="))
            .map(|l| l["keycode 197 =".len()..].trim().to_string()));
    let (level, msg) = match line.as_deref() {
        Some("") => (Level::Ok, "keycode 197 has no keysym (`dictate hotkey` is listening)".into()),
        Some(syms) if syms.starts_with("F19") => (Level::Ok, "keysym F19 on keycode 197".into()),
        _ => (Level::Warn, "keycode 197 is not F19 — configure your own press/release binding if needed".into()),
    };
    show(level, msg);
    // A held key can autorepeat and re-fire the press binding; the pidfile
    // guard survives it, but repeat-off for the key is preferable (bash
    // parses the same xset 256-bit mask, LSB-first within each byte).
    match autorepeat_197() {
        None => show(Level::Warn, "could not parse the xset autorepeat mask".into()),
        Some(true) => {
            show(Level::Warn, "autorepeat is ON for keycode 197 — run: xset -r 197".into());
            println!("        (disable repeat for this key in your input configuration)");
        }
        Some(false) => show(Level::Ok, "autorepeat off for keycode 197".into()),
    }
    // Duplicate `dictate hotkey` listeners both read XInput2 raw events and
    // fire every action twice.
    let hotkey_pids = state::hotkey_listener_pids(&uid_string());
    match hotkey_pids.len() {
        0 => {}
        1 => show(Level::Ok, "single dictate hotkey listener".into()),
        _ => show(
            Level::Warn,
            format!("duplicate dictate hotkey listeners running: {hotkey_pids:?}"),
        ),
    }
    // Correction is optional (a failure pastes the whisper text), so its
    // problems are warnings: they went unnoticed for a day on 2026-11-04.
    if ctx.c("DICTATE_CORRECT", "0") == "1" {
        match crate::correct::Corrector::from_config(&ctx.cfg, &ctx.terms()) {
            Ok(c) => {
                for (ok, msg) in c.health() {
                    show(if ok { Level::Ok } else { Level::Warn }, format!("correct {msg}"));
                }
            }
            Err(e) => show(Level::Warn, format!("correct {e:#}")),
        }
        match crate::correct::failure_streak(&ctx.state_dir()) {
            None => show(Level::Ok, "correct last dictation was corrected".into()),
            Some(s) => show(Level::Warn, format!("correct last {} dictation(s) pasted uncorrected: {}", s.count, s.error)),
        }
    }
    rc
}

/// `Some(true)` when autorepeat is ON for keycode 197, `Some(false)` when
/// off, `None` when the `xset` mask cannot be parsed.
fn autorepeat_197() -> Option<bool> {
    let out = std::process::Command::new("xset").arg("q").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mask = crate::doctor::extract_xset_mask(&text)?;
    crate::doctor::autorepeat_enabled_for_key(&mask, 197)
}

fn mic_present(mic: &str) -> bool {
    let probe = if mic == "auto" {
        std::process::Command::new("pactl").arg("get-default-source").output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    } else {
        mic.to_string()
    };
    if probe.is_empty() {
        return false;
    }
    std::process::Command::new("pactl").args(["list", "short", "sources"]).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&probe))
        .unwrap_or(false)
}

// ------------------------------------------------------------- level/meter

/// `dictate level [secs]`: record, report peak/RMS with verdict.
pub fn cmd_level(ctx: &Ctx, secs: u64) -> Result<()> {
    println!("Recording {secs}s from:");
    println!("  {}", ctx.mic());
    println!("  channel {} of {}", ctx.chan(), ctx.channels());
    println!("Speak normally, at your usual distance and volume…");
    let raw = ctx.paths.datadir.join("dictate-level-raw.wav");
    let tmp = ctx.paths.datadir.join("dictate-level.wav");
    cap_secs(ctx, &raw, secs, ctx.channels())?;
    ctx.audio().wav_to_mono16(&raw, &tmp, ctx.chan(), &ctx.log)?;
    let (peak, rms) = audio::parse_astats_peak_rms(&astats_output(&tmp));
    println!("\n  peak {:>8} dBFS", peak.map(|p| format!("{p:.1}")).unwrap_or_else(|| "?".into()));
    println!("  rms  {:>8} dBFS\n", rms.map(|r| format!("{r:.1}")).unwrap_or_else(|| "?".into()));
    print!("{}", level_verdict(peak.unwrap_or(-99.0), rms.unwrap_or(-99.0)));
    if !ctx.c("DICTATE_FILTER", "").is_empty() {
        println!("\n  after the '{}' chain it would measure:", ctx.c("DICTATE_FILTER", ""));
        println!("{}", filtered_volumedetect(&tmp, &ctx.c("DICTATE_FILTER", "")));
    }
    println!("\n  kept at {} — play it back with: mpv {}", tmp.display(), tmp.display());
    Ok(())
}

/// Bounded capture for `level`/`scan` (WAV output regardless of backend:
/// `pw-record`'s default container, or ffmpeg `pcm_s16le` into `*.wav`).
/// `channels` is explicit so `scan` records the pactl-detected width, not
/// the configured single channel (bash `CHANNELS="$nch"`).
fn cap_secs(ctx: &Ctx, dest: &Path, secs: u64, channels: u32) -> Result<()> {
    let audio = ctx.audio();
    // Recorder output joins the state log (bash `>>"$LOG" 2>&1`).
    let logfile = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ctx.log)
            .ok()
    };
    if audio.use_pw_record() {
        // `timeout -s INT` exits 124 after a successful timed capture;
        // bash `cap_secs` ignores it (`|| true`). Spawn errors still fail.
        let mut cmd = std::process::Command::new("timeout");
        cmd.args(["-s", "INT", &secs.to_string(), "pw-record",
                "--target", &ctx.mic(), "--rate", "48000",
                "--channels", &channels.to_string(), "--format", "s16"])
            .arg(dest);
        if let Some(f) = logfile() {
            cmd.stdout(std::process::Stdio::from(f));
        }
        if let Some(f) = logfile() {
            cmd.stderr(std::process::Stdio::from(f));
        }
        cmd.status()?;
        Ok(())
    } else {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error",
                "-f", "pulse", "-channels", &channels.to_string(),
                "-i", &ctx.pulse_mic(), "-t", &secs.to_string(),
                "-c:a", "pcm_s16le", "-y"])
            .arg(dest);
        if let Some(f) = logfile() {
            cmd.stderr(std::process::Stdio::from(f));
        }
        let status = cmd.status()?;
        if !audio::bounded_capture_ok(status) {
            anyhow::bail!("dictate: capture failed");
        }
        Ok(())
    }
}

fn astats_output(wav: &Path) -> String {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-i"]).arg(wav)
        .args(["-af", "astats=metadata=1", "-f", "null", "-"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
        .unwrap_or_default()
}

/// Speech-capture verdict thresholds (bash `level` awk block).
pub fn level_verdict(peak_db: f32, rms_db: f32) -> String {
    let mut out = String::new();
    if peak_db >= -1.0 {
        out.push_str("  CLIPPING — the signal is hitting full scale and distorting.\n  Lower the input gain.\n");
    } else if peak_db >= -12.0 {
        out.push_str("  GOOD — healthy level with headroom. Nothing to fix.\n");
    } else if peak_db >= -24.0 {
        out.push_str("  QUIET but possibly usable. Consider moving closer or adjusting gain.\n");
    } else if peak_db >= -36.0 {
        out.push_str("  LOW — transcription may drop words. Move closer, adjust gain,\n  or try DICTATE_VAD_THRESHOLD=0.35.\n");
    } else {
        out.push_str("  TOO QUIET — below about -36 dBFS peak there is not enough\n  signal above the noise floor. Move closer, or use a mic with\n  a real preamp.\n");
    }
    if rms_db < -50.0 {
        out.push_str("\n  (RMS below -50 suggests almost nothing was captured — check the\n   mic is the right device and not physically muted.)\n");
    }
    out
}

fn filtered_volumedetect(wav: &Path, filter: &str) -> String {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-i"]).arg(wav)
        .args(["-af", &format!("{filter},volumedetect"), "-f", "null", "-"])
        .output()
        .map(|o| {
            let err = String::from_utf8_lossy(&o.stderr);
            let mut s = String::new();
            for line in err.lines() {
                if line.contains("max_volume") {
                    s.push_str(&format!("    peak{}\n", line[line.find("max_volume").unwrap() + 10..].trim_end()));
                } else if line.contains("mean_volume") {
                    s.push_str(&format!("    rms{}\n", line[line.find("mean_volume").unwrap() + 11..].trim_end()));
                }
            }
            s
        })
        .unwrap_or_default()
}

/// `dictate meter`: live bar meter until Ctrl-C (raw PCM + per-chunk flush,
/// never ffmpeg astats — AVIO buffering delays output ~9s, see bash notes).
pub fn cmd_meter(ctx: &Ctx) -> Result<()> {
    println!("Live level from {} (channel {} of {}) — Ctrl-C to stop",
        ctx.mic(), ctx.chan(), ctx.channels());
    println!("  -60       -48       -36       -24       -12        0");
    let mut child = if ctx.audio().use_pw_record() {
        std::process::Command::new("pw-record")
            .args(["--target", &ctx.mic(), "--rate", "48000",
                "--channels", &ctx.channels().to_string(),
                "--format", "s16", "--container", "raw", "-"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?
    } else {
        std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-hide_banner", "-loglevel", "error",
                "-f", "pulse", "-channels", &ctx.channels().to_string(),
                "-i", &ctx.pulse_mic(), "-ar", "48000", "-f", "s16le", "-"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?
    };
    use std::io::Read;
    let mut stdout = child.stdout.take().context("dictate: no recorder output")?;
    let nch = ctx.channels() as usize;
    let ch = ctx.chan() as usize;
    let frame: usize = 4800 * nch * 2; // 0.1s at 48kHz
    let mut buf = vec![0u8; frame];
    let (mut peak_hold, mut hold) = (-99.0f64, 0i32);
    loop {
        let mut got = 0;
        while got < frame {
            match stdout.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        if got < frame {
            break;
        }
        let samples: Vec<i16> = buf[..got]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let chan: Vec<i16> = samples
            .iter()
            .skip(ch)
            .step_by(nch.max(1))
            .copied()
            .collect();
        if chan.is_empty() {
            continue;
        }
        let pk = chan.iter().map(|v| v.unsigned_abs() as f64).fold(0.0f64, f64::max).max(1.0);
        let rms = (chan.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / chan.len() as f64).sqrt().max(1e-9);
        let db = 20.0 * (rms / 32768.0).log10();
        let dbp = 20.0 * (pk / 32768.0).log10();
        hold -= 1;
        if dbp > peak_hold || hold <= 0 {
            peak_hold = dbp;
            hold = 20;
        }
        let d = db.clamp(-60.0, 0.0);
        let n = ((d + 60.0) / 60.0 * 50.0) as usize;
        let mark = if dbp > -1.0 { "CLIP" } else if dbp > -12.0 { "hot" } else if dbp > -30.0 { "ok" } else { "quiet" };
        print!("\r{:<50} {:6.1} dB  peak {:6.1}  {:<5}", "#".repeat(n), db, peak_hold, mark);
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    println!();
    let _ = child.kill();
    Ok(())
}

// ------------------------------------------------------------------- serve

/// Foreground resident whisper-server with warmup (for a systemd user unit).
pub fn cmd_serve(ctx: &Ctx) -> Result<()> {
    let server = ctx.server();
    let port = server.rsplit(':').next().unwrap_or("8127").to_string();
    let warm = ctx.paths.datadir.join("dictate-warm.wav");
    let _ = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono",
            "-t", "1", "-c:a", "pcm_s16le", "-y"])
        .arg(&warm).status();
    // Warmup prober in background; exec server in foreground.
    let server = ctx.server();
    let lang = ctx.c("DICTATE_LANG", "auto");
    let prompt = ctx.c("DICTATE_PROMPT", "");
    let warm2 = warm.clone();
    std::thread::spawn(move || {
        for _ in 0..240 {
            let probe = std::process::Command::new("curl")
                .args(["-sf", "--max-time", "2", "-o", "/dev/null",
                    &format!("{server}/inference"),
                    "-F", &format!("file=@{}", warm2.display()),
                    "-F", "response_format=json",
                    "--form-string", &format!("language={lang}"),
                    "--form-string", &format!("prompt={prompt}")])
                .status().map(|s| s.success()).unwrap_or(false);
            if probe {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        eprintln!("server warm");
    });
    let status = std::process::Command::new("whisper-server")
        .args(["-m", &ctx.model(), "--host", "127.0.0.1", "--port", &port,
            "-t", &ctx.c("DICTATE_THREADS", "8"), "-nt", "-sns",
            "-l", &ctx.c("DICTATE_LANG", "auto"),
            "--prompt", &ctx.c("DICTATE_PROMPT", "")])
        .status()?;
    if !status.success() {
        anyhow::bail!("dictate: whisper-server exited");
    }
    Ok(())
}

// -------------------------------------------------------------------- scan

/// `dictate scan [secs]`: per-channel levels to find the mic input.
pub fn cmd_scan(ctx: &Ctx, secs: u64) -> Result<()> {
    let nch = pactl_source_channels(&ctx.mic()).unwrap_or_else(|| ctx.channels());
    println!("Source : {}", ctx.mic());
    println!("Channels: {nch}\n");
    println!("SPEAK NORMALLY for {secs}s — talk continuously so quiet channels stand out.");
    let tmp = ctx.paths.datadir.join("dictate-scan.wav");
    // Record the detected width, not the configured channel: a 10-input
    // interface must actually be captured at 10 channels (bash sets
    // `CHANNELS="$nch"` before `cap_secs`).
    cap_secs(ctx, &tmp, secs, nch)?;
    println!();
    for c in 0..nch {
        let (peak, rms) = channel_astats(&tmp, c);
        let (pk, rm) = (peak.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-inf".into()),
            rms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-inf".into()));
        let note = match peak.unwrap_or(f32::NEG_INFINITY) {
            v if v <= -85.0 => "  (nothing — dead input or gain at zero)",
            v if v < -30.0 => "  (live preamp, no speech)",
            _ => "  <-- SIGNAL, use this one",
        };
        let note = if peak.is_none() { "  (digital zero — channel not active)" } else { note };
        println!("  ch{c:<2} peak {pk:>8}  rms {rm:>8}{note}");
    }
    println!("\n  Use the loudest channel with:  DICTATE_CHANNELS={nch} DICTATE_CHAN=<n> dictate level");
    println!("  kept at {}", tmp.display());
    Ok(())
}

fn pactl_source_channels(mic: &str) -> Option<u32> {
    let o = std::process::Command::new("pactl").args(["list", "sources"]).output().ok()?;
    pactl_channels_from(mic, &String::from_utf8_lossy(&o.stdout))
}

fn channel_astats(wav: &Path, chan: u32) -> (Option<f32>, Option<f32>) {
    let o = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-i"]).arg(wav)
        .args(["-af", &format!("pan=mono|c0=c{chan},astats=metadata=1"), "-f", "null", "-"])
        .output();
    match o {
        Ok(o) => audio::parse_astats_peak_rms(&String::from_utf8_lossy(&o.stderr)),
        Err(_) => (None, None),
    }
}

// -------------------------------------------------------------------- bench

/// `dictate bench [wav]`: every local whisper model + parakeet over one clip.
/// Warmed first (cold Vulkan shader compile would swamp timing).
pub fn cmd_bench(ctx: &Ctx, wav: Option<&str>) -> Result<()> {
    let wav = wav.map(PathBuf::from).unwrap_or_else(|| ctx.paths.wav.clone());
    if !wav.exists() {
        anyhow::bail!("no audio at {} — run 'dictate level' first, or pass a wav", wav.display());
    }
    println!("audio: {}", wav.display());
    let vols = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-i"]).arg(&wav)
        .args(["-af", "volumedetect", "-f", "null", "-"])
        .output().map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
    for line in vols.lines().filter(|l| l.contains("max_volume") || l.contains("mean_volume")) {
        println!("  {line}");
    }
    println!();
    let model_dir = Path::new(&ctx.model()).parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let lang = ctx.c("DICTATE_LANG", "auto");
    let prompt = ctx.c("DICTATE_PROMPT", "");
    if let Ok(dir) = std::fs::read_dir(&model_dir) {
        let mut models: Vec<PathBuf> = dir.filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                n.starts_with("ggml-") && n.ends_with(".bin") && !n.contains("silero") && !n.contains("parakeet")
            }).collect();
        models.sort();
        for m in models {
            let name = m.file_stem().and_then(|n| n.to_str()).unwrap_or("?")
                .trim_start_matches("ggml-").to_string();
            // Warm.
            let _ = std::process::Command::new("whisper-cli")
                .args(["-m"]).arg(&m).args(["-f"]).arg(&wav)
                .args(["-l", &lang, "-nt", "-np", "-sns"]).output();
            let s = now_unix();
            let out = std::process::Command::new("whisper-cli")
                .args(["-m"]).arg(&m).args(["-f"]).arg(&wav)
                .args(["-l", &lang, "-nt", "-np", "-sns", "--prompt", &prompt])
                .output();
            if let Ok(o) = out {
                if o.status.success() {
                    let t: String = String::from_utf8_lossy(&o.stdout)
                        .chars().flat_map(|c| if c.is_whitespace() { Some(' ') } else { Some(c) }).collect();
                    println!("  {name:<20} {:5.2}s  {}", now_unix() - s, t.trim());
                }
            }
        }
    }
    // Same default model path as stop/doctor: an unset key still benches
    // the standard model instead of silently skipping parakeet.
    let pm = ctx.parakeet_model();
    if Path::new(&pm).exists() {
        let pc = ParakeetConfig { model: pm, threads: ctx.c("DICTATE_THREADS", "8").parse().unwrap_or(8), bin: "parakeet-cli".into() };
        let _ = transcribe::transcribe_parakeet(&wav, &pc, &ctx.log);
        let s = now_unix();
        let txt = transcribe::transcribe_parakeet(&wav, &pc, &ctx.log).unwrap_or_default();
        let t: String = txt.chars().flat_map(|c| if c.is_whitespace() { Some(' ') } else { Some(c) }).collect();
        println!("  {:<20} {:5.2}s  {}", "parakeet-tdt-v3", now_unix() - s, t.trim());
    }
    println!("\n  Note: these run through whisper-cli, but dictation runs through");
    println!("  whisper-cli and whisper-server can differ on the same audio.");
    Ok(())
}

/// `dictate segbench <wav>...`: whisper on each whole clip against whisper on
/// the segments the daemon would cut at its pauses (`segment::simulate_cuts`),
/// without and with the previous text as context. Word errors are counted
/// against the clip's reference: `transcript.elevenlabs.txt` beside it, else
/// `transcript.corrected.txt`, else `transcript.txt`, else `<clip>.txt`. Prints one TSV row per clip
/// and the totals; `-v` also prints the texts.
pub fn cmd_segbench(ctx: &Ctx, wavs: &[PathBuf], verbose: bool) -> Result<()> {
    use crate::correct::{edit_distance, words};
    let pass = FinalPass::new(ctx, "bench");
    let level: f32 = ctx.c("DICTATE_EARLY_LEVEL", "-30").parse().unwrap_or(-30.0);
    let pause = ctx.c("DICTATE_EARLY_PAUSE_MS", "500").parse::<usize>().unwrap_or(500) * wav::RATE as usize / 1000;
    let min = ctx.min_segment();
    let mut total = [0usize; 4];
    println!("clip\tsecs\tsegments\tref_words\twhole\tsegmented\tsegmented+context");
    for path in wavs {
        let samples = wav::read_mono16(path).with_context(|| format!("reading {}", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        let reference = ["transcript.elevenlabs.txt", "transcript.corrected.txt", "transcript.txt"].iter()
            .map(|n| dir.join(n))
            .chain([path.with_extension("txt")])
            .find_map(|p| std::fs::read_to_string(p).ok());
        let Some(reference) = reference else {
            eprintln!("{}: no reference transcript, skipped", path.display());
            continue;
        };
        let mut bounds = vec![0];
        bounds.extend(crate::segment::simulate_cuts(&samples, level, pause, min));
        let tail_speech = wav::peak_db(&samples[*bounds.last().unwrap()..]) >= level;
        if tail_speech || bounds.len() == 1 {
            bounds.push(samples.len());
        }
        let whole = text::clean_whisper_text(&pass.whisper(&samples)?);
        let (mut plain, mut chained) = (String::new(), String::new());
        for w in bounds.windows(2) {
            let seg = &samples[w[0]..w[1]];
            plain = crate::segment::join(&plain, &text::clean_whisper_text(&pass.recognize(seg, None)?));
            let next = text::clean_whisper_text(&pass.recognize(seg, Some(&chained))?);
            chained = crate::segment::join(&chained, &next);
        }
        let r = words(&reference);
        let err = |t: &str| edit_distance(&r, &words(t));
        let (e0, e1, e2) = (err(&whole), err(&plain), err(&chained));
        let name = if path.file_name().is_some_and(|n| n == "audio.wav") { dir } else { path.as_path() };
        println!("{}\t{:.1}\t{}\t{}\t{e0}\t{e1}\t{e2}", name.file_name().unwrap_or_default().to_string_lossy(),
            samples.len() as f64 / wav::RATE as f64, bounds.len() - 1, r.len());
        if verbose {
            println!("  ref:     {}\n  whole:   {whole}\n  seg:     {plain}\n  seg+ctx: {chained}", reference.trim());
        }
        for (t, v) in total.iter_mut().zip([r.len(), e0, e1, e2]) {
            *t += v;
        }
    }
    let pct = |e: usize| 100.0 * e as f64 / total[0].max(1) as f64;
    println!("total\t\t\t{}\t{} ({:.2}%)\t{} ({:.2}%)\t{} ({:.2}%)", total[0],
        total[1], pct(total[1]), total[2], pct(total[2]), total[3], pct(total[3]));
    Ok(())
}

// Test seam for pactl parsing (same scan as `pactl_source_channels`).
fn pactl_channels_from(mic: &str, text: &str) -> Option<u32> {
    let mut cur = false;
    for line in text.lines() {
        if line.split_whitespace().next() == Some("Name:") {
            cur = line.contains(mic);
        }
        if cur && line.contains("Sample Specification:") {
            for tok in line.split_whitespace() {
                if let Some(n) = tok.strip_suffix("ch") {
                    if let Ok(v) = n.parse() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_verdict_thresholds() {
        assert!(level_verdict(0.0, -20.0).contains("CLIPPING"));
        assert!(level_verdict(-6.0, -20.0).contains("GOOD"));
        assert!(level_verdict(-20.0, -30.0).contains("QUIET"));
        assert!(level_verdict(-30.0, -40.0).contains("LOW"));
        assert!(level_verdict(-50.0, -60.0).contains("TOO QUIET"));
        assert!(level_verdict(-6.0, -60.0).contains("RMS below -50"));
    }

    #[test]
    fn pactl_channel_parse() {
        let out = "Source #1\n\tName: my-mic\n\tSample Specification: s16le 10ch 48000Hz\n";
        // Name match required; fixture name differs from probe.
        assert_eq!(pactl_channels_from("my-mic", out), Some(10));
        assert_eq!(pactl_channels_from("other", out), None);
    }
}
