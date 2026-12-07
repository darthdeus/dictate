//! In-process X11: active window class/PID, reading and owning the CLIPBOARD
//! selection (the `clipboard-owner` worker), and synthesizing key chords via
//! XTest.
//!
//! Replaces per-delivery `xdotool getactivewindow getwindowclassname`,
//! `copyq clipboard` / `xclip -o` reads, `copyq copy` / `xclip` writes, and
//! `xdotool key` chords, each a process spawn (copyq: ~40 ms, xdotool: ~45 ms).

use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, CreateWindowAux,
    EventMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    CLIENT_MESSAGE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::connection::RequestConnection as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

/// Clipboard managers (CopyQ, Klipper) skip data offering this target with
/// the value `secret`, the same as `copyq copy` never entering CopyQ's
/// history: the dictation stays out of clipboard history while it is on the
/// clipboard. What it restores goes through copyq/xclip as before.
pub const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";

/// CopyQ treats data carrying its owner format as its own: not added to
/// history and, with `copy_clipboard` on, not copied into PRIMARY. That is
/// how `copyq copy` data behaved; without it the dictation would replace
/// the PRIMARY selection.
pub const COPYQ_OWNER: &str = "application/x-copyq-owner";

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    utf8: Atom,
    text: Atom,
    mime_utf8: Atom,
    mime_plain: Atom,
    incr: Atom,
    hint: Atom,
    copyq_owner: Atom,
    net_active_window: Atom,
    net_wm_pid: Atom,
    /// Property our own window receives conversions into.
    transfer: Atom,
    /// Marks a `clipboard-owner` worker's window.
    dictate_owner: Atom,
    /// Private target: the clipboard that worker will restore.
    dictate_prev: Atom,
}

pub struct X {
    conn: RustConnection,
    root: Window,
    win: Window,
    atoms: Atoms,
}

impl X {
    pub fn connect() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("X display unavailable")?;
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT, win, root, 0, 0, 1, 1, 0,
            WindowClass::INPUT_ONLY, COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        // Pipeline all interns, then collect.
        let names = [
            "CLIPBOARD", "TARGETS", "TIMESTAMP", "UTF8_STRING", "TEXT",
            "text/plain;charset=utf-8", "text/plain", "INCR", PASSWORD_HINT,
            "_NET_ACTIVE_WINDOW", "_NET_WM_PID", "DICTATE_SELECTION", "_DICTATE_CLIPBOARD_OWNER",
            "_DICTATE_PREV", COPYQ_OWNER,
        ];
        let cookies = names
            .iter()
            .map(|n| conn.intern_atom(false, n.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut a = Vec::with_capacity(names.len());
        for c in cookies {
            a.push(c.reply()?.atom);
        }
        let atoms = Atoms {
            clipboard: a[0], targets: a[1], timestamp: a[2], utf8: a[3], text: a[4],
            mime_utf8: a[5], mime_plain: a[6], incr: a[7], hint: a[8],
            net_active_window: a[9], net_wm_pid: a[10], transfer: a[11], dictate_owner: a[12],
            dictate_prev: a[13], copyq_owner: a[14],
        };
        conn.flush()?;
        Ok(Self { conn, root, win, atoms })
    }

    /// EWMH `_NET_ACTIVE_WINDOW` X11 window ID, if any.
    pub fn active_window_id(&self) -> Option<u32> {
        self.active_window()
    }

    /// True if X11 window `win` still exists on the server.
    pub fn window_exists(&self, win: u32) -> bool {
        if win == NONE {
            return false;
        }
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
    }

    /// Requests that the window manager activate (focus) `win` via EWMH
    /// `_NET_ACTIVE_WINDOW` (source indication 2 = pager/WM action, which i3
    /// honors) and polls `active_window_id()` every 5 ms until `win` is active
    /// or `timeout` elapses.
    pub fn activate_window(&self, win: u32, timeout: Duration) -> Result<bool> {
        if self.active_window_id() == Some(win) {
            return Ok(true);
        }
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: self.atoms.net_active_window,
            data: ClientMessageData::from([2u32, CURRENT_TIME, 0, 0, 0]),
        };
        self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        )?;
        self.conn.flush()?;
        let deadline = Instant::now() + timeout;
        loop {
            if self.active_window_id() == Some(win) {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(5).min(deadline - now));
        }
    }

    /// `_NET_WM_PID` of the EWMH active window.
    pub fn active_window_pid(&self) -> Option<u32> {
        let w = self.active_window()?;
        let r = self
            .conn
            .get_property(false, w, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        r.value32().and_then(|mut v| v.next())
    }

    /// Both WM_CLASS (class half) and `_NET_WM_PID` of `win`, pipelined in one
    /// round trip.
    pub fn window_class_and_pid(&self, win: u32) -> (String, Option<u32>) {
        let class_cookie = self.conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256);
        let pid_cookie = self.conn.get_property(false, win, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1);
        let class = class_cookie
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| wm_class_name(&r.value))
            .unwrap_or_default();
        let pid = pid_cookie
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()));
        (class, pid)
    }

    /// Both WM_CLASS (class half) and `_NET_WM_PID` of the EWMH active window,
    /// pipelined in one round trip after reading `_NET_ACTIVE_WINDOW`.
    pub fn active_window_class_and_pid(&self) -> (String, Option<u32>) {
        let Some(w) = self.active_window() else {
            return (String::new(), None);
        };
        self.window_class_and_pid(w)
    }

    fn active_window(&self) -> Option<Window> {
        self.conn
            .get_property(false, self.root, self.atoms.net_active_window, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .filter(|&w| w != NONE)
    }

    /// `xdotool getactivewindow getwindowclassname`: the class half of the
    /// focused window's WM_CLASS, or "" when there is no EWMH active window.
    pub fn active_window_class(&self) -> String {
        let Some(w) = self.active_window() else { return String::new() };
        let class = self
            .conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok());
        class
            .map(|r| wm_class_name(&r.value))
            .unwrap_or_default()
    }

    /// Next event, waiting at most until `deadline`.
    fn next_event(&self, deadline: Instant) -> Result<Option<Event>> {
        loop {
            if let Some(e) = self.conn.poll_for_event()? {
                return Ok(Some(e));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_micros(250));
        }
    }

    /// The CLIPBOARD as UTF-8 text: `Ok(None)` when nobody owns it or the
    /// owner has no text. Events that are not ours go to `other` (the owner
    /// worker must keep serving while it reads).
    pub fn read_clipboard_with(
        &self,
        timeout: Duration,
        other: &mut dyn FnMut(&X, Event),
    ) -> Result<Option<String>> {
        let owner = self.conn.get_selection_owner(self.atoms.clipboard)?.reply()?.owner;
        if owner == NONE {
            return Ok(None);
        }
        self.read_target(self.atoms.utf8, timeout, other)
    }

    /// The clipboard to restore after our paste. While another dictation's
    /// worker still holds it (back-to-back dictations), that is the
    /// clipboard *it* will restore, not its dictation.
    pub fn read_restorable(&self, timeout: Duration) -> Result<Option<String>> {
        let owner = self.conn.get_selection_owner(self.atoms.clipboard)?.reply()?.owner;
        if owner == NONE {
            return Ok(None);
        }
        let is_worker = self
            .conn
            .get_property(false, owner, self.atoms.dictate_owner, AtomEnum::ANY, 0, 1)?
            .reply()
            .is_ok_and(|r| r.type_ != NONE);
        if is_worker {
            if let Ok(Some(prev)) = self.read_target(self.atoms.dictate_prev, timeout, &mut |_, _| {}) {
                return Ok(Some(prev));
            }
        }
        self.read_target(self.atoms.utf8, timeout, &mut |_, _| {})
    }

    fn read_target(&self, target: Atom, timeout: Duration, other: &mut dyn FnMut(&X, Event)) -> Result<Option<String>> {
        let deadline = Instant::now() + timeout;
        self.conn.delete_property(self.win, self.atoms.transfer)?;
        self.conn.convert_selection(self.win, self.atoms.clipboard, target, self.atoms.transfer, CURRENT_TIME)?;
        self.conn.flush()?;
        loop {
            match self.next_event(deadline)? {
                None => bail!("clipboard owner did not answer"),
                Some(Event::SelectionNotify(e)) if e.requestor == self.win && e.selection == self.atoms.clipboard => {
                    if e.property == NONE {
                        return Ok(None);
                    }
                    return self.take_transfer(deadline, other).map(Some);
                }
                Some(e) => other(self, e),
            }
        }
    }

    pub fn read_clipboard(&self, timeout: Duration) -> Result<Option<String>> {
        self.read_clipboard_with(timeout, &mut |_, _| {})
    }

    /// Reads (and deletes) the transfer property, following INCR.
    fn take_transfer(&self, deadline: Instant, other: &mut dyn FnMut(&X, Event)) -> Result<String> {
        let r = self.conn.get_property(true, self.win, self.atoms.transfer, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
        self.conn.flush()?;
        if r.type_ != self.atoms.incr {
            return Ok(String::from_utf8_lossy(&r.value).into_owned());
        }
        let mut data = Vec::new();
        loop {
            match self.next_event(deadline)? {
                None => bail!("clipboard transfer timed out"),
                Some(Event::PropertyNotify(e))
                    if e.window == self.win
                        && e.atom == self.atoms.transfer
                        && e.state == x11rb::protocol::xproto::Property::NEW_VALUE =>
                {
                    let r = self.conn.get_property(true, self.win, self.atoms.transfer, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
                    self.conn.flush()?;
                    if r.value.is_empty() {
                        return Ok(String::from_utf8_lossy(&data).into_owned());
                    }
                    data.extend_from_slice(&r.value);
                }
                Some(Event::PropertyNotify(_)) => {}
                Some(e) => other(self, e),
            }
        }
    }

    /// A server timestamp (ICCCM: never own a selection at CurrentTime).
    fn server_time(&self) -> Result<u32> {
        self.conn.change_property8(PropMode::APPEND, self.win, self.atoms.transfer, AtomEnum::STRING, &[])?;
        self.conn.flush()?;
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.next_event(deadline)? {
                None => bail!("no PropertyNotify for the timestamp"),
                Some(Event::PropertyNotify(e)) if e.window == self.win => return Ok(e.time),
                Some(_) => {}
            }
        }
    }

    /// Largest text `ClipboardOwner` serves in one property (no INCR on the
    /// sending side); larger dictations go through copyq/xclip.
    pub fn max_serve_bytes(&self) -> usize {
        self.conn.maximum_request_bytes().saturating_sub(1024)
    }

    /// Synthesizes one or more key chords via the XTest extension, clearing any
    /// held modifier keys first (like `xdotool key --clearmodifiers`) without
    /// spawning an external process.
    ///
    /// Fails before emitting any events if XTest is unavailable or any chord or
    /// keysym cannot be resolved, so callers can safely fall back to `xdotool`.
    pub fn send_keys(&self, chords: &[&str], delay: Duration) -> Result<()> {
        if chords.is_empty() {
            return Ok(());
        }
        let parsed: Vec<(Vec<Modifier>, u32)> = chords
            .iter()
            .map(|c| parse_chord(c))
            .collect::<Result<Vec<_>>>()?;

        self.conn
            .extension_information(xtest::X11_EXTENSION_NAME)?
            .context("X server has no XTEST extension")?;

        let setup = self.conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        if max_kc < min_kc {
            bail!("invalid X11 keycode range ({min_kc}..={max_kc})");
        }
        let count = (u16::from(max_kc) - u16::from(min_kc) + 1).min(255) as u8;
        let kb_cookie = self.conn.get_keyboard_mapping(min_kc, count)?;
        let km_cookie = self.conn.query_keymap()?;
        let mapping = kb_cookie.reply()?;
        let keymap = km_cookie.reply()?;

        // Resolve every chord up front so a missing keysym fails cleanly before
        // any synthetic events are sent.
        let mut resolved: Vec<(Vec<u8>, u8)> = Vec::with_capacity(parsed.len());
        for (i, (mods, keysym)) in parsed.into_iter().enumerate() {
            let mut mod_kcs = Vec::with_capacity(mods.len());
            for m in mods {
                let [primary, fallback] = m.keysyms();
                let kc = find_keycode(min_kc, mapping.keysyms_per_keycode, &mapping.keysyms, primary)
                    .or_else(|| find_keycode(min_kc, mapping.keysyms_per_keycode, &mapping.keysyms, fallback))
                    .with_context(|| format!("modifier {m:?} not mapped on X keyboard"))?;
                if !mod_kcs.contains(&kc) {
                    mod_kcs.push(kc);
                }
            }
            let key_kc = find_keycode(min_kc, mapping.keysyms_per_keycode, &mapping.keysyms, keysym)
                .with_context(|| format!("keysym 0x{keysym:x} for {:?} not mapped on X keyboard", chords[i]))?;
            resolved.push((mod_kcs, key_kc));
        }

        // Release any held modifier keycodes before sending chords; we do not
        // re-press them afterwards so stale keys released by the user during
        // transcription can never get stuck.
        let held_mods = held_modifier_keycodes(
            min_kc,
            mapping.keysyms_per_keycode,
            &mapping.keysyms,
            &keymap.keys,
        );
        if !held_mods.is_empty() {
            for kc in held_mods {
                self.conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, CURRENT_TIME, NONE, 0, 0, 0)?;
            }
            self.conn.flush()?;
        }

        let mut guard = KeyGuard { conn: &self.conn, pressed: Vec::new() };
        for (i, (mod_kcs, key_kc)) in resolved.iter().enumerate() {
            for &mc in mod_kcs {
                guard.press(mc)?;
            }
            guard.press(*key_kc)?;
            self.conn.flush()?;
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            guard.release_all()?;
            self.conn.flush()?;
            if i + 1 < resolved.len() && !delay.is_zero() {
                std::thread::sleep(delay / 2);
            }
        }
        self.conn.sync()?;
        Ok(())
    }
}

/// Ensures every key pressed by `send_keys` is released in reverse order even
/// if an X11 request fails mid-chord.
struct KeyGuard<'a> {
    conn: &'a RustConnection,
    pressed: Vec<u8>,
}

impl<'a> KeyGuard<'a> {
    fn press(&mut self, kc: u8) -> Result<()> {
        self.conn.xtest_fake_input(KEY_PRESS_EVENT, kc, CURRENT_TIME, NONE, 0, 0, 0)?;
        self.pressed.push(kc);
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let mut first_err = None;
        while let Some(kc) = self.pressed.pop() {
            if let Err(e) = self.conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, CURRENT_TIME, NONE, 0, 0, 0) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e.into());
        }
        Ok(())
    }
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        if !self.pressed.is_empty() {
            let _ = self.release_all();
            let _ = self.conn.flush();
        }
    }
}

/// Modifier keys supported in chord notation (`parse_chord`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Super,
}

impl Modifier {
    /// Primary and fallback X11 keysyms for this modifier (`*_L`, `*_R`).
    pub fn keysyms(self) -> [u32; 2] {
        match self {
            Modifier::Ctrl => [0xffe3, 0xffe4],  // Control_L, Control_R
            Modifier::Shift => [0xffe1, 0xffe2], // Shift_L, Shift_R
            Modifier::Alt => [0xffe9, 0xffea],   // Alt_L, Alt_R
            Modifier::Super => [0xffeb, 0xffec], // Super_L, Super_R
        }
    }
}

/// Non-lock modifier keysyms cleared when held before synthesizing chords.
const MODIFIER_KEYSYMS: &[u32] = &[
    0xffe1, // Shift_L
    0xffe2, // Shift_R
    0xffe3, // Control_L
    0xffe4, // Control_R
    0xffe7, // Meta_L
    0xffe8, // Meta_R
    0xffe9, // Alt_L
    0xffea, // Alt_R
    0xffeb, // Super_L
    0xffec, // Super_R
    0xffed, // Hyper_L
    0xffee, // Hyper_R
    0xfe03, // ISO_Level3_Shift
];

fn parse_modifier(tok: &str) -> Option<Modifier> {
    match tok.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" | "control_r" => Some(Modifier::Ctrl),
        "shift" | "shift_l" | "shift_r" => Some(Modifier::Shift),
        "alt" | "alt_l" | "alt_r" | "meta" | "mod1" => Some(Modifier::Alt),
        "super" | "super_l" | "super_r" | "mod4" => Some(Modifier::Super),
        _ => None,
    }
}

/// Maps an X11/xdotool key name (single printable ASCII char or common keysym
/// name) to its X11 keysym value.
pub fn keysym_for_name(name: &str) -> Option<u32> {
    let bytes = name.as_bytes();
    if bytes.len() == 1 {
        let b = bytes[0];
        if (0x21..=0x7e).contains(&b) {
            return Some(u32::from(b));
        }
        return None;
    }
    match name {
        "space" | "Space" => Some(0x0020),
        "BackSpace" | "backspace" => Some(0xff08),
        "Tab" | "tab" => Some(0xff09),
        "Return" | "return" | "Enter" | "enter" => Some(0xff0d),
        "Escape" | "escape" | "Esc" | "esc" => Some(0xff1b),
        "Home" | "home" => Some(0xff50),
        "Left" | "left" => Some(0xff51),
        "Up" | "up" => Some(0xff52),
        "Right" | "right" => Some(0xff53),
        "Down" | "down" => Some(0xff54),
        "Prior" | "Page_Up" | "page_up" => Some(0xff55),
        "Next" | "Page_Down" | "page_down" => Some(0xff56),
        "End" | "end" => Some(0xff57),
        "Insert" | "insert" => Some(0xff63),
        "Delete" | "delete" => Some(0xffff),
        "plus" => Some(0x002b),
        "minus" => Some(0x002d),
        "equal" => Some(0x003d),
        "comma" => Some(0x002c),
        "period" => Some(0x002e),
        "slash" => Some(0x002f),
        "semicolon" => Some(0x003b),
        "apostrophe" => Some(0x0027),
        "grave" => Some(0x0060),
        "bracketleft" => Some(0x005b),
        "backslash" => Some(0x005c),
        "bracketright" => Some(0x005d),
        "F1" | "f1" => Some(0xffbe),
        "F2" | "f2" => Some(0xffbf),
        "F3" | "f3" => Some(0xffc0),
        "F4" | "f4" => Some(0xffc1),
        "F5" | "f5" => Some(0xffc2),
        "F6" | "f6" => Some(0xffc3),
        "F7" | "f7" => Some(0xffc4),
        "F8" | "f8" => Some(0xffc5),
        "F9" | "f9" => Some(0xffc6),
        "F10" | "f10" => Some(0xffc7),
        "F11" | "f11" => Some(0xffc8),
        "F12" | "f12" => Some(0xffc9),
        _ => None,
    }
}

/// Parses an xdotool-style chord (`"ctrl+shift+v"`, `"ctrl+j"`, `"Return"`)
/// into deduplicated modifiers and its X11 keysym.
pub fn parse_chord(chord: &str) -> Result<(Vec<Modifier>, u32)> {
    let chord = chord.trim();
    if chord.is_empty() {
        bail!("empty key chord");
    }
    let parts: Vec<&str> = chord.split('+').collect();
    if parts.iter().any(|p| p.is_empty()) {
        bail!("malformed key chord: {chord:?}");
    }
    let (&key_part, mod_parts) = parts.split_last().unwrap();
    let mut mods = Vec::with_capacity(mod_parts.len());
    for &m in mod_parts {
        let Some(modifier) = parse_modifier(m) else {
            bail!("unknown modifier {m:?} in chord {chord:?}");
        };
        if !mods.contains(&modifier) {
            mods.push(modifier);
        }
    }
    let Some(keysym) = keysym_for_name(key_part) else {
        bail!("unknown key {key_part:?} in chord {chord:?}");
    };
    Ok((mods, keysym))
}

/// Finds the first keycode mapped to `target` keysym in a keyboard mapping
/// table, preferring column 0 (base unshifted level) over higher shift levels.
fn find_keycode(min_keycode: u8, keysyms_per_keycode: u8, keysyms: &[u32], target: u32) -> Option<u8> {
    let stride = usize::from(keysyms_per_keycode);
    if stride == 0 || target == 0 {
        return None;
    }
    for (idx, row) in keysyms.chunks_exact(stride).enumerate() {
        if row[0] == target {
            return min_keycode.checked_add(u8::try_from(idx).ok()?);
        }
    }
    for (idx, row) in keysyms.chunks_exact(stride).enumerate() {
        if row.iter().skip(1).any(|&ks| ks == target) {
            return min_keycode.checked_add(u8::try_from(idx).ok()?);
        }
    }
    None
}

/// Returns every modifier keycode in the mapping that is currently pressed in
/// `keymap` (32-byte `QueryKeymap` bitmask).
fn held_modifier_keycodes(
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[u32],
    keymap: &[u8; 32],
) -> Vec<u8> {
    let stride = usize::from(keysyms_per_keycode);
    if stride == 0 {
        return Vec::new();
    }
    let mut held = Vec::new();
    for (idx, row) in keysyms.chunks_exact(stride).enumerate() {
        let Some(kc) = u8::try_from(idx).ok().and_then(|o| min_keycode.checked_add(o)) else {
            break;
        };
        let pressed = (keymap[(kc / 8) as usize] & (1 << (kc % 8))) != 0;
        if pressed && row.iter().any(|ks| MODIFIER_KEYSYMS.contains(ks)) {
            held.push(kc);
        }
    }
    held
}

/// Class half of a WM_CLASS value (`instance\0class\0`).
pub fn wm_class_name(value: &[u8]) -> String {
    let mut parts = value.split(|&b| b == 0);
    let _instance = parts.next();
    parts
        .next()
        .map(|c| String::from_utf8_lossy(c).trim().to_string())
        .unwrap_or_default()
}

/// Our text as the CLIPBOARD selection: answers conversions for as long as
/// we own it.
pub struct ClipboardOwner {
    pub x: X,
    data: Served,
    owned: bool,
}

/// What a `ClipboardOwner` answers with.
struct Served {
    text: String,
    /// What this worker will restore, for a newer worker (`read_restorable`).
    prev: Option<String>,
    time: u32,
}

/// Latin-1 for the legacy STRING target; what doesn't fit becomes '?'.
fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect()
}

impl ClipboardOwner {
    /// Takes the CLIPBOARD and confirms the server lists us as its owner,
    /// so a paste sent after this returns cannot get the previous contents.
    pub fn take(x: X, text: String, prev: Option<String>) -> Result<Self> {
        if text.len() > x.max_serve_bytes() {
            bail!("text too large to serve without INCR");
        }
        x.conn.change_property8(PropMode::REPLACE, x.win, x.atoms.dictate_owner, AtomEnum::STRING, b"1")?;
        let time = x.server_time()?;
        x.conn.set_selection_owner(x.win, x.atoms.clipboard, time)?;
        let owner = x.conn.get_selection_owner(x.atoms.clipboard)?.reply()?.owner;
        if owner != x.win {
            bail!("could not take the clipboard");
        }
        Ok(Self { x, data: Served { text, prev, time }, owned: true })
    }

    /// Whether we still own the CLIPBOARD (no SelectionClear seen yet).
    pub fn owned(&self) -> bool {
        self.owned
    }

    /// Handles one event: answers conversion requests, notes losing the
    /// selection.
    pub fn handle(&mut self, e: Event) {
        handle_event(&self.x, &self.data, &mut self.owned, e);
    }

    /// Serves until `deadline` or until `stop()` says so; `stop` is asked
    /// at least every few milliseconds, not only when an event arrives.
    pub fn serve_until(&mut self, deadline: Instant, mut stop: impl FnMut(&Self) -> bool) -> Result<()> {
        while !stop(self) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if let Some(e) = self.x.next_event(deadline.min(now + Duration::from_millis(2)))? {
                self.handle(e);
            }
        }
        Ok(())
    }

    /// Answers whatever is already queued (refusing once we lost the
    /// selection), so no requestor is left waiting when we exit.
    pub fn drain(&mut self) {
        while let Ok(Some(e)) = self.x.conn.poll_for_event() {
            self.handle(e);
        }
    }

    /// The clipboard's current text, serving our own while we wait (we may
    /// still be the owner).
    pub fn read_clipboard(&mut self, timeout: Duration) -> Result<Option<String>> {
        let data = &self.data;
        let mut owned = self.owned;
        let r = self.x.read_clipboard_with(timeout, &mut |x, e| handle_event(x, data, &mut owned, e));
        self.owned = owned;
        r
    }
}

fn handle_event(x: &X, data: &Served, owned: &mut bool, e: Event) {
    match e {
        Event::SelectionClear(c) if c.selection == x.atoms.clipboard && c.owner == x.win => *owned = false,
        Event::SelectionRequest(r) => {
            let _ = answer(x, data, *owned, &r);
        }
        _ => {}
    }
}

fn answer(x: &X, data: &Served, owned: bool, r: &SelectionRequestEvent) -> Result<()> {
    let a = &x.atoms;
    let (text, time) = (data.text.as_str(), data.time);
    // Obsolete clients pass no property: use the target (ICCCM 2.2).
    let prop = if r.property == NONE { r.target } else { r.property };
    let ok = owned && r.selection == a.clipboard && {
        let t = r.target;
        if t == a.targets {
            let list = [a.targets, a.timestamp, a.utf8, a.mime_utf8, AtomEnum::STRING.into(), a.text, a.mime_plain, a.hint, a.copyq_owner];
            x.conn.change_property32(PropMode::REPLACE, r.requestor, prop, AtomEnum::ATOM, &list)?;
            true
        } else if t == a.timestamp {
            x.conn.change_property32(PropMode::REPLACE, r.requestor, prop, AtomEnum::INTEGER, &[time])?;
            true
        } else if t == a.utf8 || t == a.text {
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, a.utf8, text.as_bytes())?;
            true
        } else if t == a.mime_utf8 {
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, a.mime_utf8, text.as_bytes())?;
            true
        } else if t == Atom::from(AtomEnum::STRING) || t == a.mime_plain {
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, t, &latin1(text))?;
            true
        } else if t == a.dictate_prev && data.prev.is_some() {
            let prev = data.prev.as_deref().unwrap_or_default();
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, a.utf8, prev.as_bytes())?;
            true
        } else if t == a.copyq_owner {
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, a.copyq_owner, b"dictate")?;
            true
        } else if t == a.hint {
            x.conn.change_property8(PropMode::REPLACE, r.requestor, prop, a.hint, b"secret")?;
            true
        } else {
            false
        }
    };
    let ev = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: r.time,
        requestor: r.requestor,
        selection: r.selection,
        target: r.target,
        property: if ok { prop } else { NONE },
    };
    x.conn.send_event(false, r.requestor, EventMask::NO_EVENT, ev)?;
    x.conn.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_class_takes_class_half() {
        assert_eq!(wm_class_name(b"xterm\0XTerm\0"), "XTerm");
        assert_eq!(wm_class_name(b"Alacritty\0Alacritty\0"), "Alacritty");
        assert_eq!(wm_class_name(b"only-instance\0"), "");
        assert_eq!(wm_class_name(b""), "");
    }

    #[test]
    fn latin1_replaces_wide_chars() {
        assert_eq!(latin1("caf\u{e9} \u{17e}"), b"caf\xe9 ?".to_vec());
    }

    #[test]
    fn parse_chord_handles_paste_and_ending_chords() {
        assert_eq!(parse_chord("ctrl+v").unwrap(), (vec![Modifier::Ctrl], u32::from(b'v')));
        assert_eq!(
            parse_chord("ctrl+shift+v").unwrap(),
            (vec![Modifier::Ctrl, Modifier::Shift], u32::from(b'v'))
        );
        assert_eq!(parse_chord("ctrl+j").unwrap(), (vec![Modifier::Ctrl], u32::from(b'j')));
        assert_eq!(parse_chord("Return").unwrap(), (vec![], 0xff0d));
        assert_eq!(parse_chord("BackSpace").unwrap(), (vec![], 0xff08));
        assert_eq!(
            parse_chord("Super+Alt+F12").unwrap(),
            (vec![Modifier::Super, Modifier::Alt], 0xffc9)
        );
        // Duplicate modifiers are deduplicated in order.
        assert_eq!(
            parse_chord("ctrl+Control+shift+v").unwrap(),
            (vec![Modifier::Ctrl, Modifier::Shift], u32::from(b'v'))
        );
    }

    #[test]
    fn parse_chord_rejects_malformed_and_unknown() {
        for bad in ["", "   ", "ctrl+", "+v", "ctrl++v", "ctrl", "ctrl+shift", "bogus+v", "ctrl+NoSuchKey"] {
            assert!(parse_chord(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn keysym_table_covers_common_keys() {
        assert_eq!(keysym_for_name("v"), Some(0x0076));
        assert_eq!(keysym_for_name("j"), Some(0x006a));
        assert_eq!(keysym_for_name("space"), Some(0x0020));
        assert_eq!(keysym_for_name("Escape"), Some(0xff1b));
        assert_eq!(keysym_for_name("Delete"), Some(0xffff));
        assert_eq!(keysym_for_name("Tab"), Some(0xff09));
        assert_eq!(keysym_for_name("F1"), Some(0xffbe));
        assert_eq!(keysym_for_name("F12"), Some(0xffc9));
        assert_eq!(keysym_for_name(""), None);
        assert_eq!(keysym_for_name(" "), None);
    }

    #[test]
    fn find_keycode_prefers_base_column() {
        // min_keycode=8, 2 keysyms per keycode:
        // kc 8: ['a', 'v'] (v only in shifted level)
        // kc 9: ['v', 'V'] (v in base level 0)
        // kc 10: [Control_L, 0]
        let table = [
            u32::from(b'a'), u32::from(b'v'),
            u32::from(b'v'), u32::from(b'V'),
            0xffe3, 0,
        ];
        assert_eq!(find_keycode(8, 2, &table, u32::from(b'v')), Some(9));
        assert_eq!(find_keycode(8, 2, &table, u32::from(b'V')), Some(9));
        assert_eq!(find_keycode(8, 2, &table, 0xffe3), Some(10));
        assert_eq!(find_keycode(8, 2, &table, u32::from(b'z')), None);
        assert_eq!(find_keycode(8, 0, &table, u32::from(b'v')), None);
        assert_eq!(find_keycode(8, 2, &table, 0), None);
    }

    #[test]
    fn held_modifier_keycodes_detects_only_pressed_modifiers() {
        // kc 37 = Control_L, kc 38 = 'a', kc 39 = Shift_L, kc 40 = Caps_Lock
        let table = [
            0xffe3, 0,
            u32::from(b'a'), 0,
            0xffe1, 0,
            0xffe5, 0,
        ];
        let mut keymap = [0u8; 32];
        // Press kc 37 (Control_L), kc 38 ('a'), and kc 40 (Caps_Lock).
        for kc in [37u8, 38, 40] {
            keymap[(kc / 8) as usize] |= 1 << (kc % 8);
        }
        assert_eq!(held_modifier_keycodes(37, 2, &table, &keymap), vec![37]);
        // Also press kc 39 (Shift_L).
        keymap[(39 / 8) as usize] |= 1 << (39 % 8);
        assert_eq!(held_modifier_keycodes(37, 2, &table, &keymap), vec![37, 39]);
    }
}
