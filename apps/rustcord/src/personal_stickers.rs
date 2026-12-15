//! Personal Sticker Library for RustCord.
//!
//! Lets users save stickers from any Discord server, any official Discord sticker
//! pack, or any chat message into a personal collection, AND import local images
//! (`.png`, `.webp`, `.gif`, `.jpg`) as custom personal stickers.
//!
//! Stored under `<config_dir>/personal-stickers/`:
//! - `index.json` — saved Discord sticker references and custom local stickers.
//! - `files/<id>.<ext>` — copied local sticker images (strictly sanitized filenames).

use discord::model::Id;
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Maximum size for a local imported sticker image (8 MB).
pub const MAX_STICKER_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum number of saved personal stickers.
pub const MAX_PERSONAL_STICKERS: usize = 500;
const ALLOWED_EXTS: [&str; 5] = ["png", "webp", "gif", "jpg", "jpeg"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SavedStickerKind {
    /// A sticker saved from a Discord server or official Discord sticker pack.
    Discord {
        id: Id,
        format_type: u8,
        #[serde(default)]
        source: String,
    },
    /// A custom sticker imported from a local image file.
    Local {
        file: String,
        ext: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSticker {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub tags: String,
    pub kind: SavedStickerKind,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedIndex {
    stickers: Vec<SavedSticker>,
}

#[derive(Default)]
pub struct PersonalStickers {
    pub stickers: Vec<SavedSticker>,
    dir: Option<PathBuf>,
    /// Revision counter incremented on any change (invalidates picker section cache).
    pub revision: u64,
    /// Decoded preview textures for local custom stickers (`key` -> `Option<TextureHandle>`).
    textures: HashMap<String, Option<TextureHandle>>,
    /// Pending Lottie sticker JSON downloads waiting to be rendered to PNG and uploaded:
    /// URL -> (channel_id, sticker_name, reply_ref).
    pub pending_lottie_send: HashMap<String, (Id, String, Option<(Id, bool)>)>,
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

impl PersonalStickers {
    pub fn load(config_dir: Option<&Path>) -> Self {
        let dir = config_dir.map(|d| d.join("personal-stickers"));
        let stickers = dir
            .as_ref()
            .and_then(|d| match std::fs::read(d.join("index.json")) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    log::warn!("personal stickers: couldn't read index.json: {e}");
                    None
                }
            })
            .and_then(|b| match serde_json::from_slice::<SavedIndex>(&b) {
                Ok(idx) => Some(idx),
                Err(e) => {
                    log::warn!("personal stickers: couldn't parse index.json: {e}");
                    None
                }
            })
            .map(|idx| {
                idx.stickers
                    .into_iter()
                    .filter(|s| match &s.kind {
                        SavedStickerKind::Discord { .. } => !s.key.is_empty(),
                        SavedStickerKind::Local { file, .. } => !s.key.is_empty() && is_safe_filename(file),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        log::info!("personal stickers: loaded {} stickers", stickers.len());
        Self {
            stickers,
            dir,
            revision: 1,
            textures: HashMap::new(),
            pending_lottie_send: HashMap::new(),
        }
    }

    pub fn save(&self) {
        let Some(dir) = &self.dir else { return };
        let _ = std::fs::create_dir_all(dir);
        let idx = SavedIndex { stickers: self.stickers.clone() };
        if let Ok(json) = serde_json::to_vec_pretty(&idx) {
            let tmp = dir.join("index.json.tmp");
            if let Err(e) = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, dir.join("index.json"))) {
                log::warn!("personal stickers: couldn't save index.json: {e}");
            }
        }
    }

    fn files_dir(&self) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join("files"))
    }

    pub fn discord_key(id: Id) -> String {
        format!("d:{id}")
    }

    pub fn contains_discord(&self, id: Id) -> bool {
        let key = Self::discord_key(id);
        self.stickers.iter().any(|s| s.key == key)
    }

    /// Save or unsave a Discord/server sticker in the personal collection.
    /// Returns `true` if saved, `false` if removed.
    pub fn toggle_discord(&mut self, id: Id, name: String, format_type: u8, source: String, tags: String) -> Result<bool, String> {
        let key = Self::discord_key(id);
        if let Some(pos) = self.stickers.iter().position(|s| s.key == key) {
            self.stickers.remove(pos);
            self.revision = self.revision.wrapping_add(1);
            self.save();
            return Ok(false);
        }
        if self.stickers.len() >= MAX_PERSONAL_STICKERS {
            return Err(format!("Personal stickers full (max {MAX_PERSONAL_STICKERS})."));
        }
        self.stickers.insert(
            0,
            SavedSticker {
                key,
                name: name.chars().take(48).collect(),
                tags,
                kind: SavedStickerKind::Discord { id, format_type, source },
            },
        );
        self.revision = self.revision.wrapping_add(1);
        self.save();
        Ok(true)
    }

    /// Import a local image file as a custom personal sticker.
    pub fn add_local_file(&mut self, path: &Path) -> Result<SavedSticker, String> {
        if self.stickers.len() >= MAX_PERSONAL_STICKERS {
            return Err(format!("Personal stickers full (max {MAX_PERSONAL_STICKERS})."));
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(sanitize_ext)
            .ok_or_else(|| "Unsupported sticker format (use PNG, WebP, GIF, or JPG).".to_string())?;
        let meta = std::fs::metadata(path).map_err(|e| format!("Couldn't read sticker file: {e}"))?;
        if meta.len() == 0 || meta.len() > MAX_STICKER_BYTES {
            return Err("Sticker file must be between 1 byte and 8 MB.".into());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("Couldn't read sticker file: {e}"))?;
        // Verify it's actually a valid image within safe decode limits.
        crate::net_images::decode_limited(&bytes).map_err(|e| format!("Invalid image file: {e}"))?;
        let files = self.files_dir().ok_or("No config directory available.")?;
        std::fs::create_dir_all(&files).map_err(|e| format!("Couldn't create sticker folder: {e}"))?;
        let raw_id = format!("{:016x}", rand::random::<u64>());
        let file = format!("{raw_id}.{ext}");
        std::fs::write(files.join(&file), &bytes).map_err(|e| {
            log::warn!("personal stickers: couldn't write {file}: {e}");
            format!("Couldn't save sticker: {e}")
        })?;
        let name: String = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("My Sticker")
            .chars()
            .take(48)
            .collect();
        let sticker = SavedSticker {
            key: format!("l:{raw_id}"),
            name,
            tags: String::new(),
            kind: SavedStickerKind::Local { file, ext: ext.to_string() },
        };
        log::info!("personal stickers: imported local sticker '{}' ({} bytes, .{ext})", sticker.name, bytes.len());
        self.stickers.insert(0, sticker.clone());
        self.revision = self.revision.wrapping_add(1);
        self.save();
        Ok(sticker)
    }

    pub fn remove(&mut self, key: &str) {
        if let Some(pos) = self.stickers.iter().position(|s| s.key == key) {
            let removed = self.stickers.remove(pos);
            self.textures.remove(key);
            if let SavedStickerKind::Local { file, .. } = removed.kind {
                if is_safe_filename(&file) {
                    if let Some(files) = self.files_dir() {
                        let _ = std::fs::remove_file(files.join(&file));
                    }
                }
            }
            self.revision = self.revision.wrapping_add(1);
            self.save();
        }
    }

    pub fn local_path(&self, file: &str) -> Option<PathBuf> {
        if !is_safe_filename(file) {
            return None;
        }
        Some(self.files_dir()?.join(file))
    }

    /// Load (and cache) a thumbnail texture for a local custom sticker.
    pub fn local_texture(&mut self, ctx: &egui::Context, key: &str, file: &str) -> Option<TextureHandle> {
        if let Some(cached) = self.textures.get(key) {
            return cached.clone();
        }
        let tex = self.local_path(file).and_then(|p| std::fs::read(p).ok()).and_then(|bytes| {
            let img = crate::net_images::decode_limited(&bytes).ok()?;
            let thumb = if img.width() > 160 || img.height() > 160 { img.thumbnail(160, 160) } else { img };
            let rgba = thumb.to_rgba8();
            let color = ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
            Some(ctx.load_texture(format!("personal-sticker-{key}"), color, TextureOptions::LINEAR))
        });
        self.textures.insert(key.to_string(), tex.clone());
        tex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_persist_discord_stickers() {
        let root = std::env::temp_dir().join(format!("rustcord-pstick-test-{}", rand::random::<u64>()));
        let mut lib = PersonalStickers::load(Some(&root));
        assert!(lib.toggle_discord(Id(42), "Wumpus Wave".into(), 1, "Discord".into(), "wave".into()).unwrap());
        assert!(lib.contains_discord(Id(42)));

        let reloaded = PersonalStickers::load(Some(&root));
        assert_eq!(reloaded.stickers.len(), 1);
        assert_eq!(reloaded.stickers[0].name, "Wumpus Wave");

        assert!(!lib.toggle_discord(Id(42), "Wumpus Wave".into(), 1, "Discord".into(), "wave".into()).unwrap());
        assert!(!lib.contains_discord(Id(42)));
        let _ = std::fs::remove_dir_all(&root);
    }
}

