//! Custom Personal Soundboard module for RustCord.
//!
//! Lets the user build and manage their own local soundboard library stored under
//! `<config_dir>/personal-soundboard/`:
//! - Import any local audio clip (`.mp3`, `.wav`, `.ogg`, `.flac`, `.m4a`, `.aac`,
//!   capped at 10 MB per clip).
//! - Save Discord server or default sounds directly into the personal board.
//! - Play locally (preview) OR broadcast live into the active voice call via
//!   `voice::inject_soundboard_pcm` so everyone in the channel hears it.
//! - Rename, adjust per-clip volume, and remove sounds safely.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Maximum size of a single imported personal sound clip (10 MB).
pub const MAX_CLIP_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum number of personal sounds in the library.
pub const MAX_SOUNDS: usize = 200;
const ALLOWED_EXTS: [&str; 6] = ["mp3", "wav", "ogg", "flac", "m4a", "aac"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonalSound {
    pub id: String,
    pub name: String,
    pub emoji: Option<String>,
    /// Sanitized file name inside `<dir>/clips/` (never contains path separators).
    pub file: String,
    /// Per-sound volume multiplier (0.0..=2.0; 1.0 = normal).
    pub volume: f32,
    pub uses: u32,
}

impl Default for PersonalSound {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Sound".into(),
            emoji: None,
            file: String::new(),
            volume: 1.0,
            uses: 0,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedIndex {
    sounds: Vec<PersonalSound>,
}

#[derive(Default)]
pub struct PersonalSoundboard {
    pub sounds: Vec<PersonalSound>,
    dir: Option<PathBuf>,
    /// Cached decoded bytes for instant replay: sound id -> raw file bytes.
    bytes_cache: HashMap<String, Arc<[u8]>>,
    /// Discord sound URL waiting to finish downloading so it can be saved locally:
    /// URL -> (name, emoji, volume).
    pub pending_save: HashMap<String, (String, Option<String>, f32)>,
    /// Inline editing state inside the soundboard picker: (sound id, draft name).
    pub editing: Option<(String, String)>,
    /// When true, personal sounds play into the active voice call as well as locally.
    pub broadcast_to_call: bool,
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn sanitize_ext(ext: &str) -> Option<&'static str> {
    let lower = ext.trim_start_matches('.').to_ascii_lowercase();
    ALLOWED_EXTS.into_iter().find(|&e| e == lower)
}

fn new_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

impl PersonalSoundboard {
    pub fn load(config_dir: Option<&Path>) -> Self {
        let dir = config_dir.map(|d| d.join("personal-soundboard"));
        let sounds = dir
            .as_ref()
            .and_then(|d| match std::fs::read(d.join("index.json")) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    log::warn!("personal soundboard: couldn't read index.json: {e}");
                    None
                }
            })
            .and_then(|b| match serde_json::from_slice::<SavedIndex>(&b) {
                Ok(idx) => Some(idx),
                Err(e) => {
                    log::warn!("personal soundboard: couldn't parse index.json: {e}");
                    None
                }
            })
            .map(|idx| {
                idx.sounds
                    .into_iter()
                    .filter(|s| !s.id.is_empty() && is_safe_filename(&s.file))
                    .map(|mut s| {
                        s.volume = s.volume.clamp(0.0, 2.0);
                        s
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        log::info!("personal soundboard: loaded {} clips", sounds.len());
        Self {
            sounds,
            dir,
            bytes_cache: HashMap::new(),
            pending_save: HashMap::new(),
            editing: None,
            broadcast_to_call: true,
        }
    }

    pub fn save(&self) {
        let Some(dir) = &self.dir else { return };
        let _ = std::fs::create_dir_all(dir);
        let index = SavedIndex { sounds: self.sounds.clone() };
        if let Ok(json) = serde_json::to_vec_pretty(&index) {
            let tmp = dir.join("index.json.tmp");
            if let Err(e) = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, dir.join("index.json"))) {
                log::warn!("personal soundboard: couldn't save index.json: {e}");
            }
        }
    }

    fn clips_dir(&self) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join("clips"))
    }

    /// Import a local audio file into the personal soundboard.
    pub fn add_from_file(&mut self, path: &Path) -> Result<PersonalSound, String> {
        if self.sounds.len() >= MAX_SOUNDS {
            return Err(format!("Personal soundboard is full (max {MAX_SOUNDS} sounds)."));
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(sanitize_ext)
            .ok_or_else(|| "Unsupported audio format (use MP3, WAV, OGG, FLAC, M4A, or AAC).".to_string())?;
        let meta = std::fs::metadata(path).map_err(|e| format!("Couldn't read file: {e}"))?;
        if meta.len() == 0 {
            return Err("Audio file is empty.".into());
        }
        if meta.len() > MAX_CLIP_BYTES {
            return Err("Sound clip is too large (max 10 MB).".into());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("Couldn't read file: {e}"))?;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Custom Sound");
        let name: String = stem.chars().take(40).collect();
        self.add_from_bytes(name, Some("🔊".into()), 1.0, &bytes, ext)
    }

    /// Save raw audio bytes (e.g. from a local file or a Discord soundboard sound) into the library.
    pub fn add_from_bytes(&mut self, name: String, emoji: Option<String>, volume: f32, bytes: &[u8], ext: &str) -> Result<PersonalSound, String> {
        if self.sounds.len() >= MAX_SOUNDS {
            return Err(format!("Personal soundboard is full (max {MAX_SOUNDS} sounds)."));
        }
        if bytes.is_empty() || bytes.len() as u64 > MAX_CLIP_BYTES {
            return Err("Sound clip size must be between 1 byte and 10 MB.".into());
        }
        let ext = sanitize_ext(ext).unwrap_or("ogg");
        let clips = self.clips_dir().ok_or("No config directory available.")?;
        std::fs::create_dir_all(&clips).map_err(|e| format!("Couldn't create soundboard folder: {e}"))?;
        let id = new_id();
        let file = format!("{id}.{ext}");
        let dest = clips.join(&file);
        std::fs::write(&dest, bytes).map_err(|e| {
            log::warn!("personal soundboard: failed to write {file}: {e}");
            format!("Couldn't save sound file: {e}")
        })?;
        let clean_name: String = name.trim().chars().take(40).collect();
        let sound = PersonalSound {
            id: id.clone(),
            name: if clean_name.is_empty() { "Custom Sound".into() } else { clean_name },
            emoji,
            file,
            volume: volume.clamp(0.0, 2.0),
            uses: 0,
        };
        log::info!("personal soundboard: added clip '{}' ({} bytes, .{ext})", sound.name, bytes.len());
        self.bytes_cache.insert(id, Arc::from(bytes));
        self.sounds.push(sound.clone());
        self.save();
        Ok(sound)
    }

    /// Load a personal sound's bytes (cached in memory after first read).
    pub fn read_bytes(&mut self, id: &str) -> Result<Arc<[u8]>, String> {
        if let Some(b) = self.bytes_cache.get(id) {
            return Ok(b.clone());
        }
        let sound = self.sounds.iter().find(|s| s.id == id).ok_or("Sound not found.")?;
        if !is_safe_filename(&sound.file) {
            return Err("Invalid sound filename.".into());
        }
        let path = self.clips_dir().ok_or("No config directory.")?.join(&sound.file);
        let meta = std::fs::metadata(&path).map_err(|e| format!("Sound file missing: {e}"))?;
        if meta.len() > MAX_CLIP_BYTES {
            return Err("Sound file exceeds maximum allowed size.".into());
        }
        let bytes: Arc<[u8]> = Arc::from(std::fs::read(&path).map_err(|e| format!("Couldn't read sound: {e}"))?);
        if self.bytes_cache.len() >= 32 {
            self.bytes_cache.clear();
        }
        self.bytes_cache.insert(id.to_string(), bytes.clone());
        Ok(bytes)
    }

    pub fn remove(&mut self, id: &str) {
        if let Some(pos) = self.sounds.iter().position(|s| s.id == id) {
            let removed = self.sounds.remove(pos);
            self.bytes_cache.remove(id);
            if is_safe_filename(&removed.file) {
                if let Some(clips) = self.clips_dir() {
                    let _ = std::fs::remove_file(clips.join(&removed.file));
                }
            }
            if self.editing.as_ref().is_some_and(|(eid, _)| eid == id) {
                self.editing = None;
            }
            self.save();
        }
    }

    pub fn rename(&mut self, id: &str, name: String) {
        let trimmed: String = name.trim().chars().take(40).collect();
        if trimmed.is_empty() {
            return;
        }
        if let Some(s) = self.sounds.iter_mut().find(|s| s.id == id) {
            s.name = trimmed;
            self.save();
        }
    }

    pub fn set_volume(&mut self, id: &str, volume: f32) {
        if let Some(s) = self.sounds.iter_mut().find(|s| s.id == id) {
            s.volume = volume.clamp(0.0, 2.0);
            self.save();
        }
    }

    pub fn record_use(&mut self, id: &str) {
        if let Some(s) = self.sounds.iter_mut().find(|s| s.id == id) {
            s.uses = s.uses.saturating_add(1);
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_filenames() {
        assert!(is_safe_filename("abcdef0123456789.mp3"));
        assert!(!is_safe_filename("../evil.mp3"));
        assert!(!is_safe_filename("a/b.mp3"));
        assert!(!is_safe_filename("a\\b.mp3"));
        assert!(!is_safe_filename(""));
    }

    #[test]
    fn roundtrip_save_and_remove() {
        let root = std::env::temp_dir().join(format!("rustcord-psb-test-{}", rand::random::<u64>()));
        let mut board = PersonalSoundboard::load(Some(&root));
        let added = board.add_from_bytes("Airhorn".into(), Some("📯".into()), 1.2, b"RIFFfakewav", "wav").unwrap();
        assert_eq!(added.name, "Airhorn");
        assert_eq!(board.read_bytes(&added.id).unwrap().as_ref(), b"RIFFfakewav");

        board.rename(&added.id, "Mega Airhorn".into());
        let reloaded = PersonalSoundboard::load(Some(&root));
        assert_eq!(reloaded.sounds.len(), 1);
        assert_eq!(reloaded.sounds[0].name, "Mega Airhorn");

        board.remove(&added.id);
        assert!(board.sounds.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}

