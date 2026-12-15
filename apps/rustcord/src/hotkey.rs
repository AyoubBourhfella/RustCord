//! Global keyboard and extra-mouse-button hotkeys read system-wide on Windows
//! even when RustCord is minimized, unfocused, or behind a fullscreen game.
//!
//! Supports 1–3 key combinations (e.g. `F9`, `Shift+\``, `Ctrl+Shift+M`) for
//! both Push-to-Talk (hold) and custom global actions (toggle/press).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, Once, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    ToggleMute,
    ToggleDeafen,
    ToggleOverlayLock,
    ToggleOverlay,
    MusicPlayPause,
    MusicNext,
    MusicPrev,
    StopSoundboard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalBinding {
    pub action: HotkeyAction,
    pub keys: Vec<u32>,
}

/// Canonicalize left/right modifier keys so either Shift/Ctrl/Alt matches.
pub fn canonical_vk(vk: u32) -> u32 {
    match vk {
        0xA0 | 0xA1 => 0x10, // VK_SHIFT
        0xA2 | 0xA3 => 0x11, // VK_CONTROL
        0xA4 | 0xA5 => 0x12, // VK_MENU (Alt)
        other => other,
    }
}

/// Normalize a list of virtual-key codes into up to 3 unique keys, modifiers first.
pub fn normalize_combo(keys: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for &k in keys {
        let ck = canonical_vk(k);
        if ck == 0 || ck == 0x1B || out.contains(&ck) {
            continue;
        }
        out.push(ck);
    }
    let rank = |vk: u32| -> (u8, u32) {
        match vk {
            0x11 => (0, vk),        // Ctrl
            0x10 => (1, vk),        // Shift
            0x12 => (2, vk),        // Alt
            0x5B | 0x5C => (3, vk), // Win
            _ => (4, vk),
        }
    };
    out.sort_by_key(|&k| rank(k));
    out.truncate(3);
    out
}

/// The Push-to-Talk single key (legacy fallback); 0 = voice activity unless a multi-key combo is set.
static PTT_KEY: AtomicU32 = AtomicU32::new(0);
static PTT_ENABLED: AtomicBool = AtomicBool::new(false);
static PTT_COMBO: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static PTT_OVERRIDE: OnceLock<Mutex<Option<Vec<u32>>>> = OnceLock::new();
static WATCHER: Once = Once::new();

static RECORDING: AtomicBool = AtomicBool::new(false);
static BINDINGS: OnceLock<Mutex<Vec<GlobalBinding>>> = OnceLock::new();
static HOTKEY_TX: OnceLock<Mutex<Sender<HotkeyAction>>> = OnceLock::new();
static HOTKEY_CTX: OnceLock<Mutex<eframe::egui::Context>> = OnceLock::new();
static HOTKEY_WATCHER: Once = Once::new();

/// How long you keep sending after letting go (Discord's default release delay).
const RELEASE_MS: u64 = 20;

fn ptt_combo_lock() -> &'static Mutex<Vec<u32>> {
    PTT_COMBO.get_or_init(|| Mutex::new(Vec::new()))
}

fn ptt_override_lock() -> &'static Mutex<Option<Vec<u32>>> {
    PTT_OVERRIDE.get_or_init(|| Mutex::new(None))
}

fn bindings_lock() -> &'static Mutex<Vec<GlobalBinding>> {
    BINDINGS.get_or_init(|| Mutex::new(Vec::new()))
}

#[cfg(windows)]
pub fn pressed(vk: u32) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    vk != 0 && unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0
}

#[cfg(not(windows))]
pub fn pressed(_: u32) -> bool {
    false
}

/// All keys / extra mouse buttons currently held down (up to 3, modifiers first, excludes Left/Right mouse & generic duplicates).
pub fn currently_pressed_keys() -> Vec<u32> {
    let mut raw = Vec::new();
    for vk in 4..=254u32 {
        // Skip reserved (7), generic 0x10..=0x12 (we canonicalize L/R 0xA0..=0xA5 below), and Esc (0x1B).
        if matches!(vk, 7 | 0x10..=0x12 | 0x1B) {
            continue;
        }
        if pressed(vk) {
            raw.push(vk);
        }
    }
    normalize_combo(&raw)
}

/// Pause global keybind firing while recording a shortcut in Settings.
pub fn set_recording(recording: bool) {
    RECORDING.store(recording, Ordering::Release);
}

/// True while all keys in `keys` are currently held (extras allowed — used for hold-to-talk).
pub fn combo_pressed(keys: &[u32]) -> bool {
    !keys.is_empty() && keys.iter().all(|&vk| pressed(vk))
}

/// True while all keys in `keys` are held AND no unbound modifier (Ctrl/Shift/Alt) is pressed.
fn exact_combo_pressed(keys: &[u32]) -> bool {
    if !combo_pressed(keys) {
        return false;
    }
    for m in [0x10u32, 0x11, 0x12] {
        let bound = keys.iter().any(|&k| canonical_vk(k) == m);
        if !bound && pressed(m) {
            return false;
        }
    }
    true
}

/// The middle mouse button's code.
pub const MIDDLE_BUTTON: u32 = 4;

/// Whether `vk` is currently part of the Push-to-Talk shortcut.
pub fn is_push_to_talk(vk: u32) -> bool {
    if vk == 0 {
        return false;
    }
    let ck = canonical_vk(vk);
    if let Ok(c) = ptt_combo_lock().lock() {
        return c.iter().any(|&k| canonical_vk(k) == ck);
    }
    PTT_KEY.load(Ordering::Acquire) == vk
}

/// What to call a key in the settings.
pub fn name(vk: u32) -> String {
    match vk {
        0 => "None".into(),
        MIDDLE_BUTTON => "Middle Mouse".into(),
        5 => "Mouse 4".into(),
        6 => "Mouse 5".into(),
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0d => "Enter".into(),
        0x10 => "Shift".into(),
        0x11 => "Ctrl".into(),
        0x12 => "Alt".into(),
        0x13 => "Pause".into(),
        0x14 => "Caps Lock".into(),
        0x1b => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "Page Up".into(),
        0x22 => "Page Down".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2d => "Insert".into(),
        0x2e => "Delete".into(),
        0x30..=0x39 | 0x41..=0x5a => char::from_u32(vk).map(String::from).unwrap_or_default(),
        0x5b => "Left Win".into(),
        0x5c => "Right Win".into(),
        0x60..=0x69 => format!("Numpad {}", vk - 0x60),
        0x6a => "Numpad *".into(),
        0x6b => "Numpad +".into(),
        0x6d => "Numpad -".into(),
        0x6e => "Numpad .".into(),
        0x6f => "Numpad /".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6f),
        0x90 => "Num Lock".into(),
        0x91 => "Scroll Lock".into(),
        0xa0 => "Left Shift".into(),
        0xa1 => "Right Shift".into(),
        0xa2 => "Left Ctrl".into(),
        0xa3 => "Right Ctrl".into(),
        0xa4 => "Left Alt".into(),
        0xa5 => "Right Alt".into(),
        0xba => ";".into(),
        0xbb => "=".into(),
        0xbc => ",".into(),
        0xbd => "-".into(),
        0xbe => ".".into(),
        0xbf => "/".into(),
        0xc0 => "`".into(),
        0xdb => "[".into(),
        0xdc => "\\".into(),
        0xdd => "]".into(),
        0xde => "'".into(),
        other => format!("Key {other:#04x}"),
    }
}

fn apply_active_ptt_combo() {
    let enabled = PTT_ENABLED.load(Ordering::Acquire);
    let combo = if !enabled {
        Vec::new()
    } else if let Some(ov) = ptt_override_lock().lock().ok().and_then(|g| g.clone()).filter(|c| !c.is_empty()) {
        ov
    } else {
        let legacy = PTT_KEY.load(Ordering::Acquire);
        if legacy != 0 { vec![legacy] } else { Vec::new() }
    };

    let was_empty = ptt_combo_lock().lock().map(|c| c.is_empty()).unwrap_or(true);
    if let Ok(mut slot) = ptt_combo_lock().lock() {
        *slot = combo.clone();
    }
    if combo.is_empty() {
        voice::set_push_to_talk(None);
        return;
    }
    if was_empty {
        voice::set_push_to_talk(Some(false));
    }
    ensure_ptt_watcher();
}

fn ensure_ptt_watcher() {
    WATCHER.call_once(|| {
        let _ = std::thread::Builder::new().name("rustcord-ptt".into()).spawn(|| {
            let mut released_at: Option<std::time::Instant> = None;
            let mut sending = false;
            loop {
                let combo = ptt_combo_lock().lock().map(|c| c.clone()).unwrap_or_default();
                if combo.is_empty() {
                    sending = false;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                let down = !RECORDING.load(Ordering::Acquire) && combo_pressed(&combo);
                let want = if down {
                    released_at = None;
                    true
                } else {
                    let since = *released_at.get_or_insert_with(std::time::Instant::now);
                    sending && since.elapsed() < std::time::Duration::from_millis(RELEASE_MS)
                };
                if want != sending {
                    sending = want;
                    let still_on = ptt_combo_lock().lock().is_ok_and(|c| !c.is_empty());
                    if still_on {
                        voice::set_push_to_talk(Some(sending));
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        });
    });
}

/// Voice & Video → Input Mode (legacy single-key call from `voice_call::VoiceUi`):
/// preserves any multi-key `PTT_OVERRIDE` installed from `prefs.keybinds.ptt`.
pub fn set_push_to_talk(key: Option<u32>) {
    let key = key.filter(|k| *k != 0);
    PTT_ENABLED.store(key.is_some(), Ordering::Release);
    PTT_KEY.store(key.unwrap_or(0), Ordering::Release);
    apply_active_ptt_combo();
}

/// Set a 1..=3 key Push-to-Talk override combo (empty clears override back to legacy `ptt_key`).
pub fn set_push_to_talk_combo(enabled: bool, keys: &[u32]) {
    PTT_ENABLED.store(enabled, Ordering::Release);
    let norm = normalize_combo(keys);
    if let Ok(mut ov) = ptt_override_lock().lock() {
        *ov = if norm.is_empty() { None } else { Some(norm) };
    }
    apply_active_ptt_combo();
}

/// Update the active list of global action hotkeys checked system-wide every 20 ms.
pub fn update_global_hotkeys(bindings: Vec<GlobalBinding>) {
    if let Ok(mut slot) = bindings_lock().lock() {
        *slot = bindings
            .into_iter()
            .filter_map(|mut b| {
                b.keys = normalize_combo(&b.keys);
                (!b.keys.is_empty()).then_some(b)
            })
            .collect();
    }
}

/// Start the global hotkey listener thread (returns triggered actions).
pub fn start_global_hotkeys(ctx: eframe::egui::Context) -> Receiver<HotkeyAction> {
    let (tx, rx) = mpsc::channel();
    if let Some(cell) = HOTKEY_TX.get() {
        if let Ok(mut slot) = cell.lock() {
            *slot = tx;
        }
    } else {
        let _ = HOTKEY_TX.set(Mutex::new(tx));
    }
    if let Some(cell) = HOTKEY_CTX.get() {
        if let Ok(mut slot) = cell.lock() {
            *slot = ctx;
        }
    } else {
        let _ = HOTKEY_CTX.set(Mutex::new(ctx));
    }
    HOTKEY_WATCHER.call_once(|| {
        let _ = std::thread::Builder::new().name("rustcord-hotkeys".into()).spawn(|| {
            let mut prev_down: Vec<(HotkeyAction, bool)> = Vec::new();
            loop {
                if RECORDING.load(Ordering::Acquire) {
                    prev_down.clear();
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    continue;
                }
                let list = bindings_lock().lock().map(|b| b.clone()).unwrap_or_default();
                if list.is_empty() {
                    prev_down.clear();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                let mut next_state = Vec::with_capacity(list.len());
                let mut fired = Vec::new();
                for b in &list {
                    let down = exact_combo_pressed(&b.keys);
                    let was = prev_down.iter().find(|(a, _)| *a == b.action).is_some_and(|(_, w)| *w);
                    if down && !was {
                        fired.push(b.action);
                    }
                    next_state.push((b.action, down));
                }
                prev_down = next_state;

                if !fired.is_empty() {
                    if let Some(tx) = HOTKEY_TX.get().and_then(|m| m.lock().ok()) {
                        for act in fired {
                            let _ = tx.send(act);
                        }
                    }
                    if let Some(c) = HOTKEY_CTX.get().and_then(|m| m.lock().ok()) {
                        c.request_repaint();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
    });
    rx
}
