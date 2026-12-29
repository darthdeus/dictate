//! `dictate hotkey`: push-to-talk and action keys without a key grab.
//!
//! A passive grab (sxhkd, xbindkeys, i3 bindsym) makes the X server send the
//! focused window `FocusOut` with mode `NotifyGrab` for as long as the key is
//! held. Focus never moves, but Alacritty and other terminals draw that as
//! lost focus (hollow cursor) for the whole dictation. This listener reads
//! XInput2 raw key events on the root window instead, which every client
//! that selects them receives with no grab and no focus events, and runs
//! `dictate start` on press and `dictate stop` on release.
//!
//! Without a grab the focused window would also get the keys, so the
//! listener clears their keysyms (apps ignore a key with no symbol) and
//! clears them again when the keymap is reloaded (`setxkbmap`). On a talk
//! key, Shift held at press or release runs `dictate stop --sentence` (end
//! the sentence, not the paragraph; see `target`), and Ctrl held at press
//! stages the dictation into the multi-part buffer (`start --buffer` /
//! `stop --buffer`); other modifiers are ignored.
//!
//! `DICTATE_HOTKEYS` binds keys to actions, `key=action` separated by
//! spaces. Keys are f13-f24 or X keycodes; actions:
//!   talk, talk-sentence         hold to talk; then a new paragraph / sentence
//!   talk-buffer, talk-buffer-sentence  hold to dictate a chunk into the staging buffer
//!   buffer-paste, buffer-pop, buffer-clear, buffer-restore  manage the staging buffer
//!   buffer-divert (or divert)   while dictating, divert this clip into the buffer
//!   cancel, retry               discard the recording / re-paste the last dictation
//!   learn                       capture corrections from the current CLI draft
//!   retarget                    while dictating, re-lock paste target to focused window
//!   window-prev, window-next    previous / next window of the focused tmux
//!   pane-prev, pane-next        previous / next pane in that window
//!   key:<chord>                 send a chord via XTest/xdotool, e.g. key:alt+BackSpace
//!   layer                       hold for the DICTATE_HOTKEYS_LAYER2 bindings
//!   edit                        hold while dictating to say an edit instruction
//!
//! `DICTATE_DOUBLE_TAP` optionally binds a quick double-tap of a plain `talk`
//! key (e.g. `DICTATE_DOUBLE_TAP = "key:Return"`). When set, unmodified `talk`
//! presses wait `DICTATE_TAP_HOLD_MS` (default 160 ms, covered by
//! `DICTATE_PREROLL_MS`) before starting capture so quick taps neither flicker
//! the overlay nor record `too-short` clips; two taps within
//! `DICTATE_DOUBLE_TAP_MS` (default 350 ms) with no other keys in between fire
//! the action.
//!
//! While a talk key is held, `DICTATE_HOTKEYS_TALKING` applies instead
//! (chords: default f18=edit, f14=retarget), and while the layer key is held,
//! `DICTATE_HOTKEYS_LAYER2`; keys bound in neither keep their layer 1
//! binding. Outside layer 1 the overlay shows the pad's bindings.
//! The config file is re-read at the next key press after it changes, so
//! bindings change without a restart. Every action is logged to
//! `keys.jsonl` in the state dir (`dictate keys` summarizes it). A key a binding no longer names keeps
//! its cleared keysyms until the X session restarts.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _, KeyEventFlags, XIEventMask};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, KeyButMask, Mapping, Window};
use x11rb::protocol::Event;

use crate::config::{self, Env};
use crate::target::Nav;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    /// `start [--buffer]` on press, `stop [--buffer] [--sentence]` on release.
    Talk { sentence: bool, buffer: bool },
    /// `dictate <args...>` on press.
    Run(&'static [&'static str]),
    /// Move in the focused terminal's tmux, in this process so a fast knob
    /// turn's steps stay in order.
    Nav(Nav),
    /// Send `<chord>` via XTest (falling back to `xdotool key --clearmodifiers`).
    Key(String),
    /// While held, keys use their `DICTATE_HOTKEYS_LAYER2` binding, and the
    /// overlay shows them.
    Layer,
    /// Held during a dictation: what you say is an instruction for the text
    /// so far (`daemon` edit-start / edit-end).
    Edit,
}

impl Action {
    /// As written in `DICTATE_HOTKEYS`.
    fn name(&self) -> String {
        match self {
            Action::Talk { sentence: false, buffer: false } => "talk".into(),
            Action::Talk { sentence: true, buffer: false } => "talk-sentence".into(),
            Action::Talk { sentence: false, buffer: true } => "talk-buffer".into(),
            Action::Talk { sentence: true, buffer: true } => "talk-buffer-sentence".into(),
            Action::Run(["divert"]) => "buffer-divert".into(),
            Action::Run(["buffer", sub]) => format!("buffer-{sub}"),
            Action::Run(args) => args.join("-"),
            Action::Nav(Nav::Window(s)) => if *s > 0 { "window-next" } else { "window-prev" }.into(),
            Action::Nav(Nav::Pane(s)) => if *s > 0 { "pane-next" } else { "pane-prev" }.into(),
            Action::Key(chord) => format!("key:{chord}"),
            Action::Layer => "layer".into(),
            Action::Edit => "edit".into(),
        }
    }

    /// For the layer grid.
    fn label(&self) -> String {
        match self {
            Action::Talk { sentence: false, buffer: false } => "talk ¶".into(),
            Action::Talk { sentence: true, buffer: false } => "talk .".into(),
            Action::Talk { sentence: false, buffer: true } => "talk +buf".into(),
            Action::Talk { sentence: true, buffer: true } => "talk . +buf".into(),
            Action::Run(["retry"]) => "re-paste".into(),
            Action::Run(["learn"]) => "✓ learn".into(),
            Action::Run(["retarget"]) => "⌖ retarget".into(),
            Action::Run(["divert"]) => "⇢ to buffer".into(),
            Action::Run(["buffer", "paste"]) => "⇣ paste buf".into(),
            Action::Run(["buffer", "pop"]) => "↶ undo buf".into(),
            Action::Run(["buffer", "clear"]) => "✕ clear buf".into(),
            Action::Run(["buffer", "restore"]) => "↺ restore buf".into(),
            Action::Nav(Nav::Window(s)) => if *s > 0 { "window →" } else { "← window" }.into(),
            Action::Nav(Nav::Pane(s)) => if *s > 0 { "pane →" } else { "← pane" }.into(),
            Action::Key(chord) => match chord.as_str() {
                "Return" => "⏎ enter".into(),
                "alt+BackSpace" => "⌫ word".into(),
                c => c.into(),
            },
            Action::Layer => "LAYER".into(),
            Action::Edit => "✎ LLM edit".into(),
            a => a.name(),
        }
    }
}

/// The macro pad, row by row from the top left (2 wide, 3 tall): what the
/// layer grid shows.
const PAD: [u8; 6] = [191, 192, 193, 194, 195, 196];

/// `f13`-`f24`, else the keycode.
fn key_name(code: u32) -> String {
    match code {
        191..=202 => format!("f{}", code - 191 + 13),
        _ => code.to_string(),
    }
}

/// Caps Lock (keyd sends F19) and the action keys a macro pad maps onto.
pub(crate) const DEFAULT_BINDINGS: &str =
    "f19=talk f17=talk f15=talk-sentence f16=cancel f13=layer f20=window-prev f21=window-next f22=pane-next";
pub(crate) const DEFAULT_LAYER2: &str = "f14=learn f18=retry";
/// While a talk key is held: chords with it.
const DEFAULT_TALKING: &str = "f18=edit f14=retarget";
const DEFAULT_DOUBLE_TAP_MS: u64 = 350;
const DEFAULT_TAP_HOLD_MS: u64 = 160;

/// Which bindings are in effect: layer 1, the layer key held, or a talk key
/// held (`DICTATE_HOTKEYS_TALKING`). The layer key wins over talking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Base = 1,
    Layer = 2,
    Talking = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    key: u8,
    mods: KeyButMask,
    action: Action,
}

fn hotkey_mods(mask: KeyButMask) -> KeyButMask {
    mask & (KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4)
}

/// X keycode + optional modifier prefix (`alt+`, `ctrl+`, `shift+`, `super+`),
/// e.g. `f19` or `alt+f19`.
fn parse_key_spec(spec: &str) -> Option<(u8, KeyButMask)> {
    let mut parts = spec.split('+').peekable();
    let mut mods = KeyButMask::default();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Some((keycode(part)?, mods));
        }
        match part.to_ascii_lowercase().as_str() {
            "shift" => mods |= KeyButMask::SHIFT,
            "ctrl" | "control" => mods |= KeyButMask::CONTROL,
            "alt" | "mod1" => mods |= KeyButMask::MOD1,
            "super" | "win" | "mod4" => mods |= KeyButMask::MOD4,
            _ => return None,
        }
    }
    None
}

/// X keycode for a key name: f13-f24 (evdev KEY_F13 = 183, + 8) or a number.
fn keycode(name: &str) -> Option<u8> {
    let name = name.to_ascii_lowercase();
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        return (13..=24).contains(&n).then(|| n - 13 + 191);
    }
    name.parse().ok()
}

fn parse_action(action: &str) -> Result<Action> {
    let action = match action {
        "talk" => Action::Talk { sentence: false, buffer: false },
        "talk-sentence" | "talk-space" => Action::Talk { sentence: true, buffer: false },
        "talk-buffer" => Action::Talk { sentence: false, buffer: true },
        "talk-buffer-sentence" => Action::Talk { sentence: true, buffer: true },
        "cancel" => Action::Run(&["cancel"]),
        "retry" => Action::Run(&["retry"]),
        "learn" => Action::Run(&["learn"]),
        "retarget" => Action::Run(&["retarget"]),
        "divert" | "buffer-divert" => Action::Run(&["divert"]),
        "buffer-paste" => Action::Run(&["buffer", "paste"]),
        "buffer-pop" => Action::Run(&["buffer", "pop"]),
        "buffer-clear" => Action::Run(&["buffer", "clear"]),
        "buffer-restore" => Action::Run(&["buffer", "restore"]),
        "window-prev" => Action::Nav(Nav::Window(-1)),
        "window-next" => Action::Nav(Nav::Window(1)),
        "pane-prev" => Action::Nav(Nav::Pane(-1)),
        "pane-next" => Action::Nav(Nav::Pane(1)),
        "layer" => Action::Layer,
        "edit" => Action::Edit,
        a => match a.strip_prefix("key:") {
            Some(chord) if !chord.is_empty() => Action::Key(chord.to_string()),
            _ => bail!("{a:?}: unknown action"),
        },
    };
    Ok(action)
}

fn parse_double_tap(spec: &str) -> Result<Option<Action>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let action = parse_action(trimmed)?;
    match action {
        Action::Key(_) | Action::Run(_) | Action::Nav(_) => Ok(Some(action)),
        _ => bail!("{trimmed:?}: DICTATE_DOUBLE_TAP must be an instant action (e.g. key:Return)"),
    }
}

fn parse_bindings(s: &str) -> Result<Vec<Binding>> {
    s.split_whitespace()
        .map(|b| {
            let (key, action) = b.split_once('=').with_context(|| format!("{b:?}: expected key=action"))?;
            let (code, mods) = parse_key_spec(key)
                .with_context(|| format!("{key:?}: expected [mod+]f13-f24 or a keycode"))?;
            Ok(Binding { key: code, mods, action: parse_action(action)? })
        })
        .collect()
}

/// The bindings and the config file they came from, reloaded when it changes.
#[derive(Clone)]
struct Bindings {
    path: Option<PathBuf>,
    stamp: Option<SystemTime>,
    keys: Vec<Binding>,
    layer2: Vec<Binding>,
    talking: Vec<Binding>,
    double_tap: Option<Action>,
    double_tap_window: Duration,
    tap_hold_delay: Duration,
}

impl Bindings {
    fn load() -> Self {
        let mut b = Bindings {
            path: config::config_path(&Env::from_process()),
            stamp: None,
            keys: Vec::new(),
            layer2: Vec::new(),
            talking: Vec::new(),
            double_tap: None,
            double_tap_window: Duration::from_millis(DEFAULT_DOUBLE_TAP_MS),
            tap_hold_delay: Duration::from_millis(DEFAULT_TAP_HOLD_MS),
        };
        b.reload();
        b
    }

    fn file_stamp(&self) -> Option<SystemTime> {
        self.path.as_ref().and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
    }

    /// Re-reads the config if it changed; true when the keys were replaced.
    /// A bad binding keeps the previous ones.
    fn reload_if_changed(&mut self) -> bool {
        self.file_stamp() != self.stamp && self.reload()
    }

    fn reload(&mut self) -> bool {
        self.stamp = self.file_stamp();
        let cfg = config::load().ok();
        let spec = |key: &str, default: &str| {
            cfg.as_ref().and_then(|c| c.get(key)).unwrap_or(default).to_string()
        };
        let spec1 = spec("DICTATE_HOTKEYS", DEFAULT_BINDINGS);
        let spec2 = spec("DICTATE_HOTKEYS_LAYER2", DEFAULT_LAYER2);
        let spec3 = spec("DICTATE_HOTKEYS_TALKING", DEFAULT_TALKING);
        let dt_spec = spec("DICTATE_DOUBLE_TAP", "");
        let dt_ms = spec("DICTATE_DOUBLE_TAP_MS", &DEFAULT_DOUBLE_TAP_MS.to_string())
            .parse::<u64>()
            .unwrap_or(DEFAULT_DOUBLE_TAP_MS)
            .clamp(100, 1500);
        let hold_ms = spec("DICTATE_TAP_HOLD_MS", &DEFAULT_TAP_HOLD_MS.to_string())
            .parse::<u64>()
            .unwrap_or(DEFAULT_TAP_HOLD_MS)
            .clamp(40, 450);
        let parsed = parse_bindings(&spec1).and_then(|k| {
            Ok((
                k,
                parse_bindings(&spec2).context("layer 2")?,
                parse_bindings(&spec3).context("talking")?,
                parse_double_tap(&dt_spec).context("double-tap")?,
            ))
        });
        match parsed {
            Ok((keys, layer2, talking, double_tap)) => {
                eprintln!(
                    "dictate hotkey: {spec1} | layer 2: {spec2} | talking: {spec3}{}",
                    double_tap
                        .as_ref()
                        .map(|a| format!(" | double-tap: {} ({hold_ms}ms/{dt_ms}ms)", a.name()))
                        .unwrap_or_default()
                );
                self.keys = keys;
                self.layer2 = layer2;
                self.talking = talking;
                self.double_tap = double_tap;
                self.double_tap_window = Duration::from_millis(dt_ms);
                self.tap_hold_delay = Duration::from_millis(hold_ms);
                true
            }
            Err(e) => {
                eprintln!("dictate hotkey: DICTATE_HOTKEYS: {e:#}; keeping the previous bindings");
                false
            }
        }
    }

    fn base(&self, detail: u32) -> Option<&Action> {
        self.keys
            .iter()
            .find(|b| b.key as u32 == detail && b.mods == KeyButMask::default())
            .map(|b| &b.action)
    }

    fn table(&self, mode: Mode) -> &[Binding] {
        match mode {
            Mode::Base => &self.keys,
            Mode::Layer => &self.layer2,
            Mode::Talking => &self.talking,
        }
    }

    fn match_modified(table: &[Binding], detail: u32, mods: KeyButMask) -> Option<&Action> {
        table
            .iter()
            .filter(|b| b.key as u32 == detail && b.mods != KeyButMask::default() && mods.contains(b.mods))
            .max_by_key(|b| u16::from(b.mods).count_ones())
            .map(|b| &b.action)
    }

    fn match_plain(table: &[Binding], detail: u32) -> Option<&Action> {
        table
            .iter()
            .find(|b| b.key as u32 == detail && b.mods == KeyButMask::default())
            .map(|b| &b.action)
    }

    /// The binding in effect, and its layer: modifier-qualified bindings win
    /// over plain ones, and a key without a binding in `mode` keeps its
    /// layer 1 one.
    fn action(&self, detail: u32, mods: KeyButMask, mode: Mode) -> Option<(&Action, Mode)> {
        let mods = hotkey_mods(mods);
        if mods != KeyButMask::default() {
            if let Some(a) = Self::match_modified(self.table(mode), detail, mods) {
                return Some((a, mode));
            }
            if mode != Mode::Base {
                if let Some(a) = Self::match_modified(&self.keys, detail, mods) {
                    return Some((a, Mode::Base));
                }
            }
        }
        match Self::match_plain(self.table(mode), detail) {
            Some(a) => Some((a, mode)),
            None => self.base(detail).map(|a| (a, Mode::Base)),
        }
    }

    /// `layer.json` for the overlay's grid: shown outside layer 1, with the
    /// held key (layer or talk) marked.
    fn grid(&self, mode: Mode, held: Option<u32>) -> serde_json::Value {
        let cells: Vec<_> = PAD.iter().map(|&k| {
            let base = self.base(k as u32);
            let (label, kind) = match (Self::match_plain(self.table(mode), k as u32), base) {
                (_, Some(a)) if held == Some(k as u32) => (a.label(), "layer"),
                (Some(a), _) => (a.label(), "action"),
                (None, Some(a)) => (a.label(), "empty"),
                (None, None) => ("—".to_string(), "empty"),
            };
            let base = base.map(|a| format!("layer 1: {}", a.label())).filter(|_| kind != "layer");
            serde_json::json!({ "label": label, "kind": kind, "base": base.unwrap_or_default() })
        }).collect();
        let title = if mode == Mode::Talking { "WHILE DICTATING" } else { "LAYER 2" };
        serde_json::json!({ "active": mode != Mode::Base, "ts": crate::pipeline::now_unix(), "title": title, "cells": cells })
    }
}

/// Synchronizes deferred `start` (when `DICTATE_DOUBLE_TAP` is configured)
/// between the hold timer thread and key-release handling on the X11 loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredState {
    Pending,
    Starting,
    Started,
    CancelledAsTap,
}

struct DeferredStart {
    state: Mutex<DeferredState>,
    cond: Condvar,
}

impl DeferredStart {
    fn new() -> Self {
        Self {
            state: Mutex::new(DeferredState::Pending),
            cond: Condvar::new(),
        }
    }

    fn is_pending(&self) -> bool {
        *self.state.lock().unwrap() == DeferredState::Pending
    }

    /// Waits up to `delay`. Returns `true` if the hold threshold elapsed and
    /// this thread now owns starting capture (`Starting`), or `false` if the
    /// key was released early as a tap.
    fn wait_to_start(&self, delay: Duration) -> bool {
        let guard = self.state.lock().unwrap();
        let (mut g, _) = self
            .cond
            .wait_timeout_while(guard, delay, |s| *s == DeferredState::Pending)
            .unwrap();
        if *g == DeferredState::Pending {
            *g = DeferredState::Starting;
            true
        } else {
            false
        }
    }

    fn mark_started(&self) {
        let mut guard = self.state.lock().unwrap();
        *guard = DeferredState::Started;
        self.cond.notify_all();
    }

    /// Called on key release. Returns `true` if the press was cancelled before
    /// starting (a quick tap), or `false` if capture has already begun.
    fn release(&self) -> bool {
        let mut guard = self.state.lock().unwrap();
        if *guard == DeferredState::Pending {
            *guard = DeferredState::CancelledAsTap;
            self.cond.notify_all();
            true
        } else {
            false
        }
    }

    /// Blocks (on a worker thread) until `dictate start` has finished so
    /// `dictate stop` never races ahead of it.
    fn wait_started(&self) {
        let guard = self.state.lock().unwrap();
        drop(
            self.cond
                .wait_while(guard, |s| *s == DeferredState::Starting)
                .unwrap(),
        );
    }
}

/// Pure double-tap detector: triggers only when the same key is tapped twice
/// within `window` with no other key pressed in between.
#[derive(Default)]
struct TapTracker {
    last: Option<(u32, Instant)>,
}

impl TapTracker {
    fn record_tap(&mut self, key: u32, now: Instant, window: Duration) -> bool {
        let matched = self
            .last
            .is_some_and(|(k, at)| k == key && now.saturating_duration_since(at) <= window);
        if matched {
            self.last = None;
            true
        } else {
            self.last = Some((key, now));
            false
        }
    }

    fn interrupt(&mut self, key: u32) {
        if self.last.is_some_and(|(k, _)| k != key) {
            self.last = None;
        }
    }

    fn clear(&mut self) {
        self.last = None;
    }
}

struct HeldTalk {
    key: u32,
    sentence: bool,
    buffer: bool,
    since: Instant,
    name: String,
    deferred: Option<Arc<DeferredStart>>,
}

/// Thread-safe writer for `layer.json` so a deferred hold timer can reveal
/// the `WHILE DICTATING` grid without ever racing past a key release.
struct GridWriter {
    path: Option<PathBuf>,
    shown: Mutex<Mode>,
}

impl GridWriter {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            shown: Mutex::new(Mode::Base),
        }
    }

    fn sync(&self, bindings: &Bindings, mode: Mode, held: Option<u32>) {
        let mut shown = self.shown.lock().unwrap();
        if mode == *shown {
            return;
        }
        *shown = mode;
        self.write_locked(bindings, mode, held);
    }

    /// Called from the deferred hold timer once capture starts: only reveals
    /// `Mode::Talking` if the key is still held and layer 2 isn't active.
    fn show_talking_if_held(&self, bindings: &Bindings, key: u32, released: &AtomicBool) {
        let mut shown = self.shown.lock().unwrap();
        if released.load(Ordering::SeqCst) || *shown == Mode::Layer {
            return;
        }
        if *shown != Mode::Talking {
            *shown = Mode::Talking;
            self.write_locked(bindings, Mode::Talking, Some(key));
        }
    }

    fn write_locked(&self, bindings: &Bindings, mode: Mode, held: Option<u32>) {
        let active = mode != Mode::Base;
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bindings.grid(mode, held).to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
        if active {
            let cfg = config::load().unwrap_or_default();
            let _ = Command::new(crate::pipeline::renderer_binary())
                .envs(cfg.osd_vars())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|mut c| std::thread::spawn(move || c.wait()));
        }
    }
}

pub fn run() -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("X display unavailable")?;
    let root = conn.setup().roots[screen].root;
    conn.extension_information(xinput::X11_EXTENSION_NAME)?
        .context("X server has no XInputExtension")?;
    // Raw events reach every selecting client regardless of grabs from 2.1 on.
    let v = conn.xinput_xi_query_version(2, 2)?.reply()?;
    anyhow::ensure!((v.major_version, v.minor_version) >= (2, 1), "XInput {}.{} is older than 2.1", v.major_version, v.minor_version);
    conn.xinput_xi_select_events(root, &[xinput::EventMask {
        deviceid: xinput::Device::ALL_MASTER.into(),
        mask: vec![XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE],
    }])?;
    let mut bindings = Bindings::load();
    let paths = config::load().ok().and_then(|c| crate::paths::Paths::resolve(&c.as_env(&Env::from_process())).ok());
    let grid = Arc::new(GridWriter::new(
        paths.as_ref().map(|p| crate::pipeline::overlay_state_path(&p.rundir).with_file_name("layer.json")),
    ));
    silence(&conn, &bindings)?;
    conn.flush()?;

    let exe = std::env::current_exe().unwrap_or_else(|_| "dictate".into());
    let state_dir = paths.as_ref().map(|p| p.state_dir.clone());
    // Talk rows are written on release but stamped with the press.
    let log = |key: u32, action: String, layer: u8, held: Option<f64>| {
        let Some(dir) = &state_dir else { return };
        let win = active_window(&conn, root);
        let pid = win.and_then(|w| window_pid(&conn, w));
        crate::usage::log_key(dir, &crate::usage::KeyPress {
            ts: crate::pipeline::now_unix() - held.unwrap_or(0.0),
            key: key_name(key),
            action,
            layer,
            app: win.map(|w| window_class(&conn, w)).unwrap_or_default(),
            pane: pid.and_then(crate::target::tmux_command).unwrap_or_default(),
            held,
        });
    };
    let run_instant = |action: &Action| match action {
        Action::Run(args) => spawn(&exe, args),
        &Action::Nav(nav) => {
            if let Some(pid) = active_window(&conn, root).and_then(|w| window_pid(&conn, w)) {
                crate::target::navigate(pid, nav);
            }
        }
        Action::Key(chord) => send_key_chord(chord.clone()),
        Action::Talk { .. } | Action::Layer | Action::Edit => {}
    };
    let mut held: Option<HeldTalk> = None;
    let mut released = Arc::new(AtomicBool::new(true));
    let mut layer: Option<u32> = None;
    let mut editing: Option<u32> = None;
    let mut taps = TapTracker::default();
    let daemon = |req: &str| paths.as_ref().and_then(|p| crate::daemon::request(p, req));
    loop {
        let mode = |layer: Option<u32>, held: &Option<HeldTalk>| match (layer, held) {
            (Some(_), _) => Mode::Layer,
            (None, Some(h)) if !h.deferred.as_ref().is_some_and(|d| d.is_pending()) => Mode::Talking,
            _ => Mode::Base,
        };
        match conn.wait_for_event().context("X connection lost")? {
            Event::XinputRawKeyPress(e) if !e.flags.contains(KeyEventFlags::KEY_REPEAT) => {
                // Any other key pressed breaks a pending double-tap sequence.
                taps.interrupt(e.detail);
                // Every key press on the desktop arrives here, so an edited
                // config applies from the next one.
                if bindings.reload_if_changed() {
                    silence(&conn, &bindings)?;
                    conn.flush()?;
                }
                let mods = modifiers(&conn, root);
                let Some((action, level)) = bindings.action(e.detail, mods, mode(layer, &held)).map(|(a, l)| (a.clone(), l)) else { continue };
                match &action {
                    Action::Layer => {
                        taps.clear();
                        layer = Some(e.detail);
                    }
                    Action::Edit => {
                        taps.clear();
                        if editing.is_none() && daemon("edit-start").as_deref() == Some("ok") {
                            editing = Some(e.detail);
                        }
                    }
                    &Action::Talk { sentence, buffer } => {
                        if held.is_none() {
                            let sentence = sentence || mods.contains(KeyButMask::SHIFT);
                            let buffer = buffer || mods.contains(KeyButMask::CONTROL);
                            let defer = bindings.double_tap.is_some() && !sentence && !buffer;
                            released = Arc::new(AtomicBool::new(false));
                            if defer {
                                let deferred = Arc::new(DeferredStart::new());
                                let d = Arc::clone(&deferred);
                                let exe_c = exe.clone();
                                let paths_c = paths.clone();
                                let rel_c = Arc::clone(&released);
                                let grid_c = Arc::clone(&grid);
                                let bindings_c = bindings.clone();
                                let delay = bindings.tap_hold_delay;
                                let key = e.detail;
                                std::thread::spawn(move || {
                                    if !d.wait_to_start(delay) {
                                        return;
                                    }
                                    run_blocking(&exe_c, &["start"]);
                                    d.mark_started();
                                    grid_c.show_talking_if_held(&bindings_c, key, &rel_c);
                                    if let Some(p) = paths_c {
                                        watch_recording(p, rel_c);
                                    }
                                });
                                held = Some(HeldTalk {
                                    key: e.detail,
                                    sentence,
                                    buffer,
                                    since: Instant::now(),
                                    name: action.name(),
                                    deferred: Some(deferred),
                                });
                            } else {
                                taps.clear();
                                let start_args: &[&str] = if buffer { &["start", "--buffer"] } else { &["start"] };
                                spawn(&exe, start_args);
                                if let Some(p) = paths.clone() {
                                    watch_recording(p, released.clone());
                                }
                                held = Some(HeldTalk {
                                    key: e.detail,
                                    sentence,
                                    buffer,
                                    since: Instant::now(),
                                    name: if buffer && !action.name().contains("buffer") {
                                        "talk-buffer".into()
                                    } else {
                                        action.name()
                                    },
                                    deferred: None,
                                });
                            }
                        }
                        // Logged on release, with the time held.
                    }
                    Action::Run(_) | Action::Nav(_) | Action::Key(_) => {
                        taps.clear();
                        run_instant(&action);
                    }
                }
                if !matches!(action, Action::Talk { .. }) {
                    log(e.detail, action.name(), level as u8, None);
                }
            }
            Event::XinputRawKeyRelease(e) => {
                if layer == Some(e.detail) {
                    layer = None;
                }
                if editing == Some(e.detail) {
                    editing = None;
                    daemon("edit-end");
                }
                if let Some(h) = held.take_if(|h| h.key == e.detail) {
                    released.store(true, Ordering::SeqCst);
                    if let Some(deferred) = h.deferred {
                        if deferred.release() {
                            // Released before tap_hold_delay: treat as a quick tap.
                            if taps.record_tap(h.key, Instant::now(), bindings.double_tap_window) {
                                if let Some(dt_action) = bindings.double_tap.clone() {
                                    run_instant(&dt_action);
                                    log(h.key, format!("double-tap:{}", dt_action.name()), Mode::Base as u8, None);
                                }
                            }
                        } else {
                            taps.clear();
                            let sentence = h.sentence || modifiers(&conn, root).contains(KeyButMask::SHIFT);
                            let exe_c = exe.clone();
                            let stop_args: Vec<&'static str> = if sentence {
                                vec!["stop", "--sentence"]
                            } else {
                                vec!["stop"]
                            };
                            std::thread::spawn(move || {
                                deferred.wait_started();
                                run_blocking(&exe_c, &stop_args);
                            });
                            let name = if sentence && h.name == "talk" {
                                "talk-sentence".into()
                            } else {
                                h.name
                            };
                            log(h.key, name, Mode::Base as u8, Some(h.since.elapsed().as_secs_f64()));
                        }
                    } else {
                        let sentence = h.sentence || modifiers(&conn, root).contains(KeyButMask::SHIFT);
                        let stop_args: &[&str] = match (h.buffer, sentence) {
                            (true, true) => &["stop", "--buffer", "--sentence"],
                            (true, false) => &["stop", "--buffer"],
                            (false, true) => &["stop", "--sentence"],
                            (false, false) => &["stop"],
                        };
                        spawn(&exe, stop_args);
                        let name = match (h.buffer, sentence) {
                            (true, true) => "talk-buffer-sentence".into(),
                            (true, false) => "talk-buffer".into(),
                            (false, true) if h.name == "talk" => "talk-sentence".into(),
                            _ => h.name,
                        };
                        log(h.key, name, Mode::Base as u8, Some(h.since.elapsed().as_secs_f64()));
                    }
                }
            }
            Event::MappingNotify(e) if e.request == Mapping::KEYBOARD => {
                silence(&conn, &bindings)?;
                conn.flush()?;
            }
            _ => {}
        }
        let now = mode(layer, &held);
        let marked = if now == Mode::Layer { layer } else { held.as_ref().map(|h| h.key) };
        grid.sync(&bindings, now, marked);
    }
}

/// Clears the bound keys' keysyms unless already clear. Our own change
/// comes back as a MappingNotify, which then finds nothing to do.
fn silence(conn: &impl Connection, bindings: &Bindings) -> Result<()> {
    for b in bindings.keys.iter().chain(&bindings.layer2).chain(&bindings.talking) {
        let key = b.key;
        let map = conn.get_keyboard_mapping(key, 1)?.reply()?;
        if map.keysyms.iter().any(|&s| s != 0) {
            let none = vec![0; map.keysyms_per_keycode as usize];
            conn.change_keyboard_mapping(1, key, map.keysyms_per_keycode, &none)?.check()?;
        }
    }
    Ok(())
}

fn atom(conn: &impl Connection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
}

/// The EWMH active window.
fn active_window(conn: &impl Connection, root: Window) -> Option<Window> {
    conn.get_property(false, root, atom(conn, b"_NET_ACTIVE_WINDOW")?, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?
        .value32()?.next()
        .filter(|&w| w != 0)
}

fn window_pid(conn: &impl Connection, win: Window) -> Option<u32> {
    conn.get_property(false, win, atom(conn, b"_NET_WM_PID")?, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?
        .value32()?.next()
}

fn window_class(conn: &impl Connection, win: Window) -> String {
    conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| crate::x11::wm_class_name(&r.value))
        .unwrap_or_default()
}

/// Raw events carry no modifier state; the pointer query does.
fn modifiers(conn: &impl Connection, root: Window) -> KeyButMask {
    conn.query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.mask)
        .unwrap_or_default()
}

/// Sends a key chord via XTest on a worker thread so the XInput2 loop never
/// blocks; falls back to `xdotool` if XTest or chord parsing fails.
fn send_key_chord(chord: String) {
    std::thread::spawn(move || {
        let sent = crate::x11::X::connect()
            .and_then(|x| x.send_keys(&[chord.as_str()], Duration::from_millis(8)));
        if sent.is_ok() {
            return;
        }
        if let Err(e) = Command::new("xdotool")
            .args(["key", "--clearmodifiers", &chord])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
        {
            eprintln!("dictate hotkey: key --clearmodifiers {chord}: {e}");
        }
    });
}

/// Runs `exe <args>` synchronously on the calling worker thread, alerting on
/// unexpected crashes just like `spawn`.
fn run_blocking(exe: &std::path::Path, args: &[&str]) {
    let cmd = args.join(" ");
    let child = Command::new(crate::paths::runnable(exe))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn();
    let failure = match child.and_then(|mut c| c.wait()) {
        Ok(status) => unreported(status).then(|| status.to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(why) = failure {
        eprintln!("dictate hotkey: {cmd}: {why}");
        crate::pipeline::alert_from_env(
            &format!("dictate: could not run dictate {cmd}"),
            &format!("{why} — run: dictate doctor"),
        );
    }
}

/// Runs `exe <args>` like a hotkey daemon would, reaped off-thread so the
/// event loop never waits on a slow stop. A press that cannot run must not
/// look like a recording, so that failure goes on screen.
fn spawn(exe: &std::path::Path, args: &[&str]) {
    let exe = exe.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    std::thread::spawn(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_blocking(&exe, &refs);
    });
}

/// Says so when the recorder dies along with the daemon while the key is
/// held: with the daemon gone, nobody else can.
fn watch_recording(paths: crate::paths::Paths, released: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut recording = false;
        while !released.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(300));
            if crate::state::read_live_pid(&paths.pidfile).is_some() {
                recording = true;
            } else if recording {
                // Without its pidfile it was cancelled; a live daemon reports
                // the end of its recorder itself.
                let reported = !paths.pidfile.exists()
                    || std::os::unix::net::UnixStream::connect(crate::daemon::socket_path(&paths)).is_ok();
                if !reported && !released.load(Ordering::SeqCst) {
                    crate::pipeline::alert_from_env("dictate: recording stopped",
                        "the dictation service or its recorder ended; release the key to transcribe what it caught");
                }
                return;
            }
        }
    });
}

/// Whether a command died without a word: exit 1 is an error it has already
/// shown or logged itself, anything else a crash or a binary that cannot load.
fn unreported(status: std::process::ExitStatus) -> bool {
    !matches!(status.code(), Some(0 | 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crashes_are_reported_and_plain_errors_are_not() {
        let run = |script: &str| Command::new("sh").args(["-c", script]).status().unwrap();
        assert!(!unreported(run("exit 0")));
        assert!(!unreported(run("exit 1")));
        assert!(unreported(run("exit 127")));
        assert!(unreported(run("kill -SEGV $$")));
    }

    #[test]
    fn a_deleted_binary_still_runs_itself() {
        assert_eq!(crate::paths::runnable(std::path::Path::new("/gone/dictate")), std::path::Path::new("/proc/self/exe"));
        let sh = std::path::Path::new("/bin/sh");
        assert_eq!(crate::paths::runnable(sh), sh);
    }

    #[test]
    fn default_bindings_parse() {
        let keys = parse_bindings(DEFAULT_BINDINGS).unwrap();
        let plain = |key: u8, action: Action| Binding { key, mods: KeyButMask::default(), action };
        assert!(keys.contains(&plain(197, Action::Talk { sentence: false, buffer: false })));
        assert!(keys.contains(&plain(193, Action::Talk { sentence: true, buffer: false })));
        assert!(keys.contains(&plain(199, Action::Nav(Nav::Window(1)))));
        assert!(keys.contains(&plain(200, Action::Nav(Nav::Pane(1)))));
        assert!(parse_bindings(DEFAULT_LAYER2)
            .unwrap()
            .contains(&plain(192, Action::Run(&["learn"]))));
    }

    #[test]
    fn buffer_bindings_and_double_tap_parse() {
        let keys = parse_bindings(
            "f19=talk alt+f19=buffer-paste f17=talk-buffer f15=buffer-paste f14=buffer-pop f16=buffer-clear f18=buffer-restore",
        )
        .unwrap();
        let plain = |key: u8, action: Action| Binding { key, mods: KeyButMask::default(), action };
        assert!(keys.contains(&Binding { key: 197, mods: KeyButMask::MOD1, action: Action::Run(&["buffer", "paste"]) }));
        assert!(keys.contains(&plain(195, Action::Talk { sentence: false, buffer: true })));
        assert!(keys.contains(&plain(193, Action::Run(&["buffer", "paste"]))));
        assert!(keys.contains(&plain(192, Action::Run(&["buffer", "pop"]))));
        assert!(keys.contains(&plain(194, Action::Run(&["buffer", "clear"]))));
        assert!(keys.contains(&plain(196, Action::Run(&["buffer", "restore"]))));

        let b = Bindings {
            path: None,
            stamp: None,
            keys,
            layer2: Vec::new(),
            talking: Vec::new(),
            double_tap: None,
            double_tap_window: Duration::from_millis(DEFAULT_DOUBLE_TAP_MS),
            tap_hold_delay: Duration::from_millis(DEFAULT_TAP_HOLD_MS),
        };
        assert_eq!(
            b.action(197, KeyButMask::MOD1 | KeyButMask::MOD2, Mode::Base),
            Some((&Action::Run(&["buffer", "paste"]), Mode::Base))
        );
        assert_eq!(
            b.action(197, KeyButMask::MOD2, Mode::Base),
            Some((&Action::Talk { sentence: false, buffer: false }, Mode::Base))
        );

        let talking = parse_bindings("f15=buffer-divert").unwrap();
        assert!(talking.contains(&plain(193, Action::Run(&["divert"]))));
        assert_eq!(talking[0].action.name(), "buffer-divert");

        assert_eq!(parse_double_tap("").unwrap(), None);
        assert_eq!(parse_double_tap("key:Return").unwrap(), Some(Action::Key("Return".into())));
        assert!(parse_double_tap("talk").is_err());
        assert!(parse_double_tap("layer").is_err());
    }

    #[test]
    fn tap_tracker_requires_consecutive_taps_within_window() {
        let mut taps = TapTracker::default();
        let t0 = Instant::now();
        let win = Duration::from_millis(350);

        assert!(!taps.record_tap(197, t0, win));
        assert!(taps.record_tap(197, t0 + Duration::from_millis(180), win));
        // Third quick tap starts a fresh sequence instead of double-firing.
        assert!(!taps.record_tap(197, t0 + Duration::from_millis(260), win));

        // Intervening key cancels the pending tap.
        taps.interrupt(38);
        assert!(!taps.record_tap(197, t0 + Duration::from_millis(320), win));

        // Expired window does not trigger.
        assert!(!taps.record_tap(197, t0 + Duration::from_millis(900), win));
    }

    #[test]
    fn deferred_start_distinguishes_quick_tap_from_hold() {
        // Quick tap: release before delay cancels start immediately.
        let d = Arc::new(DeferredStart::new());
        let d2 = Arc::clone(&d);
        let h = std::thread::spawn(move || d2.wait_to_start(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(10));
        assert!(d.release(), "release before delay should classify as tap");
        assert!(!h.join().unwrap(), "timer should not start capture after tap release");

        // Real hold: timer commits, release waits for mark_started.
        let d = Arc::new(DeferredStart::new());
        let d2 = Arc::clone(&d);
        let h = std::thread::spawn(move || {
            assert!(d2.wait_to_start(Duration::from_millis(15)));
            std::thread::sleep(Duration::from_millis(25));
            d2.mark_started();
        });
        std::thread::sleep(Duration::from_millis(25));
        assert!(!d.release(), "release after delay should see capture started");
        d.wait_started();
        h.join().unwrap();
    }

    #[test]
    fn key_names_and_chords() {
        assert_eq!(keycode("F13"), Some(191));
        assert_eq!(keycode("f24"), Some(202));
        assert_eq!(keycode("f12"), None);
        assert_eq!(keycode("200"), Some(200));
        assert_eq!(
            parse_bindings("f14=key:alt+BackSpace").unwrap(),
            vec![Binding { key: 192, mods: KeyButMask::default(), action: Action::Key("alt+BackSpace".into()) }]
        );
    }

    #[test]
    fn layer_two_falls_back_to_layer_one() {
        let b = Bindings {
            path: None,
            stamp: None,
            keys: parse_bindings("f13=layer f17=talk f14=key:alt+BackSpace").unwrap(),
            layer2: parse_bindings("f14=retry").unwrap(),
            talking: parse_bindings("f18=edit").unwrap(),
            double_tap: None,
            double_tap_window: Duration::from_millis(DEFAULT_DOUBLE_TAP_MS),
            tap_hold_delay: Duration::from_millis(DEFAULT_TAP_HOLD_MS),
        };
        let none = KeyButMask::default();
        assert_eq!(b.action(192, none, Mode::Layer), Some((&Action::Run(&["retry"]), Mode::Layer)));
        assert_eq!(b.action(192, none, Mode::Base), Some((&Action::Key("alt+BackSpace".into()), Mode::Base)));
        assert_eq!(b.action(195, none, Mode::Layer), Some((&Action::Talk { sentence: false, buffer: false }, Mode::Base)));
        assert_eq!(b.action(196, none, Mode::Talking), Some((&Action::Edit, Mode::Talking)));
        assert_eq!(b.action(196, none, Mode::Base), None);
        let grid = b.grid(Mode::Layer, Some(191));
        assert_eq!(grid["cells"][0]["kind"], "layer");
        assert_eq!(grid["cells"][1]["label"], "re-paste");
        assert_eq!(grid["cells"][1]["base"], "layer 1: ⌫ word");
        assert_eq!(grid["cells"][4]["kind"], "empty");
    }

    #[test]
    fn bad_bindings_are_errors() {
        assert!(parse_bindings("f14").is_err());
        assert!(parse_bindings("f14=jump").is_err());
        assert!(parse_bindings("f9=talk").is_err());
        assert!(parse_bindings("f14=key:").is_err());
    }
}
