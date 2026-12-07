//! Benchmark the streaming preview model (Nemotron/Parakeet) over JSONL clips.
//!
//! Input on stdin: one `{"id": "...", "wav": "/path/to/audio.wav"}` object per line.
//! Output on stdout: `{"id": "...", "text": "...", "live_text": "...", "feed_ms": ..., "finalize_ms": ...}`.
use anyhow::{Context, Result};
use clap::Parser;
use dictate_lib::{
    boost, config,
    wav::{self, RATE},
};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use transcribe_cpp::{
    Model, ParakeetStreamOptions, RunOptions, Session, StreamExtension, StreamOptions,
};

/// Audio per `feed`: 160 ms, matching `daemon.rs` at right context 1.
const CHUNK_MS: usize = 160;
const CHUNK_SAMPLES: usize = RATE as usize * CHUNK_MS / 1000;

#[derive(Parser)]
struct Args {
    /// Path to the streaming GGUF model (defaults to `DICTATE_STREAM_MODEL`).
    model: Option<String>,
    /// Disable glossary phrase boosting (`boost::preview_boost`) for A/B runs.
    #[arg(long)]
    no_boost: bool,
}

fn stream_model(cfg: &config::Config, cli_model: Option<String>) -> String {
    cli_model
        .or_else(|| cfg.get("DICTATE_STREAM_MODEL").map(str::to_string))
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            format!("{home}/.local/share/transcribe/nemotron-speech-streaming-en-0.6b-Q8_0.gguf")
        })
}

fn right_context(cfg: &config::Config) -> i32 {
    cfg.get_or("DICTATE_STREAM_RIGHT", "1").parse().unwrap_or(1)
}

fn stream_options_boosted(right: i32, boost: Option<f32>) -> StreamOptions {
    StreamOptions {
        family: Some(StreamExtension::ParakeetStream(ParakeetStreamOptions {
            att_context_right: Some(right),
            // Negative = off: no vocabulary, no boost (the library default
            // would otherwise apply to a non-empty vocabulary).
            vocabulary_boost: Some(boost.unwrap_or(-1.0)),
        })),
        ..Default::default()
    }
}

fn warm_up(session: &mut Session, right: i32) -> Result<()> {
    let mut stream = session.stream(&RunOptions::default(), &stream_options_boosted(right, None))?;
    let chunk = vec![0f32; CHUNK_SAMPLES];
    for _ in 0..12 {
        stream.feed(&chunk)?;
    }
    stream.finalize()?;
    Ok(())
}

fn round_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 10_000.0).round() / 10.0
}

fn main() -> Result<()> {
    let args = Args::parse();
    let cfg = config::load()?;
    let model_path = stream_model(&cfg, args.model);
    let right = right_context(&cfg);

    let boost = if args.no_boost {
        None
    } else {
        boost::preview_boost(&cfg)
    };
    let weight = boost.as_ref().map(|(_, w)| *w);
    let boost_desc = match &boost {
        Some((terms, w)) => format!("{} terms @ {w}", terms.len()),
        None if args.no_boost => "off (--no-boost)".to_string(),
        None => "off".to_string(),
    };
    let run = RunOptions {
        vocabulary: boost.map(|(t, _)| t).unwrap_or_default(),
        ..Default::default()
    };
    let opts = stream_options_boosted(right, weight);

    let t = Instant::now();
    let model = Model::load(&model_path).with_context(|| format!("loading {model_path}"))?;
    let mut session = model.session()?;
    warm_up(&mut session, right)?;
    eprintln!(
        "stream-jsonl: {} on {} ready in {:.1}s (right={right}, boost={boost_desc})",
        model.arch(),
        model.backend(),
        t.elapsed().as_secs_f64(),
    );

    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: serde_json::Value = serde_json::from_str(&line)?;
        let wav_path = row["wav"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing wav"))?;
        let samples = wav::read_mono16(Path::new(wav_path))
            .with_context(|| format!("reading {wav_path}"))?;
        let pcm: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();

        let mut stream = session.stream(&run, &opts)?;
        let feed_start = Instant::now();
        for chunk in pcm.chunks(CHUNK_SAMPLES) {
            stream.feed(chunk)?;
        }
        let feed_ms = round_ms(feed_start.elapsed());
        let live_text = stream.text().display().trim().to_string();

        let finalize_start = Instant::now();
        stream.finalize()?;
        let finalize_ms = round_ms(finalize_start.elapsed());
        let text = stream.text().full.trim().to_string();

        let out = serde_json::json!({
            "id": row["id"],
            "text": text,
            "live_text": live_text,
            "feed_ms": feed_ms,
            "finalize_ms": finalize_ms,
        });
        writeln!(stdout, "{out}")?;
        stdout.flush()?;
    }
    Ok(())
}
