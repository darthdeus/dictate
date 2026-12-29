//! CLI dispatch — mirrors `bin/dictate` subcommands.
//!
//! Native Rust implementation (phase 1: shells out to ffmpeg/whisper/
//! xdotool like bash; phase 2 replaces backends natively behind the same
//! traits). `preview-worker` is a hidden subprocess for live previews.

use clap::{Parser, Subcommand};
use dictate_lib::{pipeline, timings};

#[derive(Parser, Debug)]
#[command(name = "dictate", about = "Hold-to-talk speech-to-text")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Begin capture (idempotent under key autorepeat)
    Start {
        /// `llm` runs the optional cleanup pass after transcription
        mode: Option<String>,
        /// Stage this dictation in the multi-part buffer instead of pasting immediately
        #[arg(long)]
        buffer: bool,
    },
    /// Stop, transcribe, deliver to focused window
    Stop {
        /// End the sentence after the text (". "), not the paragraph
        #[arg(long)]
        sentence: bool,
        /// Append to the multi-part buffer instead of pasting immediately
        #[arg(long)]
        buffer: bool,
    },
    /// Start if idle, stop if recording
    Toggle,
    /// Hotkey use over the last DAYS: per action and app, and what follows what
    Keys {
        #[arg(default_value = "30")]
        days: f64,
    },
    /// Discard the recording in progress (the key release's stop then does nothing)
    Cancel,
    /// Re-lock the active dictation's paste target to the currently focused window/pane
    Retarget,
    /// Divert the active recording into the multi-part buffer instead of pasting on release
    Divert,
    /// Manage the multi-part dictation staging buffer
    Buffer {
        #[command(subcommand)]
        action: BufferAction,
    },
    /// Visual-only overlay walkthrough (no mic/transcribe)
    Demo,
    /// Summarize preview or release-to-paste performance
    Timings {
        /// `release` for release-to-paste, otherwise preview
        kind: Option<String>,
    },
    /// API cost and speed per setup over the last DAYS
    Stats {
        #[arg(default_value = "30")]
        days: f64,
    },
    /// Check every dependency and print what's wrong
    Doctor,
    /// Record N secs and report peak/RMS dBFS
    Level {
        #[arg(default_value = "5")]
        secs: u64,
    },
    /// Live bar meter until Ctrl-C
    Meter,
    /// Run resident whisper-server in foreground
    Serve,
    /// Run the streaming preview engine in foreground (start/stop use it)
    Daemon,
    /// Push-to-talk on F19 (keycode 197) without a key grab: start on press, stop on release
    Hotkey,
    /// Per-channel levels to find mic on multi-input interface
    Scan {
        #[arg(default_value = "6")]
        secs: u64,
    },
    /// Compare engines over the same clip
    Bench {
        /// Wav path (defaults to scratch capture)
        wav: Option<String>,
    },
    /// List recent saved dictations
    History {
        #[arg(default_value = "20")]
        n: usize,
    },
    /// Print one saved transcript and its audio path
    Show {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Deliver a saved transcript to the focused window
    Retry {
        /// Entry id or prefix (default: latest with transcript)
        id: Option<String>,
    },
    /// Capture corrections from the focused Codex/Claude draft before sending it
    Learn,
    /// List saved edited-draft captures
    Corrections {
        #[arg(default_value = "20")]
        n: usize,
    },
    /// Inspect a capture; explicitly approve an aligned entry as a gold transcript
    Correction {
        id: String,
        #[arg(long, value_name = "HISTORY_ID")]
        approve: Option<String>,
    },
    /// Interactively review unreviewed draft captures (approve gold labels or add mishearings)
    Review {
        /// Print what would be reviewed without modifying anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Hidden: editor-wrapper handoff (exit 3 means open the normal editor)
    #[command(hide = true)]
    LearnEditor {
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Re-transcribe saved dictations and compare with their saved transcripts
    Replay {
        #[arg(default_value = "20")]
        n: usize,
    },
    /// Hidden: whisper on whole clips vs on their pause segments
    #[command(hide = true)]
    Segbench {
        #[arg(short)]
        verbose: bool,
        wavs: Vec<std::path::PathBuf>,
    },
    /// Hidden: apply a spoken edit instruction to a text, as the mid-dictation edit does
    #[command(hide = true)]
    EditText { text: String, instruction: String },
    /// Hidden: live-preview scheduler (spawned by `start`)
    #[command(hide = true)]
    PreviewWorker,
    /// Hidden: ElevenLabs shadow label for one history entry (spawned by `stop`)
    #[command(hide = true)]
    Shadow { entry: std::path::PathBuf },
    /// Hidden: time deliveries to the focused window (isolated X server only)
    #[command(hide = true)]
    PasteBench {
        #[arg(long, default_value = "20")]
        runs: usize,
        /// Simulated recognition time the prefetch overlaps, ms
        #[arg(long, default_value = "300")]
        work_ms: u64,
        /// Pause between runs, ms (let restores finish)
        #[arg(long, default_value = "1200")]
        gap_ms: u64,
        #[arg(default_value = "Paste bench text")]
        text: String,
    },
    /// Hidden: serves the dictation as the clipboard, then restores (spawned by `stop`/`retry`)
    #[command(hide = true)]
    ClipboardOwner { xclip_bin: String, copyq_bin: String },
    /// Hidden: clipboard restore worker (spawned detached by `stop`/`retry`)
    #[command(hide = true)]
    RestoreClipboard {
        backend: String,
        settle_secs: f64,
        expected_path: String,
        prev_path: String,
        xclip_bin: String,
        copyq_bin: String,
    },
}

#[derive(Subcommand, Debug)]
enum BufferAction {
    /// Paste all staged chunks into the focused window as separate paragraphs and clear
    Paste,
    /// Remove only the last staged chunk
    Pop,
    /// Clear all staged chunks (saved for `buffer restore`)
    Clear,
    /// Print the staged buffer to stdout
    Show,
    /// Restore the last pasted or cleared buffer
    Restore,
}

fn ctx() -> anyhow::Result<pipeline::Ctx> {
    pipeline::Ctx::from_env()
}

/// `ctx` for the push-to-talk commands: nobody reads their stderr, so a
/// broken config must show on screen.
fn talk_ctx() -> anyhow::Result<pipeline::Ctx> {
    ctx().inspect_err(|e| pipeline::alert_from_env("dictate: cannot load the configuration", &format!("{e:#}")))
}

fn main() -> anyhow::Result<()> {
    dictate_lib::paths::set_private_umask();
    let cli = Cli::parse();
    match cli.command {
        Command::Learn => return dictate_lib::learn::command(&ctx()?),
        Command::Corrections { n } => print!("{}", dictate_lib::learn::list(&ctx()?, n)?),
        Command::Correction { id, approve } => print!(
            "{}",
            dictate_lib::learn::show(&ctx()?, &id, approve.as_deref())?
        ),
        Command::Review { dry_run } => return dictate_lib::learn::review(&ctx()?, dry_run),
        Command::LearnEditor { args } => {
            if !dictate_lib::learn::editor_capture(&ctx()?, &args)? {
                std::process::exit(3);
            }
        }
        Command::PreviewWorker => return pipeline::run_preview_worker(&ctx()?),
        Command::Shadow { entry } => return pipeline::run_shadow(&ctx()?, &entry),
        Command::RestoreClipboard { backend, settle_secs, expected_path, prev_path, xclip_bin, copyq_bin } => {
            dictate_lib::delivery::run_restore_worker(
                &backend,
                settle_secs,
                std::path::Path::new(&expected_path),
                std::path::Path::new(&prev_path),
                &xclip_bin,
                &copyq_bin,
            );
            return Ok(());
        }
        Command::ClipboardOwner { xclip_bin, copyq_bin } => {
            dictate_lib::delivery::run_clipboard_owner(&xclip_bin, &copyq_bin);
            return Ok(());
        }
        Command::PasteBench { runs, work_ms, gap_ms, text } => {
            return pipeline::cmd_paste_bench(&ctx()?, &text, runs, work_ms, gap_ms);
        }
        Command::Start { mode, buffer } => {
            let c = talk_ctx()?;
            pipeline::cmd_start_with(&c, mode.as_deref() == Some("llm"), buffer)?;
        }
        Command::Stop { sentence, buffer } => {
            let c = talk_ctx()?;
            if sentence {
                c.join.set(dictate_lib::target::Join::Sentence);
            }
            let res = pipeline::cmd_stop_with(&c, buffer);
            pipeline::log_release_summary(&c);
            res?;
        }
        Command::EditText { text, instruction } => {
            let c = ctx()?;
            let corrector = dictate_lib::correct::Corrector::from_config(&c.cfg, &c.terms())?;
            // The daemon's edit timeout.
            let corrector = dictate_lib::correct::Corrector { timeout: corrector.timeout.max(std::time::Duration::from_secs(8)), ..corrector };
            println!("{}", corrector.edit(&text, &instruction)?);
        }
        Command::Keys { days } => {
            print!("{}", dictate_lib::usage::summarize_keys(&ctx()?.state_dir(), days)?);
        }
        Command::Cancel => {
            pipeline::cmd_cancel(&ctx()?)?;
        }
        Command::Retarget => {
            pipeline::cmd_retarget(&ctx()?)?;
        }
        Command::Divert => {
            pipeline::cmd_divert(&ctx()?)?;
        }
        Command::Buffer { action } => {
            let c = ctx()?;
            match action {
                BufferAction::Paste => pipeline::cmd_buffer_paste(&c)?,
                BufferAction::Pop => pipeline::cmd_buffer_pop(&c)?,
                BufferAction::Clear => pipeline::cmd_buffer_clear(&c)?,
                BufferAction::Show => pipeline::cmd_buffer_show(&c)?,
                BufferAction::Restore => pipeline::cmd_buffer_restore(&c)?,
            }
        }
        Command::Toggle => {
            pipeline::cmd_toggle(&ctx()?)?;
        }
        Command::Demo => {
            pipeline::cmd_demo(&ctx()?)?;
        }
        Command::Doctor => {
            let code = pipeline::cmd_doctor(&ctx()?);
            std::process::exit(code);
        }
        Command::Level { secs } => {
            pipeline::cmd_level(&ctx()?, secs)?;
        }
        Command::Meter => {
            pipeline::cmd_meter(&ctx()?)?;
        }
        Command::Hotkey => {
            dictate_lib::hotkey::run()?;
        }
        Command::Daemon => {
            dictate_lib::daemon::run(&ctx)?;
        }
        Command::Serve => {
            pipeline::cmd_serve(&ctx()?)?;
        }
        Command::Scan { secs } => {
            pipeline::cmd_scan(&ctx()?, secs)?;
        }
        Command::Bench { wav } => {
            pipeline::cmd_bench(&ctx()?, wav.as_deref())?;
        }
        Command::Segbench { verbose, wavs } => {
            pipeline::cmd_segbench(&ctx()?, &wavs, verbose)?;
        }
        Command::History { n } => {
            let c = ctx()?;
            print!("{}", c.history.list(n)?);
        }
        Command::Show { id } => {
            let c = ctx()?;
            print!("{}", c.history.show(&id)?);
        }
        Command::Retry { id } => {
            pipeline::cmd_retry(&ctx()?, id.as_deref())?;
        }
        Command::Replay { n } => {
            let code = pipeline::cmd_replay(&ctx()?, n)?;
            std::process::exit(code);
        }
        Command::Stats { days } => {
            print!("{}", dictate_lib::usage::summarize(&ctx()?.state_dir(), days)?);
        }
        Command::Timings { kind } => {
            let c = ctx()?;
            if kind.as_deref() == Some("release") {
                print!("{}", timings::summarize_release(&c.paths.release_timing)?);
            } else {
                print!("{}", timings::summarize_preview(&c.paths.preview_timing)?);
            }
        }
    }
    Ok(())
}
