//! Discord's soundboard: the picker (call bar / Voice Connected panel), sending
//! a sound to the call, and playing the sounds people send
//! (VOICE_CHANNEL_EFFECT_SEND). Sounds aren't part of the voice stream: every
//! client downloads and plays them itself, so without this RustCord users heard
//! nothing when someone used the soundboard.

use super::SizedOffScreen;
use crate::app::RustCord;
use crate::style::{icon, icon_font, overlay, Theme};
use discord::model::Id;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Frame, Margin, Order, Rect, ScrollArea, Sense, Stroke, TextEdit, Ui};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Segoe Fluent "Audio" (a speaker with waves): the soundboard button.
pub const SOUNDBOARD: &str = "\u{E995}";
const PICKER_W: f32 = 500.0;
const PICKER_H: f32 = 480.0;

#[derive(Clone, Debug)]
pub struct Sound {
    pub id: Id,
    pub name: String,
    /// Discord's per-sound volume (0–1).
    pub volume: f32,
    pub emoji_id: Option<Id>,
    pub emoji_name: Option<String>,
    /// `None` for Discord's default sounds.
    pub guild: Option<Id>,
    pub available: bool,
}

impl Sound {
    fn parse(v: &Value, guild: Option<Id>) -> Option<Sound> {
        Some(Sound {
            id: Id::from_value(&v["sound_id"])?,
            name: v["name"].as_str().unwrap_or("Sound").to_string(),
            volume: v["volume"].as_f64().unwrap_or(1.0) as f32,
            emoji_id: Id::from_value(&v["emoji_id"]),
            emoji_name: v["emoji_name"].as_str().filter(|s| !s.is_empty()).map(String::from),
            guild: guild.or_else(|| Id::from_value(&v["guild_id"])),
            available: v["available"].as_bool().unwrap_or(true),
        })
    }

    pub fn url(id: Id) -> String {
        format!("https://cdn.discordapp.com/soundboard-sounds/{id}")
    }
}

/// How long a "played a soundboard effect" indicator remains visible on a user.
pub const EFFECT_DURATION: Duration = Duration::from_secs(4);

#[derive(Clone, Debug)]
pub struct ActiveSoundEffect {
    pub user_id: Id,
    pub channel_id: Id,
    pub sound_id: Option<Id>,
    pub sound_name: String,
    pub emoji_id: Option<Id>,
    pub emoji_name: Option<String>,
    pub started_at: Instant,
}

impl ActiveSoundEffect {
    /// Alpha factor (0.0..=1.0) fading out smoothly over the final 0.8 s.
    pub fn alpha(&self) -> f32 {
        let elapsed = self.started_at.elapsed().as_secs_f32();
        let total = EFFECT_DURATION.as_secs_f32();
        if elapsed >= total {
            0.0
        } else if elapsed <= total - 0.8 {
            1.0
        } else {
            ((total - elapsed) / 0.8).clamp(0.0, 1.0)
        }
    }
}

#[derive(Default)]
pub struct Soundboard {
    /// The picker: the button it hangs from and the frame it opened.
    pub open: Option<(Rect, u64)>,
    pub search: String,
    /// Each server's sounds (SOUNDBOARD_SOUNDS), once asked for.
    pub guild_sounds: HashMap<Id, Vec<Sound>>,
    pub requested: bool,
    /// Downloads to play locally when they land: URL → volume.
    pub pending: HashMap<String, f32>,
    /// Downloads of cross-server Discord sounds waiting to play locally AND inject into the active voice call: URL → Discord sound volume.
    pub pending_broadcast: HashMap<String, f32>,
    /// The last sound you sent, so its echo from the gateway doesn't play twice.
    last_sent: Option<(Id, Instant)>,
    volume_open: bool,
    /// Currently visible "who played what soundboard effect" badges.
    pub active_effects: Vec<ActiveSoundEffect>,
}

impl RustCord {
    pub fn soundboard_open(&self) -> bool {
        self.soundboard.open.is_some()
    }

    pub fn soundboard_anchor(&mut self, anchor: Rect) {
        if let Some(o) = self.soundboard.open.as_mut() {
            if o.0.center().distance(anchor.center()) < 400.0 {
                o.0 = anchor;
            }
        }
    }

    pub fn ensure_soundboard_metadata(&mut self) {
        self.api_get_once("soundboard-defaults", "/soundboard-default-sounds");
        if !self.soundboard.requested {
            self.soundboard.requested = true;
            let ids: Vec<String> = self.store.guilds.keys().map(|g| g.to_string()).collect();
            if !ids.is_empty() {
                self.backend.send(crate::backend::Command::GatewaySend(serde_json::json!({ "op": 31, "d": { "guild_ids": ids } })));
            }
        }
    }

    /// Expire old soundboard effect indicators and schedule repaint while any fade out.
    pub fn prune_soundboard_effects(&mut self) {
        if self.soundboard.active_effects.is_empty() {
            return;
        }
        let before = self.soundboard.active_effects.len();
        self.soundboard.active_effects.retain(|e| e.started_at.elapsed() < EFFECT_DURATION);
        if !self.soundboard.active_effects.is_empty() {
            self.ctx.request_repaint_after(Duration::from_millis(120));
        } else if before > 0 {
            self.ctx.request_repaint();
        }
    }

    /// Active soundboard effect for `user_id` in the current voice call, if any.
    pub fn soundboard_effect_for(&self, user_id: Id) -> Option<&ActiveSoundEffect> {
        let ch = self.voice.as_ref()?.channel;
        self.soundboard
            .active_effects
            .iter()
            .rev()
            .find(|e| e.user_id == user_id && e.channel_id == ch && e.started_at.elapsed() < EFFECT_DURATION)
    }

    fn lookup_sound_info(&self, sound_id: Id) -> Option<(String, Option<Id>, Option<String>)> {
        for list in self.soundboard.guild_sounds.values() {
            if let Some(s) = list.iter().find(|s| s.id == sound_id) {
                return Some((s.name.clone(), s.emoji_id, s.emoji_name.clone()));
            }
        }
        if let Some(Ok(Value::Array(list))) = self.api_result("soundboard-defaults") {
            for v in list {
                if Id::from_value(&v["sound_id"]) == Some(sound_id) {
                    if let Some(s) = Sound::parse(v, None) {
                        return Some((s.name, s.emoji_id, s.emoji_name));
                    }
                }
            }
        }
        None
    }

    fn record_soundboard_effect(
        &mut self,
        user_id: Id,
        channel_id: Id,
        sound_id: Option<Id>,
        sound_name: String,
        emoji_id: Option<Id>,
        emoji_name: Option<String>,
    ) {
        let dup = sound_id.is_some()
            && self.soundboard.active_effects.iter().any(|e| {
                e.user_id == user_id
                    && e.channel_id == channel_id
                    && e.sound_id == sound_id
                    && e.started_at.elapsed() < Duration::from_millis(1500)
            });
        if dup {
            return;
        }
        self.soundboard.active_effects.retain(|e| !(e.user_id == user_id && e.channel_id == channel_id));
        self.soundboard.active_effects.push(ActiveSoundEffect {
            user_id,
            channel_id,
            sound_id,
            sound_name,
            emoji_id,
            emoji_name,
            started_at: Instant::now(),
        });
        self.ctx.request_repaint();
    }

    /// The soundboard button: open the picker above it (or close it).
    pub fn toggle_soundboard(&mut self, anchor: Rect) {
        if self.soundboard.open.take().is_some() {
            return;
        }
        self.soundboard.open = Some((anchor, self.ctx.cumulative_pass_nr()));
        self.soundboard.search.clear();
        self.ensure_soundboard_metadata();
    }

    /// SOUNDBOARD_SOUNDS and the sound create / update / delete dispatches.
    pub fn soundboard_dispatch(&mut self, name: &str, d: &Value) {
        match name {
            "SOUNDBOARD_SOUNDS" | "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => {
                let Some(g) = Id::from_value(&d["guild_id"]) else { return };
                let list = d["soundboard_sounds"].as_array().into_iter().flatten().filter_map(|s| Sound::parse(s, Some(g))).collect();
                self.soundboard.guild_sounds.insert(g, list);
            }
            "GUILD_SOUNDBOARD_SOUND_CREATE" | "GUILD_SOUNDBOARD_SOUND_UPDATE" => {
                let Some(g) = Id::from_value(&d["guild_id"]) else { return };
                let Some(sound) = Sound::parse(d, Some(g)) else { return };
                let list = self.soundboard.guild_sounds.entry(g).or_default();
                match list.iter_mut().find(|s| s.id == sound.id) {
                    Some(s) => *s = sound,
                    None => list.push(sound),
                }
            }
            "GUILD_SOUNDBOARD_SOUND_DELETE" => {
                let (Some(g), Some(id)) = (Id::from_value(&d["guild_id"]), Id::from_value(&d["sound_id"])) else { return };
                if let Some(list) = self.soundboard.guild_sounds.get_mut(&g) {
                    list.retain(|s| s.id != id);
                }
            }
            // Someone (maybe you) played a sound or emoji effect in a call.
            "VOICE_CHANNEL_EFFECT_SEND" => {
                let Some(channel) = Id::from_value(&d["channel_id"]) else { return };
                if self.voice.as_ref().map(|v| v.channel) != Some(channel) {
                    return;
                }
                let user = Id::from_value(&d["user_id"]);
                if user.is_some_and(|u| self.voice_ui.locally_muted(u)) {
                    return;
                }
                let sound = Id::from_value(&d["sound_id"]);
                let d_emoji_id = Id::from_value(&d["emoji"]["id"]);
                let d_emoji_name = d["emoji"]["name"].as_str().filter(|s| !s.is_empty()).map(String::from);
                if let Some(uid) = user {
                    if sound.is_some() || d_emoji_id.is_some() || d_emoji_name.is_some() {
                        if sound.is_some() {
                            self.ensure_soundboard_metadata();
                        }
                        let (name, e_id, e_name) = sound
                            .and_then(|sid| self.lookup_sound_info(sid))
                            .map(|(n, eid, ename)| (n, eid.or(d_emoji_id), ename.or_else(|| d_emoji_name.clone())))
                            .unwrap_or_else(|| {
                                let fallback = if sound.is_some() { "Soundboard" } else { "Effect" };
                                (fallback.to_string(), d_emoji_id, d_emoji_name.clone())
                            });
                        self.record_soundboard_effect(uid, channel, sound, name, e_id, e_name);
                    }
                }
                let Some(sound) = sound else { return };
                if self.self_deaf {
                    return;
                }
                let ours = user.is_some() && user == self.store.me_id();
                if ours && self.soundboard.last_sent.is_some_and(|(id, at)| id == sound && at.elapsed() < Duration::from_secs(4)) {
                    return;
                }
                let volume = d["sound_volume"].as_f64().unwrap_or(1.0) as f32;
                self.play_sound(sound, volume);
            }
            _ => {}
        }
    }

    /// Play a sound locally at Discord's volume × the soundboard and output volumes.
    pub fn play_sound(&mut self, id: Id, volume: f32) {
        let gain = volume.clamp(0.0, 1.0) * self.voice_ui.prefs.soundboard_volume / 100.0 * self.voice_ui.prefs.output_volume / 100.0;
        let url = Sound::url(id);
        match self.audio.cache.get(&url).cloned() {
            Some(bytes) => self.audio.play_effect(bytes, gain),
            None => {
                self.soundboard.pending.insert(url.clone(), gain);
                self.backend.send(crate::backend::Command::FetchBytes(url));
            }
        }
    }

    /// A download finished: true if it was a sound waiting to play, broadcast, or be saved to Personal Soundboard.
    pub fn soundboard_bytes(&mut self, url: &str, bytes: Option<std::sync::Arc<[u8]>>) -> bool {
        let mut handled = false;
        if let Some((name, emoji, vol)) = self.personal_soundboard.pending_save.remove(url) {
            handled = true;
            if let Some(b) = &bytes {
                match self.personal_soundboard.add_from_bytes(name.clone(), emoji, vol, b, "ogg") {
                    Ok(_) => self.toast(format!("Saved \"{name}\" to Personal Soundboard."), false),
                    Err(e) => self.toast(e, true),
                }
            } else {
                self.toast(format!("Couldn't download \"{name}\" to save."), true);
            }
        }
        if let Some(vol) = self.soundboard.pending_broadcast.remove(url) {
            handled = true;
            if let Some(b) = &bytes {
                self.play_and_inject_bytes(b.clone(), vol);
            } else {
                log::warn!("soundboard: couldn't download cross-server sound {}", crate::net_images::log_url(url));
                self.toast("Couldn't download soundboard clip.", true);
            }
        }
        if let Some(gain) = self.soundboard.pending.remove(url) {
            handled = true;
            if let Some(b) = bytes {
                self.audio.play_effect(b, gain);
            } else {
                log::warn!("soundboard: couldn't download {}", crate::net_images::log_url(url));
            }
        }
        handled
    }

    /// Play raw audio bytes locally AND inject them into the active voice call (if connected & unmuted).
    fn play_and_inject_bytes(&mut self, bytes: std::sync::Arc<[u8]>, sound_volume: f32) {
        let sb_scale = self.voice_ui.prefs.soundboard_volume / 100.0;
        let out_scale = self.voice_ui.prefs.output_volume / 100.0;
        let local_gain = (sound_volume.clamp(0.0, 2.0) * sb_scale * out_scale).clamp(0.0, 2.0);
        self.audio.play_effect(bytes.clone(), local_gain);
        let in_call = self.voice.as_ref().is_some_and(|v| v.connected);
        if in_call && !self.self_mute && !self.self_deaf {
            let call_gain = (sound_volume.clamp(0.0, 2.0) * sb_scale).clamp(0.0, 2.0);
            std::thread::Builder::new()
                .name("rustcord-sb-decode".into())
                .spawn(move || match crate::audio::AudioPlayer::decode_to_mono_48k(bytes) {
                    Ok(pcm) => voice::inject_soundboard_pcm(pcm, call_gain),
                    Err(e) => log::warn!("soundboard: cross-server decode failed: {e}"),
                })
                .ok();
        }
    }

    /// Play a cross-server Discord soundboard sound directly into the active voice call
    /// (without Nitro) by downloading and mixing its audio into the voice stream.
    fn send_cross_server_sound(&mut self, sound: &Sound) {
        if !self.voice.as_ref().is_some_and(|v| v.connected) {
            self.toast("Join a voice channel to use the soundboard.", true);
            return;
        }
        if self.self_deaf {
            self.toast("You can't use the soundboard while deafened.", true);
            return;
        }
        if self.self_mute {
            self.toast("Unmute your mic so others can hear cross-server sounds.", false);
        }
        *self.voice_ui.prefs.sound_uses.entry(sound.id.0).or_default() += 1;
        self.voice_ui.changed();
        if let (Some(me), Some(ch)) = (self.store.me_id(), self.voice.as_ref().map(|v| v.channel)) {
            self.record_soundboard_effect(me, ch, Some(sound.id), sound.name.clone(), sound.emoji_id, sound.emoji_name.clone());
        }
        let url = Sound::url(sound.id);
        match self.audio.cache.get(&url).cloned() {
            Some(bytes) => self.play_and_inject_bytes(bytes, sound.volume),
            None => {
                self.soundboard.pending_broadcast.insert(url.clone(), sound.volume);
                self.backend.send(crate::backend::Command::FetchBytes(url));
            }
        }
    }

    /// Save a Discord server/default sound into the Personal Soundboard library.
    pub fn save_discord_sound_to_personal(&mut self, sound: &Sound) {
        let url = Sound::url(sound.id);
        let emoji = sound.emoji_name.clone().or_else(|| Some("🔊".into()));
        if let Some(bytes) = self.audio.cache.get(&url).cloned() {
            match self.personal_soundboard.add_from_bytes(sound.name.clone(), emoji, sound.volume, &bytes, "ogg") {
                Ok(_) => self.toast(format!("Saved \"{}\" to Personal Soundboard.", sound.name), false),
                Err(e) => self.toast(e, true),
            }
        } else {
            self.personal_soundboard.pending_save.insert(url.clone(), (sound.name.clone(), emoji, sound.volume));
            self.backend.send(crate::backend::Command::FetchBytes(url));
        }
    }

    /// Play a personal soundboard clip: locally always, and into the active voice call
    /// when `broadcast` is true and connected (not muted/deafened).
    pub fn play_personal_sound(&mut self, id: &str, broadcast: bool) {
        let Some((name, emoji, vol)) = self
            .personal_soundboard
            .sounds
            .iter()
            .find(|s| s.id == id)
            .map(|s| (s.name.clone(), s.emoji.clone(), s.volume))
        else {
            return;
        };
        let bytes = match self.personal_soundboard.read_bytes(id) {
            Ok(b) => b,
            Err(e) => {
                self.toast(format!("Couldn't play \"{name}\": {e}"), true);
                return;
            }
        };
        let sb_scale = self.voice_ui.prefs.soundboard_volume / 100.0;
        let out_scale = self.voice_ui.prefs.output_volume / 100.0;
        let local_gain = (vol * sb_scale * out_scale).clamp(0.0, 2.0);
        self.audio.play_effect(bytes.clone(), local_gain);
        if broadcast {
            self.personal_soundboard.record_use(id);
            let in_call = self.voice.as_ref().is_some_and(|v| v.connected);
            if in_call && !self.self_mute && !self.self_deaf {
                if let (Some(me), Some(ch)) = (self.store.me_id(), self.voice.as_ref().map(|v| v.channel)) {
                    self.record_soundboard_effect(me, ch, None, name.clone(), None, emoji);
                }
                let call_gain = (vol * sb_scale).clamp(0.0, 2.0);
                // Decode off the UI thread so large MP3/FLAC clips never stall rendering.
                std::thread::Builder::new()
                    .name("rustcord-psb-decode".into())
                    .spawn(move || {
                        match crate::audio::AudioPlayer::decode_to_mono_48k(bytes) {
                            Ok(pcm) => voice::inject_soundboard_pcm(pcm, call_gain),
                            Err(e) => log::warn!("personal soundboard: decode failed: {e}"),
                        }
                    })
                    .ok();
            }
        }
    }

    /// Open a native file dialog to import one or more local audio clips into Personal Soundboard.
    pub fn pick_personal_sounds(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .set_title("Add Personal Soundboard Clips")
            .add_filter("Audio files", &["mp3", "wav", "ogg", "flac", "m4a", "aac"])
            .pick_files()
        else {
            return;
        };
        let mut added = 0usize;
        let mut last_err = None;
        for path in files {
            match self.personal_soundboard.add_from_file(&path) {
                Ok(_) => added += 1,
                Err(e) => last_err = Some(e),
            }
        }
        if added > 0 {
            self.toast(format!("Added {added} sound{} to Personal Soundboard.", if added == 1 { "" } else { "s" }), false);
        } else if let Some(e) = last_err {
            self.toast(e, true);
        }
    }

    /// Play `sound` for everyone in the call.
    fn send_sound(&mut self, sound: &Sound) {
        let Some(v) = self.voice.as_ref().filter(|v| v.connected) else {
            self.toast("Join a voice channel to use the soundboard.", true);
            return;
        };
        if self.self_deaf {
            self.toast("You can't use the soundboard while deafened.", true);
            return;
        }
        let mut body = serde_json::json!({ "sound_id": sound.id.to_string() });
        if let Some(g) = sound.guild {
            body["source_guild_id"] = Value::String(g.to_string());
        }
        let channel = v.channel;
        self.api("soundboard-send", reqwest::Method::POST, format!("/channels/{channel}/send-soundboard-sound"), Some(body));
        self.soundboard.last_sent = Some((sound.id, Instant::now()));
        *self.voice_ui.prefs.sound_uses.entry(sound.id.0).or_default() += 1;
        self.voice_ui.changed();
        if let Some(me) = self.store.me_id() {
            self.record_soundboard_effect(me, channel, Some(sound.id), sound.name.clone(), sound.emoji_id, sound.emoji_name.clone());
        }
        self.play_sound(sound.id, sound.volume);
    }

    /// The picker: search, Frequently Used, then each server's sounds and
    /// Discord's defaults, three to a row.
    pub fn soundboard_ui(&mut self, ctx: &egui::Context) {
        if let Some(Err(e)) = self.api_take("soundboard-send") {
            self.toast(format!("Couldn't play the sound: {e}"), true);
        }
        let Some((anchor, opened)) = self.soundboard.open else { return };
        let t = self.theme.clone();
        let in_call = self.voice.as_ref().is_some_and(|v| v.connected);
        let defaults: Vec<Sound> = match self.api_result("soundboard-defaults") {
            Some(Ok(Value::Array(list))) => list.iter().filter_map(|s| Sound::parse(s, None)).collect(),
            _ => Vec::new(),
        };
        let call_guild = self.voice.as_ref().and_then(|v| v.guild);
        let nitro = self.store.me.as_ref().and_then(|m| m.premium_type).is_some_and(|p| p > 0);
        // Sections: the call's server first, then the rest by name.
        let mut guilds: Vec<(Id, String, Option<String>)> = self
            .soundboard
            .guild_sounds
            .iter()
            .filter(|(_, s)| !s.is_empty())
            .filter_map(|(g, _)| self.store.guilds.get(g).map(|gs| (*g, gs.guild.name.clone(), gs.guild.icon_url(64))))
            .collect();
        guilds.sort_by(|a, b| (Some(a.0) != call_guild).cmp(&(Some(b.0) != call_guild)).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        let query = self.soundboard.search.trim().to_lowercase();
        let matches = |s: &Sound| query.is_empty() || s.name.to_lowercase().contains(&query);
        let usable = |s: &Sound| s.available && (s.guild.is_none() || s.guild == call_guild || nitro);
        let mut all: HashMap<Id, Sound> = HashMap::new();
        for s in self.soundboard.guild_sounds.values().flatten().chain(defaults.iter()) {
            all.insert(s.id, s.clone());
        }
        let mut frequent: Vec<(u32, Sound)> = self
            .voice_ui
            .prefs
            .sound_uses
            .iter()
            .filter_map(|(id, n)| all.get(&Id(*id)).filter(|s| s.available).map(|s| (*n, s.clone())))
            .collect();
        frequent.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        frequent.truncate(6);
        let personal_list: Vec<crate::personal_soundboard::PersonalSound> = self
            .personal_soundboard
            .sounds
            .iter()
            .filter(|s| query.is_empty() || s.name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let loading = in_call && self.soundboard.guild_sounds.is_empty() && defaults.is_empty() && personal_list.is_empty();

        let mut send_native: Option<Sound> = None;
        let mut send_cross: Option<Sound> = None;
        let mut preview: Option<Sound> = None;
        let mut save_discord: Option<Sound> = None;
        let mut play_personal: Option<(String, bool)> = None;
        let mut delete_personal: Option<String> = None;
        let mut rename_personal: Option<(String, String)> = None;
        let mut vol_personal: Option<(String, f32)> = None;
        let mut add_personal = false;
        let mut stop_all = false;
        let mut broadcast_to_call = self.personal_soundboard.broadcast_to_call;
        let mut editing = self.personal_soundboard.editing.clone();
        let mut search = std::mem::take(&mut self.soundboard.search);
        let mut volume = self.voice_ui.prefs.soundboard_volume;
        let mut volume_open = self.soundboard.volume_open;
        let mut volume_done = false;
        let screen = ctx.screen_rect();
        // min/max, not clamp: a window narrower than the picker (or minimized)
        // makes the range empty, and f32::clamp panics on that.
        let x = (anchor.center().x - PICKER_W / 2.0).min(screen.right() - PICKER_W - 8.0).max(screen.left() + 8.0);
        let pos = pos2(x, anchor.top() - 8.0);
        let area = egui::Area::new(egui::Id::new("soundboard_picker")).order(Order::Foreground).pivot(Align2::LEFT_BOTTOM).fixed_pos(pos).constrain(true).sized_off_screen(ctx).show(ctx, |ui| {
            Frame::none()
                .fill(t.bg_floating)
                .rounding(8.0)
                .stroke(Stroke::new(1.0_f32, t.border_subtle))
                .shadow(egui::epaint::Shadow { offset: vec2(0.0, 12.0), blur: 24.0, spread: 0.0, color: Color32::from_black_alpha(90) })
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    ui.set_width(PICKER_W - 20.0);
                    ui.set_height(PICKER_H - 20.0);
                    // Search, stop button, and soundboard volume.
                    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
                    let field = bar.with_max_x(bar.right() - 78.0);
                    let id = egui::Id::new("soundboard_search");
                    let focused = ui.memory(|m| m.has_focus(id));
                    ui.painter().rect(field, 8.0, t.bg_tertiary, Stroke::new(1.0_f32, if focused { super::voice_menu::BLURPLE } else { t.border_subtle }));
                    ui.painter().text(pos2(field.left() + 16.0, field.center().y), Align2::CENTER_CENTER, icon::SEARCH, icon_font(14.0), t.text_muted);
                    let edit = Rect::from_min_max(pos2(field.left() + 30.0, field.top()), pos2(field.right() - 8.0, field.bottom()));
                    let mut eui = ui.new_child(egui::UiBuilder::new().max_rect(edit).layout(egui::Layout::left_to_right(egui::Align::Center)));
                    let r = eui.add(
                        TextEdit::singleline(&mut search)
                            .id(id)
                            .frame(false)
                            .hint_text(egui::RichText::new("Find the perfect sound").color(t.text_muted))
                            .font(FontId::proportional(15.0))
                            .text_color(t.text_normal)
                            .desired_width(edit.width()),
                    );
                    if ctx.cumulative_pass_nr() <= opened + 1 && editing.is_none() {
                        r.request_focus();
                    }
                    // Stop all playing soundboard effects.
                    let stop_r = Rect::from_center_size(pos2(bar.right() - 54.0, bar.center().y), vec2(32.0, 32.0));
                    let sr = ui.interact(stop_r, egui::Id::new("soundboard_stop"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                    let active_sb = voice::soundboard_pcm_active();
                    if sr.hovered() || active_sb {
                        ui.painter().rect_filled(stop_r, 8.0, if active_sb { crate::golive::LIVE_RED.gamma_multiply(0.85) } else { overlay(0.16) });
                    }
                    ui.painter().text(stop_r.center(), Align2::CENTER_CENTER, "\u{E71A}", icon_font(15.0), if active_sb || sr.hovered() { Color32::WHITE } else { t.interactive_normal });
                    if sr.on_hover_text("Stop Playing Sounds").clicked() {
                        stop_all = true;
                    }
                    let vb = Rect::from_center_size(pos2(bar.right() - 18.0, bar.center().y), vec2(32.0, 32.0));
                    let vr = ui.interact(vb, egui::Id::new("soundboard_volume"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                    if vr.hovered() || volume_open {
                        ui.painter().rect_filled(vb, 8.0, overlay(0.16));
                    }
                    ui.painter().text(vb.center(), Align2::CENTER_CENTER, icon::SPEAK, icon_font(18.0), if vr.hovered() || volume_open { t.header_primary } else { t.interactive_normal });
                    if vr.on_hover_text("Soundboard Volume").clicked() {
                        volume_open = !volume_open;
                    }
                    if volume_open {
                        ui.add_space(6.0);
                        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                        ui.painter().text(pos2(row.left() + 4.0, row.center().y), Align2::LEFT_CENTER, "Soundboard Volume", FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into())), t.text_normal);
                        let track = Rect::from_min_max(pos2(row.left() + 150.0, row.top() + 3.0), pos2(row.right() - 8.0, row.bottom() - 3.0));
                        let (_, done) = super::voice_menu::paint_slider(ui, &t, egui::Id::new("soundboard_volume_slider"), track, &mut volume, 100.0);
                        volume_done = done;
                    }
                    ui.add_space(8.0);
                    ScrollArea::vertical().id_salt("soundboard_scroll").auto_shrink([false, false]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                        // ---- Personal Soundboard section ----
                        {
                            let (hdr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
                            ui.painter().text(pos2(hdr.left() + 12.0, hdr.center().y), Align2::CENTER_CENTER, "\u{E735}", icon_font(14.0), Color32::from_rgb(0xf0, 0xb2, 0x32));
                            ui.painter().text(pos2(hdr.left() + 26.0, hdr.center().y), Align2::LEFT_CENTER, "Personal Soundboard", FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into())), t.header_primary);

                            // "+ Add Sound" button on the right.
                            let add_r = Rect::from_min_size(pos2(hdr.right() - 84.0, hdr.center().y - 12.0), vec2(82.0, 24.0));
                            let add_resp = ui.interact(add_r, egui::Id::new("psb_add_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            ui.painter().rect_filled(add_r, 6.0, if add_resp.hovered() { super::voice_menu::BLURPLE } else { super::voice_menu::BLURPLE.gamma_multiply(0.85) });
                            ui.painter().text(add_r.center(), Align2::CENTER_CENTER, "+ Add Clip", FontId::new(12.0, egui::FontFamily::Name(crate::style::BOLD.into())), Color32::WHITE);
                            if add_resp.on_hover_text("Import an MP3, WAV, OGG, FLAC, M4A, or AAC sound clip").clicked() {
                                add_personal = true;
                            }

                            // "Send to Call" toggle pill.
                            let bc_r = Rect::from_min_size(pos2(add_r.left() - 96.0, hdr.center().y - 12.0), vec2(90.0, 24.0));
                            let bc_resp = ui.interact(bc_r, egui::Id::new("psb_broadcast_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            let bc_bg = if broadcast_to_call { Color32::from_rgb(0x23, 0xa5, 0x5a) } else { overlay(0.14) };
                            ui.painter().rect_filled(bc_r, 6.0, if bc_resp.hovered() { bc_bg.gamma_multiply(1.1) } else { bc_bg });
                            ui.painter().text(
                                bc_r.center(),
                                Align2::CENTER_CENTER,
                                if broadcast_to_call { "Call: ON" } else { "Local Only" },
                                FontId::new(11.5, egui::FontFamily::Name(crate::style::BOLD.into())),
                                Color32::WHITE,
                            );
                            if bc_resp.on_hover_text("When ON, personal sounds mix into your voice call so everyone hears them").clicked() {
                                broadcast_to_call = !broadcast_to_call;
                            }

                            if personal_list.is_empty() {
                                let (empty_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
                                let msg = if query.is_empty() { "No personal sounds yet — click + Add Clip or save any server sound." } else { "No personal sounds match." };
                                ui.painter().text(pos2(empty_r.left() + 6.0, empty_r.center().y), Align2::LEFT_CENTER, msg, FontId::proportional(12.5), t.text_muted);
                            } else {
                                let cols = 3;
                                let gap = 8.0;
                                let w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;
                                for chunk in personal_list.chunks(cols) {
                                    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                                    for (i, ps) in chunk.iter().enumerate() {
                                        let r = Rect::from_min_size(pos2(row.left() + i as f32 * (w + gap), row.top()), vec2(w, 32.0));
                                        let resp = ui.interact(r, egui::Id::new(("psb_tile", &ps.id)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                                        let over = ui.rect_contains_pointer(r);
                                        ui.painter().rect_filled(r, 8.0, if over { overlay(0.24) } else { overlay(0.14) });
                                        let mut x = r.left() + 8.0;
                                        if let Some(e) = &ps.emoji {
                                            let er = super::paint_text_emoji(ui, &ui.painter_at(r), pos2(x, r.center().y), e, FontId::proportional(14.0), t.header_primary);
                                            x = er.right() + 5.0;
                                        }
                                        let controls_w = if over { 60.0 } else { 0.0 };
                                        let clip = ui.painter_at(Rect::from_min_max(r.min, pos2(r.right() - 4.0 - controls_w, r.bottom())));
                                        super::paint_text_emoji(ui, &clip, pos2(x, r.center().y), &ps.name, FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into())), t.header_primary);

                                        let mut sub_clicked = false;
                                        if over {
                                            let pr = Rect::from_center_size(pos2(r.right() - 48.0, r.center().y), vec2(18.0, 20.0));
                                            let p_resp = ui.interact(pr, egui::Id::new(("psb_prev", &ps.id)), Sense::click());
                                            ui.painter().text(pr.center(), Align2::CENTER_CENTER, icon::AUDIO, icon_font(12.0), if p_resp.hovered() { t.header_primary } else { t.interactive_normal });
                                            if p_resp.on_hover_text("Preview locally").clicked() {
                                                play_personal = Some((ps.id.clone(), false));
                                                sub_clicked = true;
                                            }
                                            let er = Rect::from_center_size(pos2(r.right() - 30.0, r.center().y), vec2(18.0, 20.0));
                                            let e_resp = ui.interact(er, egui::Id::new(("psb_edit", &ps.id)), Sense::click());
                                            ui.painter().text(er.center(), Align2::CENTER_CENTER, "\u{E70F}", icon_font(11.0), if e_resp.hovered() { t.header_primary } else { t.interactive_normal });
                                            if e_resp.on_hover_text("Rename / Volume").clicked() {
                                                editing = Some((ps.id.clone(), ps.name.clone()));
                                                sub_clicked = true;
                                            }
                                            let dr = Rect::from_center_size(pos2(r.right() - 12.0, r.center().y), vec2(18.0, 20.0));
                                            let d_resp = ui.interact(dr, egui::Id::new(("psb_del", &ps.id)), Sense::click());
                                            ui.painter().text(dr.center(), Align2::CENTER_CENTER, icon::CLOSE, icon_font(10.0), if d_resp.hovered() { crate::golive::LIVE_RED } else { t.interactive_normal });
                                            if d_resp.on_hover_text("Remove").clicked() {
                                                delete_personal = Some(ps.id.clone());
                                                sub_clicked = true;
                                            }
                                        }
                                        if resp.on_hover_text(format!("{} ({}%)", ps.name, (ps.volume * 100.0).round() as u32)).clicked() && !sub_clicked {
                                            play_personal = Some((ps.id.clone(), broadcast_to_call));
                                        }
                                    }
                                }
                            }
                            // Inline editor for renaming / adjusting per-clip volume.
                            if let Some((eid, ref mut draft)) = editing.as_mut() {
                                if let Some(ps) = personal_list.iter().find(|s| s.id == *eid) {
                                    let (erow, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
                                    ui.painter().rect_filled(erow, 6.0, t.bg_tertiary);
                                    let name_box = Rect::from_min_max(pos2(erow.left() + 6.0, erow.top() + 4.0), pos2(erow.left() + 180.0, erow.bottom() - 4.0));
                                    let mut nui = ui.new_child(egui::UiBuilder::new().max_rect(name_box).layout(egui::Layout::left_to_right(egui::Align::Center)));
                                    let nr = nui.add(TextEdit::singleline(draft).desired_width(name_box.width()));
                                    let mut clip_vol = ps.volume * 100.0;
                                    let slider_r = Rect::from_min_max(pos2(erow.left() + 190.0, erow.top() + 4.0), pos2(erow.right() - 62.0, erow.bottom() - 4.0));
                                    let (_, vdone) = super::voice_menu::paint_slider(ui, &t, egui::Id::new(("psb_vol", eid.as_str())), slider_r, &mut clip_vol, 200.0);
                                    if vdone || (clip_vol / 100.0 - ps.volume).abs() > 0.01 {
                                        vol_personal = Some((eid.clone(), clip_vol / 100.0));
                                    }
                                    let ok_r = Rect::from_min_size(pos2(erow.right() - 54.0, erow.top() + 5.0), vec2(48.0, 24.0));
                                    let ok_resp = ui.interact(ok_r, egui::Id::new("psb_edit_save"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                                    ui.painter().rect_filled(ok_r, 5.0, super::voice_menu::BLURPLE);
                                    ui.painter().text(ok_r.center(), Align2::CENTER_CENTER, "Save", FontId::new(12.0, egui::FontFamily::Name(crate::style::BOLD.into())), Color32::WHITE);
                                    if ok_resp.clicked() || (nr.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                                        rename_personal = Some((eid.clone(), draft.clone()));
                                    }
                                }
                            }
                            ui.add_space(6.0);
                        }

                        let mut section = |ui: &mut Ui, title: &str, icon_url: Option<String>, glyph: Option<&str>, sounds: Vec<&Sound>| {
                            let sounds: Vec<&Sound> = sounds.into_iter().filter(|s| matches(s)).collect();
                            if sounds.is_empty() {
                                return;
                            }
                            let (h, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                            let mut x = h.left() + 4.0;
                            if let Some(url) = icon_url {
                                let r = Rect::from_center_size(pos2(x + 9.0, h.center().y), vec2(18.0, 18.0));
                                egui::Image::new(url).rounding(5.0).paint_at(ui, r);
                                x += 24.0;
                            } else if let Some(g) = glyph {
                                ui.painter().text(pos2(x + 8.0, h.center().y), Align2::CENTER_CENTER, g, icon_font(14.0), t.text_muted);
                                x += 22.0;
                            }
                            let clip = ui.painter_at(h);
                            super::paint_text_emoji(ui, &clip, pos2(x, h.center().y), title, FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into())), t.text_muted);
                            let cols = 3;
                            let gap = 8.0;
                            let w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;
                            for chunk in sounds.chunks(cols) {
                                let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                                for (i, s) in chunk.iter().enumerate() {
                                    let r = Rect::from_min_size(pos2(row.left() + i as f32 * (w + gap), row.top()), vec2(w, 32.0));
                                    let native = usable(s);
                                    let ok = in_call && s.available;
                                    let resp = ui.interact(r, egui::Id::new(("sound", s.id.0, title)), Sense::click());
                                    let resp = if ok { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
                                    // Hover by position: the preview/save buttons on top would otherwise take the
                                    // tile's hover away, hide themselves, and let the click play the sound.
                                    let over = ui.rect_contains_pointer(r);
                                    let fill = if over && ok { overlay(0.24) } else { overlay(0.12) };
                                    ui.painter().rect_filled(r, 8.0, fill);
                                    let fg = if ok { t.header_primary } else { t.text_muted };
                                    let mut x = r.left() + 10.0;
                                    if let Some(e) = s.emoji_id {
                                        let er = Rect::from_center_size(pos2(x + 9.0, r.center().y), vec2(18.0, 18.0));
                                        egui::Image::new(format!("https://cdn.discordapp.com/emojis/{e}.webp?size=48")).paint_at(ui, er);
                                        x += 24.0;
                                    } else if let Some(e) = &s.emoji_name {
                                        let er = super::paint_text_emoji(ui, &ui.painter_at(r), pos2(x, r.center().y), e, FontId::proportional(15.0), fg);
                                        x = er.right() + 6.0;
                                    }
                                    let preview_w = if over { 46.0 } else { 0.0 };
                                    let clip = ui.painter_at(Rect::from_min_max(r.min, pos2(r.right() - 6.0 - preview_w, r.bottom())));
                                    super::paint_text_emoji(ui, &clip, pos2(x, r.center().y), &s.name, FontId::new(13.5, egui::FontFamily::Name(crate::style::BOLD.into())), fg);
                                    // Preview and "Save to Personal Soundboard" buttons on hover.
                                    let mut sub_clicked = false;
                                    if preview_w > 0.0 {
                                        let sr = Rect::from_center_size(pos2(r.right() - 36.0, r.center().y), vec2(20.0, 22.0));
                                        let sb = ui.interact(sr, egui::Id::new(("sound_save", s.id.0, title)), Sense::click());
                                        ui.painter().text(sr.center(), Align2::CENTER_CENTER, "\u{E734}", icon_font(12.5), if sb.hovered() { Color32::from_rgb(0xf0, 0xb2, 0x32) } else { t.interactive_normal });
                                        if sb.on_hover_text("Save to Personal Soundboard").clicked() {
                                            save_discord = Some((*s).clone());
                                            sub_clicked = true;
                                        }
                                        let pr = Rect::from_center_size(pos2(r.right() - 15.0, r.center().y), vec2(20.0, 22.0));
                                        let p = ui.interact(pr, egui::Id::new(("sound_preview", s.id.0, title)), Sense::click());
                                        ui.painter().text(pr.center(), Align2::CENTER_CENTER, icon::AUDIO, icon_font(13.0), if p.hovered() { t.header_primary } else { t.interactive_normal });
                                        if p.on_hover_text("Preview").clicked() {
                                            preview = Some((*s).clone());
                                            sub_clicked = true;
                                        }
                                    }
                                    let tip = if !in_call {
                                        format!("{} (join a voice call to play)", s.name)
                                    } else if native {
                                        s.name.clone()
                                    } else {
                                        format!("{} (plays into call audio)", s.name)
                                    };
                                    let resp = resp.on_hover_text(tip);
                                    if resp.clicked() && ok && !sub_clicked {
                                        if native {
                                            send_native = Some((*s).clone());
                                        } else {
                                            send_cross = Some((*s).clone());
                                        }
                                    }
                                }
                            }
                            ui.add_space(6.0);
                        };
                        if !frequent.is_empty() {
                            section(ui, "Frequently Used", None, Some("\u{E823}"), frequent.iter().map(|(_, s)| s).collect());
                        }
                        for (g, name, icon_url) in &guilds {
                            let list: Vec<&Sound> = self.soundboard.guild_sounds.get(g).map(|l| l.iter().collect()).unwrap_or_default();
                            section(ui, name, icon_url.clone(), None, list);
                        }
                        if !defaults.is_empty() {
                            section(ui, "Discord", None, Some(SOUNDBOARD), defaults.iter().collect());
                        }
                        if loading {
                            ui.add_space(20.0);
                            ui.vertical_centered(|ui| ui.label(egui::RichText::new("Loading sounds…").color(t.text_muted)));
                        }
                    });
                });
        });
        self.soundboard.search = search;
        self.soundboard.volume_open = volume_open;
        self.personal_soundboard.broadcast_to_call = broadcast_to_call;
        self.personal_soundboard.editing = editing;
        if (volume - self.voice_ui.prefs.soundboard_volume).abs() > f32::EPSILON || volume_done {
            self.voice_ui.prefs.soundboard_volume = volume;
            if volume_done {
                self.voice_ui.changed();
            }
        }
        if stop_all {
            self.audio.stop_effects();
        }
        if add_personal {
            self.pick_personal_sounds();
        }
        if let Some((id, vol)) = vol_personal {
            self.personal_soundboard.set_volume(&id, vol);
        }
        if let Some((id, new_name)) = rename_personal {
            self.personal_soundboard.rename(&id, new_name);
            self.personal_soundboard.editing = None;
        }
        if let Some(id) = delete_personal {
            self.personal_soundboard.remove(&id);
        }
        if let Some((id, bc)) = play_personal {
            self.play_personal_sound(&id, bc);
        }
        if let Some(s) = save_discord {
            self.save_discord_sound_to_personal(&s);
        }
        if let Some(s) = preview {
            self.play_sound(s.id, s.volume);
        }
        if let Some(s) = send_native {
            self.send_sound(&s);
        }
        if let Some(s) = send_cross {
            self.send_cross_server_sound(&s);
        }
        let rect = area.response.rect;
        let frame = ctx.cumulative_pass_nr();
        let outside = frame > opened && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p) && !anchor.contains(p)));
        if outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.soundboard.open = None;
        }
    }
}

/// The soundboard button's colour in the panels.
pub fn button_fill(open: bool, hovered: bool, t: &Theme) -> Color32 {
    if open || hovered {
        overlay(0.2)
    } else {
        t.bg_tertiary.gamma_multiply(0.6)
    }
}
