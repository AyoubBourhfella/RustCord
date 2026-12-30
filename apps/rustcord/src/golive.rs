//! Go Live: sharing your screen in a voice call, and watching other people's.
//!
//! Discord's flow (main gateway): op 18 STREAM_CREATE asks to stream, op 20
//! STREAM_WATCH asks to watch someone, op 19 STREAM_DELETE stops either. Discord
//! answers with STREAM_CREATE (the stream's `rtc_server_id` / `rtc_channel_id`)
//! and STREAM_SERVER_UPDATE (token, endpoint); with your call's voice session
//! those make a second voice connection that carries the video (the `voice`
//! crate's `start_stream` / `watch_stream`). STREAM_UPDATE lists viewers;
//! STREAM_DELETE ends it. Who is live comes from `self_stream` in voice states.

use crate::app::RustCord;
use crate::backend::Command;
use crate::style::{icon_font, overlay, Theme};
use discord::model::Id;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Frame, Margin, Order, Rect, RichText, Rounding, Sense, Stroke, Ui};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Segoe Fluent "screen" (share) and full-screen glyphs.
pub const SCREEN: &str = "\u{E7F4}";
pub const FULLSCREEN: &str = "\u{E740}";
pub const EXIT_FULLSCREEN: &str = "\u{E73F}";
/// Discord's LIVE red.
pub const LIVE_RED: Color32 = Color32::from_rgb(0xed, 0x42, 0x45);
/// How long Discord gets to set a stream up.
const SETUP_TIMEOUT: Duration = Duration::from_secs(25);
/// How many streams you can watch at once (each is its own video connection
/// and decoder, so RustCord keeps it to a few).
pub const MAX_WATCHING: usize = 4;

/// Stream generations (events of a stopped stream are ignored).
fn next_gen() -> u64 {
    static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// "guild:<guild>:<channel>:<user>", or "call:<channel>:<user>" in a DM call.
pub fn stream_key(guild: Option<Id>, channel: Id, user: Id) -> String {
    match guild {
        Some(g) => format!("guild:{g}:{channel}:{user}"),
        None => format!("call:{channel}:{user}"),
    }
}

/// Discord's STREAM_DELETE reasons, said the way the official app says them.
fn delete_reason(reason: Option<&str>) -> Option<&'static str> {
    Some(match reason? {
        "stream_full" => "The stream is full.",
        "unauthorized" => "You don't have permission to stream here.",
        "user_requested" => return None,
        "stream_ended" => "The stream ended.",
        "user_moved" | "user_disconnected" => return None,
        _ => "The stream ended.",
    })
}

/// The second voice connection's credentials, as they arrive.
#[derive(Default)]
struct Setup {
    /// (rtc_server_id, rtc_channel_id) from STREAM_CREATE.
    rtc: Option<(u64, u64)>,
    /// (token, endpoint) from STREAM_SERVER_UPDATE.
    server: Option<(String, String)>,
    started: bool,
}

/// Your own Go Live.
pub struct GoLive {
    pub key: String,
    pub channel: Id,
    pub source: voice::ScreenSource,
    pub quality: voice::StreamQuality,
    pub audio: bool,
    setup: Setup,
    pub gen: u64,
    pub connected: bool,
    pub handle: Option<Arc<voice::StreamHandle>>,
    pub viewers: Vec<Id>,
    requested_at: Instant,
    connected_at: Option<Instant>,
    retries: u8,
    retry_at: Option<Instant>,
    /// Your own picture on your tile.
    pub preview: Option<egui::TextureHandle>,
    preview_seq: u64,
}

/// Someone's stream you're watching.
pub struct Watching {
    pub key: String,
    pub streamer: Id,
    pub channel: Id,
    setup: Setup,
    pub gen: u64,
    pub connected: bool,
    pub handle: Option<Arc<voice::WatchHandle>>,
    requested_at: Instant,
    connected_at: Option<Instant>,
    retries: u8,
    pub frame: Option<egui::TextureHandle>,
    seq: u64,
    pub size: (u32, u32),
    pub volume: f32,
    pub fullscreen: bool,
    /// Who else is watching (STREAM_CREATE / STREAM_UPDATE `viewer_ids`).
    pub viewers: Vec<Id>,
}

/// Go Live bits of the UI that aren't a stream themselves.
#[derive(Default)]
pub struct GoLiveUi {
    /// The channel list's "Streaming Now" card: (streamer, voice channel,
    /// where, last frame the row or the card was hovered).
    pub card: Option<(Id, Id, egui::Pos2, u64)>,
    /// Stream preview pictures by stream key: (asked at, picture URL).
    pub previews: HashMap<String, (Instant, Option<String>)>,
    /// Watch this person once the call you're joining is up.
    pub pending_watch: Option<(Id, Id)>,
    /// The voice channel's text chat is open beside the call.
    pub chat_open: bool,
    /// The stream on the stage (clicked last), whose volume and full screen
    /// the call bar has; None: the first one.
    pub focused: Option<Id>,
    /// Discord's grid view: no stage, every tile the same size, the streams
    /// you watch playing in theirs.
    pub stream_grid: bool,
    /// Hide the participant tile strip while watching a stream on the stage.
    pub hide_strip: bool,
    /// Toggle the translucent Stream Info overlay card (off until clicked).
    pub show_info: bool,
}

/// What happened to one stream on the stage this frame.
#[derive(Default)]
struct StreamCell {
    double_clicked: bool,
    close: bool,
    menu_at: Option<egui::Pos2>,
    toggle_info: bool,
    toggle_strip: bool,
    toggle_grid: bool,
    toggle_fullscreen: bool,
    set_volume: Option<(f32, bool)>,
}

/// Rounded top or bottom gradient scrim for video HUD overlays.
fn paint_scrim(p: &egui::Painter, rect: Rect, r: f32, edge_alpha: u8, from_top: bool) {
    if edge_alpha == 0 || rect.height() <= 0.0 || rect.width() <= 0.0 {
        return;
    }
    let r = r.min(rect.width() / 2.0).min(rect.height());
    let at = |y: f32| {
        let t = ((y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        let k = if from_top { (1.0 - t).powf(1.35) } else { t.powf(1.35) };
        Color32::from_black_alpha((f32::from(edge_alpha) * k).round() as u8)
    };
    let mut mesh = egui::Mesh::default();
    let mid = rect.center();
    mesh.colored_vertex(mid, at(mid.y));
    const STEPS: usize = 6;
    let corners = if from_top {
        vec![
            pos2(rect.right(), rect.bottom()),
            pos2(rect.left(), rect.bottom()),
        ]
    } else {
        vec![
            pos2(rect.left(), rect.top()),
            pos2(rect.right(), rect.top()),
        ]
    };
    let rounded_corners = if from_top {
        [(pos2(rect.left() + r, rect.top() + r), 180.0_f32), (pos2(rect.right() - r, rect.top() + r), 270.0_f32)]
    } else {
        [(pos2(rect.right() - r, rect.bottom() - r), 0.0_f32), (pos2(rect.left() + r, rect.bottom() - r), 90.0_f32)]
    };
    for pt in corners {
        mesh.colored_vertex(pt, at(pt.y));
    }
    for (c, start) in rounded_corners {
        for i in 0..=STEPS {
            let a = (start + 90.0 * i as f32 / STEPS as f32).to_radians();
            let pt = pos2(c.x + r * a.cos(), c.y + r * a.sin());
            mesh.colored_vertex(pt, at(pt.y));
        }
    }
    let n = mesh.vertices.len() as u32;
    for i in 1..n - 1 {
        mesh.add_triangle(0, i, i + 1);
    }
    mesh.add_triangle(0, n - 1, 1);
    p.add(egui::Shape::mesh(mesh));
}

/// Draw a sleek Stream Info glass card at `anchor_top_right` or `anchor_top_left`.
#[allow(clippy::too_many_arguments)]
fn paint_stream_info_card(p: &egui::Painter, anchor: egui::Pos2, align_right: bool, stats: &voice::StreamStats, size: (u32, u32), alpha: f32) {
    let bold = |size: f32| FontId::new(size, egui::FontFamily::Name(crate::style::BOLD.into()));
    let rows = [
        ("Codec", if stats.codec.is_empty() { "H264".to_string() } else { stats.codec.to_string() }),
        ("Resolution", if stats.width > 0 { format!("{} × {}", stats.width, stats.height) } else { format!("{} × {}", size.0, size.1) }),
        ("Frame Rate", if stats.fps > 0.0 { format!("{:.0} fps", stats.fps) } else { "–".into() }),
    ];
    let mut extra: Vec<(&str, String)> = Vec::new();
    if stats.bitrate_kbps > 0 {
        extra.push(("Bitrate", format!("{:.1} Mbps", stats.bitrate_kbps as f32 / 1000.0)));
    }
    if !stats.engine.is_empty() {
        extra.push(("Decoder", stats.engine.to_string()));
    }
    let lines = 1 + rows.len() + extra.len();
    let w = 224.0;
    let h = 18.0 + 21.0 * lines as f32;
    let min = if align_right { pos2(anchor.x - w, anchor.y) } else { anchor };
    let card = Rect::from_min_size(min, vec2(w, h));
    p.rect_filled(card, 12.0, Color32::from_rgba_unmultiplied(18, 19, 24, (220.0 * alpha) as u8));
    p.rect_stroke(card, 12.0, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.12 * alpha)));
    p.text(card.min + vec2(12.0, 10.0), Align2::LEFT_TOP, "Stream Info", bold(13.0), Color32::WHITE.gamma_multiply(alpha));
    for (i, (k, v)) in rows.iter().map(|(k, v)| (*k, v.clone())).chain(extra.into_iter()).enumerate() {
        let y = card.top() + 12.0 + 21.0 * (i + 1) as f32;
        p.text(pos2(card.left() + 12.0, y), Align2::LEFT_TOP, k, FontId::proportional(12.5), Color32::WHITE.gamma_multiply(0.65 * alpha));
        p.text(pos2(card.right() - 12.0, y), Align2::RIGHT_TOP, v, bold(12.5), Color32::WHITE.gamma_multiply(alpha));
    }
}

/// Circular translucent icon button for video HUD overlays.
#[allow(clippy::too_many_arguments)]
fn hud_icon_button(ui: &mut Ui, p: &egui::Painter, rect: Rect, id: egui::Id, glyph: &str, size: f32, active: bool, danger: bool, alpha: f32, tip: &str) -> egui::Response {
    let r = ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    let bg = if danger && r.hovered() {
        LIVE_RED.gamma_multiply(alpha)
    } else if active {
        Color32::from_rgb(0x58, 0x65, 0xf2).gamma_multiply(0.85 * alpha)
    } else if r.hovered() {
        Color32::WHITE.gamma_multiply(0.18 * alpha)
    } else {
        Color32::from_black_alpha((95.0 * alpha) as u8)
    };
    p.circle_filled(rect.center(), rect.width() / 2.0, bg);
    p.text(rect.center(), Align2::CENTER_CENTER, glyph, icon_font(size), Color32::WHITE.gamma_multiply(if r.hovered() || active { alpha } else { 0.9 * alpha }));
    r.on_hover_text(tip)
}

/// The "Screen Share" picker: monitors and windows with thumbnails, quality, audio.
pub struct SharePicker {
    sources: Option<Result<Vec<voice::ScreenSource>, String>>,
    rx: std::sync::mpsc::Receiver<PickerMsg>,
    thumbs: HashMap<String, egui::TextureHandle>,
    windows_tab: bool,
    selected: Option<String>,
    quality: voice::StreamQuality,
    audio: bool,
    editing: bool,
    opened: u64,
}

enum PickerMsg {
    Sources(Result<Vec<voice::ScreenSource>, String>),
    Thumb(String, voice::VideoFrame),
}

/// Copy a frame into a texture (a video frame is opaque, so straight RGBA is
/// already "premultiplied").
pub(crate) fn upload(ctx: &egui::Context, slot: &mut Option<egui::TextureHandle>, name: &str, f: &voice::VideoFrame) {
    let (w, h) = (f.width as usize, f.height as usize);
    if w == 0 || h == 0 || f.rgba.len() < w * h * 4 {
        return;
    }
    // Opaque RGBA bytes are already Color32's layout: one memcpy, not a
    // per-pixel conversion (a 1440p frame is 14.7 MB, many times a second).
    let pixels: Vec<Color32> = bytemuck::cast_slice::<u8, Color32>(&f.rgba[..w * h * 4]).to_vec();
    let img = egui::ColorImage { size: [w, h], pixels };
    match slot {
        Some(t) => t.set(img, egui::TextureOptions::LINEAR),
        None => *slot = Some(ctx.load_texture(name, img, egui::TextureOptions::LINEAR)),
    }
}

/// `inner` fitted into `outer` keeping its aspect ratio, centred.
fn fit(outer: Rect, w: f32, h: f32) -> Rect {
    let scale = (outer.width() / w.max(1.0)).min(outer.height() / h.max(1.0));
    Rect::from_center_size(outer.center(), vec2(w * scale, h * scale))
}

/// Discord's red "LIVE" pill; returns its width.
pub fn paint_live(p: &egui::Painter, left_center: egui::Pos2, size: f32) -> f32 {
    let font = FontId::new(size, egui::FontFamily::Name(crate::style::BOLD.into()));
    let g = p.layout_no_wrap("LIVE".into(), font, Color32::WHITE);
    let r = Rect::from_min_size(pos2(left_center.x, left_center.y - g.size().y / 2.0 - 2.0), g.size() + vec2(10.0, 4.0));
    p.rect_filled(r, 4.0, LIVE_RED);
    p.galley(r.min + vec2(5.0, 2.0), g, Color32::WHITE);
    r.width()
}

impl RustCord {
    // ---- your stream ------------------------------------------------------------

    /// The call you're in can be shared from (connected, not already live).
    pub fn can_go_live(&self) -> bool {
        self.voice.as_ref().is_some_and(|v| v.connected) && self.go_live.is_none()
    }

    pub fn open_share_picker(&mut self) {
        if !self.voice.as_ref().is_some_and(|v| v.connected) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        // Listing windows and grabbing a still of each takes a moment: off the UI thread.
        let _ = std::thread::Builder::new().name("rustcord-share-sources".into()).spawn(move || {
            let sources = voice::screen_sources();
            let list = sources.clone().unwrap_or_default();
            let _ = tx.send(PickerMsg::Sources(sources));
            ctx.request_repaint();
            for s in list {
                if let Some(f) = voice::screen_thumbnail(&s, 320) {
                    if tx.send(PickerMsg::Thumb(s.id.clone(), f)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
        });
        let (editing, windows_tab, selected, quality, audio) = if let Some(g) = &self.go_live {
            (true, g.source.is_window, Some(g.source.id.clone()), g.quality, g.audio)
        } else {
            // Discord's defaults: 1080p60 with Nitro, 720p30 without.
            let q = if self.store.me.as_ref().and_then(|u| u.premium_type).is_some_and(|p| p > 0) {
                voice::StreamQuality { max_height: 1080, fps: 60 }
            } else {
                voice::StreamQuality { max_height: 720, fps: 30 }
            };
            (false, false, None, q, true)
        };
        self.share_picker = Some(SharePicker {
            sources: None,
            rx,
            thumbs: HashMap::new(),
            windows_tab,
            selected,
            quality,
            audio,
            editing,
            opened: self.ctx.cumulative_pass_nr(),
        });
    }

    /// Change the active Go Live source, resolution, FPS, or shared audio without stopping the stream.
    pub fn update_go_live(&mut self, source: voice::ScreenSource, quality: voice::StreamQuality, audio: bool) {
        let Some(g) = self.go_live.as_mut() else {
            self.start_go_live(source, quality, audio);
            return;
        };
        if let Some(h) = g.handle.as_ref() {
            if let Err(e) = h.reconfigure(source.clone(), quality, audio) {
                self.toast(format!("Couldn't switch stream source: {e}"), true);
                return;
            }
        }
        g.source = source;
        g.quality = quality;
        g.audio = audio;
        g.preview = None;
        g.preview_seq = 0;
        self.toast("Updated live stream!", false);
    }

    /// Op 18: ask Discord for a stream in the call you're in.
    fn start_go_live(&mut self, source: voice::ScreenSource, quality: voice::StreamQuality, audio: bool) {
        let Some(me) = self.store.me_id() else { return };
        let Some((guild, channel)) = self.voice.as_ref().filter(|v| v.connected).map(|v| (v.guild, v.channel)) else {
            self.toast("Join a voice channel to stream.", true);
            return;
        };
        let key = stream_key(guild, channel, me);
        log::info!("go live: requesting {key}");
        self.backend.send(Command::StreamCreate { guild, channel });
        self.go_live = Some(GoLive {
            key,
            channel,
            source,
            quality,
            audio,
            setup: Setup::default(),
            gen: next_gen(),
            connected: false,
            handle: None,
            viewers: Vec::new(),
            requested_at: Instant::now(),
            connected_at: None,
            retries: 0,
            retry_at: None,
            preview: None,
            preview_seq: 0,
        });
    }

    pub fn stop_go_live(&mut self) {
        let Some(g) = self.go_live.take() else { return };
        log::info!("go live: stopping {}", g.key);
        if let Some(h) = &g.handle {
            h.stop();
        }
        self.backend.send(Command::StreamDelete(g.key));
        self.voice_cue(crate::audio::Cue::StreamEnded);
    }

    // ---- watching ---------------------------------------------------------------

    /// The stream that gets the big stage, the call bar's volume and full screen:
    /// the one picked last (or the first one, once that ends).
    pub fn focused_watch(&self) -> Option<&Watching> {
        let focused = self.golive_ui.focused;
        self.watching.iter().find(|w| Some(w.streamer) == focused).or(self.watching.first())
    }

    /// Op 20: watch `streamer`'s stream in the call you're in. Discord's rule:
    /// with two or more others live in the call it plays beside the streams
    /// already open (up to `MAX_WATCHING`) and the view stays as it is;
    /// otherwise it takes their place, on the stage. Already watching it:
    /// put it on the stage.
    pub fn watch_stream(&mut self, streamer: Id) {
        let Some((guild, channel)) = self.voice.as_ref().filter(|v| v.connected).map(|v| (v.guild, v.channel)) else {
            self.toast("Join the voice channel to watch.", true);
            return;
        };
        if self.watching.iter().any(|w| w.streamer == streamer) {
            self.focus_stream(Some(streamer));
            return;
        }
        let me = self.store.me_id();
        let live = self.store.voice.get(&channel).map_or(0, |users| {
            users.iter().filter(|u| Some(**u) != me && self.store.voice_flags.get(*u).is_some_and(|f| f.streaming)).count()
        });
        let multiple = live >= 2;
        // Streams of a call you've left go first; one stream replaces another.
        let stop: Vec<Id> = self.watching.iter().filter(|w| !multiple || w.channel != channel).map(|w| w.streamer).collect();
        for s in stop {
            self.stop_watch(s);
        }
        if self.watching.len() >= MAX_WATCHING {
            self.toast(format!("You can watch up to {MAX_WATCHING} streams at once. Stop one first."), true);
            return;
        }
        let key = stream_key(guild, channel, streamer);
        log::info!("watch: requesting {key}");
        self.backend.send(Command::StreamWatch(key.clone()));
        self.watching.push(Watching {
            key,
            streamer,
            channel,
            setup: Setup::default(),
            gen: next_gen(),
            connected: false,
            handle: None,
            requested_at: Instant::now(),
            connected_at: None,
            retries: 0,
            frame: None,
            seq: 0,
            size: (16, 9),
            volume: self.voice_ui.prefs.stream_volumes.get(&streamer.0).map_or(1.0, |v| v / 100.0),
            fullscreen: false,
            viewers: Vec::new(),
        });
        if !multiple {
            self.focus_stream(Some(streamer));
        } else if self.watching.len() == 1 {
            // The first of several: it plays in its tile, in the grid.
            self.focus_stream(None);
        }
    }

    /// Takes watch `i` off the list and closes its connection (without telling Discord).
    fn drop_watch(&mut self, i: usize) -> Watching {
        let w = self.watching.remove(i);
        if let Some(h) = &w.handle {
            h.stop();
        }
        if w.fullscreen {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.golive_ui.focused == Some(w.streamer) {
            self.golive_ui.focused = None;
        }
        w
    }

    /// Stop watching `streamer`'s stream; the others keep going.
    pub fn stop_watch(&mut self, streamer: Id) {
        let Some(i) = self.watching.iter().position(|w| w.streamer == streamer) else { return };
        let w = self.drop_watch(i);
        log::info!("watch: stopping {}", w.key);
        self.backend.send(Command::StreamDelete(w.key));
    }

    /// Stop watching every stream.
    pub fn stop_watching(&mut self) {
        let all: Vec<Id> = self.watching.iter().map(|w| w.streamer).collect();
        for s in all {
            self.stop_watch(s);
        }
    }

    /// Leaving or losing the call ends them all.
    pub fn end_streams(&mut self) {
        self.stop_go_live();
        self.stop_watching();
        self.share_picker = None;
    }

    // ---- gateway ------------------------------------------------------------------

    /// STREAM_CREATE / STREAM_SERVER_UPDATE / STREAM_UPDATE / STREAM_DELETE.
    pub fn stream_dispatch(&mut self, name: &str, d: &Value) {
        let Some(key) = d["stream_key"].as_str() else { return };
        let mine = self.go_live.as_ref().is_some_and(|g| g.key == key);
        let watched = self.watching.iter().position(|w| w.key == key);
        if !mine && watched.is_none() {
            return;
        }
        match name {
            "STREAM_CREATE" => {
                let id = |k: &str| d[k].as_str().and_then(|s| s.parse::<u64>().ok());
                let Some(server) = id("rtc_server_id") else { return };
                let rtc = (server, id("rtc_channel_id").unwrap_or(server));
                if mine {
                    if let Some(g) = self.go_live.as_mut() {
                        g.setup.rtc = Some(rtc);
                        g.viewers = ids(&d["viewer_ids"]);
                    }
                    // Unpause it (the official app does this right after creating).
                    self.backend.send(Command::StreamSetPaused { key: key.to_string(), paused: false });
                } else if let Some(i) = watched {
                    let w = &mut self.watching[i];
                    w.setup.rtc = Some(rtc);
                    w.viewers = ids(&d["viewer_ids"]);
                }
            }
            "STREAM_SERVER_UPDATE" => {
                // A null endpoint means "wait for the next one".
                let (Some(token), Some(endpoint)) = (d["token"].as_str(), d["endpoint"].as_str()) else { return };
                let server = Some((token.to_string(), endpoint.to_string()));
                if mine {
                    if let Some(g) = self.go_live.as_mut() {
                        g.setup.server = server;
                        g.setup.started = false;
                    }
                } else if let Some(i) = watched {
                    let w = &mut self.watching[i];
                    w.setup.server = server;
                    w.setup.started = false;
                }
            }
            "STREAM_UPDATE" => {
                // Discord's "viewer joined / left" sounds, for streams of up to 25 viewers.
                let mut change = None;
                let mut note = |before: usize, after: usize| {
                    if before != after && before.max(after) <= 25 {
                        change = Some(after > before);
                    }
                };
                if let Some(g) = self.go_live.as_mut().filter(|_| mine) {
                    let before = g.viewers.len();
                    g.viewers = ids(&d["viewer_ids"]);
                    if g.connected {
                        note(before, g.viewers.len());
                    }
                }
                if let Some(i) = watched {
                    let w = &mut self.watching[i];
                    let before = w.viewers.len();
                    w.viewers = ids(&d["viewer_ids"]);
                    if w.connected {
                        note(before, w.viewers.len());
                    }
                }
                if let Some(joined) = change {
                    self.voice_cue(if joined { crate::audio::Cue::StreamUserJoined } else { crate::audio::Cue::StreamUserLeft });
                }
            }
            "STREAM_DELETE" => {
                let why = delete_reason(d["reason"].as_str());
                if mine {
                    if let Some(g) = self.go_live.take() {
                        if let Some(h) = &g.handle {
                            h.stop();
                        }
                    }
                    if let Some(w) = why {
                        self.toast(format!("Your stream ended: {w}"), true);
                    }
                } else if let Some(i) = watched {
                    self.drop_watch(i);
                    self.toast(why.unwrap_or("The stream ended."), false);
                }
                return;
            }
            _ => return,
        }
        self.maybe_connect_streams();
    }

    /// Both halves of a stream's credentials are in: open its connection.
    fn maybe_connect_streams(&mut self) {
        let Some(user) = self.store.me_id() else { return };
        let Some(session_id) = self.voice.as_ref().and_then(|v| v.session_id.clone()) else { return };
        let cfg = |s: &Setup| -> Option<voice::StreamConfig> {
            let (rtc_server_id, rtc_channel_id) = s.rtc?;
            let (token, endpoint) = s.server.clone()?;
            Some(voice::StreamConfig { user_id: user.0, session_id: session_id.clone(), token, endpoint, rtc_server_id, rtc_channel_id })
        };
        if let Some(g) = self.go_live.as_mut().filter(|g| !g.setup.started) {
            if let Some(c) = cfg(&g.setup) {
                g.setup.started = true;
                g.gen = next_gen();
                if let Some(h) = g.handle.take() {
                    h.stop();
                }
                log::info!("go live: connecting (stream {})", g.gen);
                self.backend.send(Command::GoLiveConnect { gen: g.gen, cfg: c, source: g.source.clone(), quality: g.quality, audio: g.audio });
            }
        }
        for w in self.watching.iter_mut().filter(|w| !w.setup.started) {
            if let Some(c) = cfg(&w.setup) {
                w.setup.started = true;
                w.gen = next_gen();
                if let Some(h) = w.handle.take() {
                    h.stop();
                }
                log::info!("watch: connecting (stream {})", w.gen);
                self.backend.send(Command::WatchConnect { gen: w.gen, cfg: c });
            }
        }
    }

    /// The backend started a stream connection: keep its handle.
    pub fn on_stream_handle(&mut self, gen: u64, own: Option<Arc<voice::StreamHandle>>, watch: Option<Arc<voice::WatchHandle>>) {
        match (own, watch) {
            (Some(h), _) => match self.go_live.as_mut().filter(|g| g.gen == gen) {
                Some(g) => g.handle = Some(h),
                None => h.stop(),
            },
            (_, Some(h)) => match self.watching.iter_mut().find(|w| w.gen == gen) {
                Some(w) => {
                    h.set_volume(w.volume);
                    w.handle = Some(h);
                }
                None => h.stop(),
            },
            _ => {}
        }
    }

    pub fn on_stream_event(&mut self, gen: u64, e: voice::StreamEvent) {
        let mine = self.go_live.as_ref().is_some_and(|g| g.gen == gen);
        let watched = self.watching.iter().find(|w| w.gen == gen).map(|w| w.streamer);
        match e {
            voice::StreamEvent::Connected => {
                let mut started_first = false;
                if let Some(g) = self.go_live.as_mut().filter(|_| mine) {
                    log::info!("go live: live (stream {gen})");
                    started_first = g.connected_at.is_none();
                    g.connected = true;
                    g.connected_at = Some(Instant::now());
                }
                if started_first {
                    self.voice_cue(crate::audio::Cue::StreamStarted);
                }
                if let Some(w) = self.watching.iter_mut().find(|w| w.gen == gen) {
                    log::info!("watch: connected (stream {gen})");
                    w.connected = true;
                    w.connected_at = Some(Instant::now());
                }
            }
            voice::StreamEvent::Ping(_) => {}
            voice::StreamEvent::Disconnected { reason } => {
                log::info!("stream {gen} ended: {reason:?}");
                let Some(r) = reason else { return };
                if mine {
                    let voice_ok = self.voice.as_ref().is_some_and(|v| v.connected);
                    let can_retry = voice_ok && !is_fatal_capture_error(&r) && self.go_live.as_ref().is_some_and(|g| g.retries < 3);
                    if can_retry {
                        let key = if let Some(g) = self.go_live.as_mut() {
                            g.retries += 1;
                            if let Some(h) = g.handle.take() {
                                h.stop();
                            }
                            g.connected = false;
                            g.connected_at = None;
                            g.setup = Setup::default();
                            g.retry_at = Some(Instant::now() + Duration::from_millis(1500));
                            log::warn!("go live: scheduling auto-reconnect attempt {} after: {r}", g.retries);
                            g.key.clone()
                        } else {
                            return;
                        };
                        self.backend.send(Command::StreamDelete(key));
                        self.toast("Stream connection dropped — reconnecting…", false);
                    } else {
                        self.stop_go_live();
                        self.toast(format!("Your stream stopped: {r}"), true);
                    }
                } else if let Some(streamer) = watched {
                    let still_live = self.store.voice_flags.get(&streamer).is_some_and(|f| f.streaming);
                    let voice_ok = self.voice.as_ref().is_some_and(|v| v.connected);
                    let can_retry = voice_ok && still_live && !is_fatal_capture_error(&r) && self.watching.iter().find(|w| w.streamer == streamer).is_some_and(|w| w.retries < 2);
                    if can_retry {
                        if let Some(w) = self.watching.iter_mut().find(|w| w.streamer == streamer) {
                            w.retries += 1;
                            if let Some(h) = w.handle.take() {
                                h.stop();
                            }
                            w.connected = false;
                            w.connected_at = None;
                            w.setup = Setup::default();
                            w.requested_at = Instant::now();
                            let key = w.key.clone();
                            log::warn!("watch: reconnecting to {} (attempt {}) after: {r}", streamer, w.retries);
                            self.backend.send(Command::StreamDelete(key.clone()));
                            self.backend.send(Command::StreamWatch(key));
                        }
                    } else {
                        self.stop_watch(streamer);
                        self.toast(format!("Stopped watching: {r}"), true);
                    }
                }
            }
        }
    }

    /// Setup timeouts and new video frames; cheap, every frame.
    pub fn streams_tick(&mut self) {
        let now = Instant::now();
        // Reset retry budget after a stream has stayed healthy for 60 s.
        if let Some(g) = self.go_live.as_mut() {
            if g.connected && g.retries > 0 && g.connected_at.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(60)) {
                g.retries = 0;
            }
            if g.retry_at.is_some_and(|at| now >= at) {
                g.retry_at = None;
                g.requested_at = now;
                g.gen = next_gen();
                if let Some((guild, channel)) = self.voice.as_ref().filter(|v| v.connected).map(|v| (v.guild, v.channel)) {
                    log::info!("go live: re-requesting stream {} (attempt {})", g.key, g.retries);
                    self.backend.send(Command::StreamCreate { guild, channel });
                } else {
                    self.stop_go_live();
                }
            }
        }
        for w in self.watching.iter_mut() {
            if w.connected && w.retries > 0 && w.connected_at.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(60)) {
                w.retries = 0;
            }
        }
        if self.go_live.as_ref().is_some_and(|g| !g.connected && g.retry_at.is_none() && now >= g.requested_at + SETUP_TIMEOUT) {
            self.stop_go_live();
            self.toast("Discord didn't set up the stream in time. Try again.", true);
        }
        let late: Vec<Id> = self.watching.iter().filter(|w| !w.connected && now >= w.requested_at + SETUP_TIMEOUT).map(|w| w.streamer).collect();
        if !late.is_empty() {
            for s in late {
                self.stop_watch(s);
            }
            self.toast("Couldn't connect to the stream. Try again.", true);
        }
        // The call went away: so do its streams.
        if self.voice.is_none() && (self.go_live.is_some() || !self.watching.is_empty()) {
            self.end_streams();
        }
        // "Watch Stream" from the channel list joined the call first: now watch.
        if let Some((streamer, channel)) = self.golive_ui.pending_watch {
            match self.voice.as_ref() {
                Some(v) if v.channel == channel && v.connected => {
                    self.golive_ui.pending_watch = None;
                    self.watch_stream(streamer);
                }
                Some(v) if v.channel == channel => self.ctx.request_repaint_after(Duration::from_millis(250)),
                _ => self.golive_ui.pending_watch = None,
            }
        }
        if self.go_live.is_some() || !self.watching.is_empty() {
            let hidden = self.window_hidden || self.ctx.input(|i| i.viewport().minimized == Some(true));
            if !hidden {
                self.ctx.request_repaint_after(Duration::from_millis(500));
            } else if self.go_live.as_ref().is_some_and(|g| g.retry_at.is_some() || !g.connected) || self.watching.iter().any(|w| !w.connected) {
                self.ctx.request_repaint_after(Duration::from_millis(500));
            }
            // Every 10 s: what's flowing (for diagnosing quality reports).
            static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
            let due = LAST.lock().map(|mut l| {
                let due = l.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
                if due {
                    *l = Some(Instant::now());
                }
                due
            });
            if due.unwrap_or(false) {
                let fmt = |s: &voice::StreamStats| {
                    format!("{} {}x{} {:.0}fps {}kbps via {} (dropped {}, keyframe requests {})", s.codec, s.width, s.height, s.fps, s.bitrate_kbps, s.engine, s.dropped, s.keyframe_requests)
                };
                for w in &self.watching {
                    if let Some(h) = &w.handle {
                        log::info!("watch stats ({}): {}", w.streamer, fmt(&h.stats()));
                    }
                }
                if let Some(h) = self.go_live.as_ref().and_then(|g| g.handle.as_ref()) {
                    log::info!("go live stats: {}", fmt(&h.stats()));
                }
            }
        }
    }

    /// Fresh pixels for the textures that are on screen.
    fn refresh_frames(&mut self, ctx: &egui::Context) {
        if self.window_hidden || ctx.input(|i| i.viewport().minimized == Some(true)) {
            return;
        }
        for w in self.watching.iter_mut() {
            if let Some(f) = w.handle.as_ref().and_then(|h| h.latest_frame()).filter(|f| f.seq != w.seq) {
                w.seq = f.seq;
                w.size = (f.width, f.height);
                upload(ctx, &mut w.frame, &format!("go-live-watch-{}", w.streamer), &f);
            }
        }
        if let Some(g) = self.go_live.as_mut() {
            if let Some(f) = g.handle.as_ref().and_then(|h| h.preview()).filter(|f| f.seq != g.preview_seq) {
                g.preview_seq = f.seq;
                upload(ctx, &mut g.preview, "go-live-preview", &f);
            }
        }
    }

    // ---- UI ---------------------------------------------------------------------------

    /// Your picture on your own tile while you're live (else None).
    pub fn own_stream_texture(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
        self.refresh_frames(ctx);
        self.go_live.as_ref().and_then(|g| g.preview.clone())
    }

    /// "1440p 60FPS" for a stream's stats (what Discord's badge says).
    pub fn quality_label(stats: &voice::StreamStats) -> Option<String> {
        if stats.height == 0 {
            return None;
        }
        let p = quality_tier(stats.width, stats.height);
        let fps = quality_fps(stats.fps);
        Some(if fps > 0 { format!("{p}p {fps}FPS") } else { format!("{p}p") })
    }

    /// The focused stream's stats (zeros until it's up).
    pub fn watching_stats(&self) -> voice::StreamStats {
        self.focused_watch().and_then(|w| w.handle.as_ref()).map(|h| h.stats()).unwrap_or_default()
    }

    /// Put a stream you watch on the stage (clicking its tile, as in Discord),
    /// or `None`: Discord's grid view.
    pub fn focus_stream(&mut self, streamer: Option<Id>) {
        self.golive_ui.stream_grid = streamer.is_none();
        if streamer.is_some() {
            self.golive_ui.focused = streamer;
        }
    }

    /// The stream on the stage, above a strip of the call's tiles, where the
    /// other streams you watch play in their tiles (see `call_tiles`). In the
    /// grid view there is no stage. Hovering shows smooth auto-fading controls;
    /// double-click for full screen. Returns the rect left for the tiles
    /// (`Rect::NOTHING` when the strip is hidden).
    pub fn watching_stage(&mut self, ui: &mut Ui, t: &Theme, area: Rect) -> Rect {
        let ctx = ui.ctx().clone();
        self.refresh_frames(&ctx);
        if self.golive_ui.stream_grid {
            return area;
        }
        let Some(focused) = self.focused_watch().map(|w| w.streamer) else { return area };
        let (stage, rest) = if self.golive_ui.hide_strip {
            (area, Rect::NOTHING)
        } else {
            let strip = 114.0_f32.min(area.height() * 0.23);
            (
                Rect::from_min_max(area.min, pos2(area.right(), area.bottom() - strip - 10.0)),
                Rect::from_min_max(pos2(area.left(), area.bottom() - strip), area.max),
            )
        };
        let cell = self.paint_stream(ui, t, stage, focused, self.watching.len() > 1);
        if cell.double_clicked {
            self.toggle_watch_fullscreen(focused);
        }
        if cell.toggle_fullscreen {
            self.toggle_watch_fullscreen(focused);
        }
        if cell.toggle_info {
            self.golive_ui.show_info = !self.golive_ui.show_info;
        }
        if cell.toggle_strip {
            self.golive_ui.hide_strip = !self.golive_ui.hide_strip;
        }
        if cell.toggle_grid {
            self.focus_stream(None);
        }
        if let Some((v, save)) = cell.set_volume {
            self.set_watch_volume(focused, v, save);
        }
        if cell.close {
            self.stop_watch(focused);
        }
        if let Some(at) = cell.menu_at {
            self.toggle_voice_menu(crate::ui::voice_menu::VoiceMenuKind::Stream(focused), Rect::from_min_size(at, vec2(1.0, 1.0)));
        }
        rest
    }

    /// One watched stream in `rect`: modern matte canvas, preview + pulsing avatar
    /// while connecting, smooth auto-fading gradient scrims and floating glass HUD
    /// on hover, and toggleable Stream Info card.
    fn paint_stream(&mut self, ui: &mut Ui, t: &Theme, rect: Rect, streamer: Id, _several: bool) -> StreamCell {
        let ctx = ui.ctx().clone();
        let mut out = StreamCell::default();
        let Some((connected, size, tex, channel, key, volume, fullscreen, stats)) = self
            .watching
            .iter()
            .find(|w| w.streamer == streamer)
            .map(|w| {
                (
                    w.connected,
                    w.size,
                    w.frame.clone(),
                    w.channel,
                    w.key.clone(),
                    w.volume,
                    w.fullscreen,
                    w.handle.as_ref().map(|h| h.stats()).unwrap_or_default(),
                )
            })
        else {
            return out;
        };
        let preview = if tex.is_none() { self.stream_preview(&key) } else { None };
        let gid = self.store.channels.get(&channel).and_then(|c| c.guild_id);
        let user = self.store.users.get(&streamer).cloned();
        let name = self
            .store
            .nick_in(gid, Some(channel), streamer)
            .or_else(|| user.as_ref().map(|u| u.display_name().to_string()))
            .unwrap_or_else(|| "Stream".into());
        let resp = ui.interact(rect, egui::Id::new(("watch_video", streamer.0)), Sense::click());
        let hovered = ui.rect_contains_pointer(rect);
        let show_info = self.golive_ui.show_info;
        let hide_strip = self.golive_ui.hide_strip;
        let hud = if crate::ui::REDUCED_MOTION.load(std::sync::atomic::Ordering::Relaxed) {
            f32::from(u8::from(hovered))
        } else {
            ctx.animate_bool_with_time(egui::Id::new(("stream_hud", streamer.0)), hovered, 0.16)
        };
        let radius = 16.0;
        let p = ui.painter_at(rect.expand(3.0));
        let canvas = Color32::from_rgb(13, 14, 18);
        p.rect_filled(rect, radius, canvas);
        let video = fit(rect, size.0 as f32, size.1 as f32);
        let small = rect.width() < 360.0 || rect.height() < 200.0;
        let bold = |size: f32| FontId::new(size, egui::FontFamily::Name(crate::style::BOLD.into()));
        match &tex {
            Some(tex) => {
                egui::Image::new((tex.id(), video.size())).rounding(Rounding::same(if video.size() == rect.size() { radius } else { 10.0 })).paint_at(ui, video);
            }
            None => {
                if let Some(url) = &preview {
                    crate::ui::paint_cover(ui, rect, url, Rounding::same(radius));
                    p.rect_filled(rect, radius, Color32::from_rgba_unmultiplied(13, 14, 18, 175));
                }
                let av = Rect::from_center_size(rect.center() - vec2(0.0, 22.0), vec2(64.0, 64.0));
                if !crate::ui::REDUCED_MOTION.load(std::sync::atomic::Ordering::Relaxed) {
                    let phase = (ui.input(|i| i.time) / 1.8).fract() as f32;
                    p.circle_stroke(av.center(), 34.0 + 18.0 * phase, Stroke::new(2.0_f32, t.accent.gamma_multiply(0.55 * (1.0 - phase))));
                    ctx.request_repaint_after(Duration::from_millis(33));
                } else {
                    p.circle_stroke(av.center(), 36.0, Stroke::new(2.0_f32, t.accent.gamma_multiply(0.45)));
                }
                crate::ui::paint_avatar(ui, av, user.as_ref().map(|u| u.avatar_or_default(128)), &name);
                p.text(av.center() + vec2(0.0, 52.0), Align2::CENTER_CENTER, format!("{name}'s Stream"), bold(if small { 13.5 } else { 16.0 }), Color32::WHITE);
                let sub = if connected { "Waiting for video…" } else { "Connecting to stream…" };
                p.text(av.center() + vec2(0.0, 74.0), Align2::CENTER_CENTER, sub, FontId::proportional(if small { 12.0 } else { 13.5 }), Color32::WHITE.gamma_multiply(0.65));
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
        p.rect_stroke(rect, radius, Stroke::new(1.0_f32, crate::style::rgba(255, 255, 255, 16)));

        // Smooth top & bottom gradient scrims + floating glass controls on hover.
        if hud > 0.01 && !small {
            let top_h = 68.0_f32.min(rect.height() * 0.3);
            let bot_h = 78.0_f32.min(rect.height() * 0.34);
            paint_scrim(&p, Rect::from_min_size(rect.min, vec2(rect.width(), top_h)), radius, (175.0 * hud) as u8, true);
            paint_scrim(&p, Rect::from_min_size(pos2(rect.left(), rect.bottom() - bot_h), vec2(rect.width(), bot_h)), radius, (185.0 * hud) as u8, false);

            // Top-left: avatar, name, LIVE pill, quality badge.
            let cy = rect.top() + 28.0;
            let mut x = rect.left() + 16.0;
            let av = Rect::from_center_size(pos2(x + 12.0, cy), vec2(24.0, 24.0));
            crate::ui::paint_avatar(ui, av, user.as_ref().map(|u| u.avatar_or_default(48)), &name);
            x = av.right() + 8.0;
            let ng = p.layout_no_wrap(name.clone(), bold(13.5), Color32::WHITE.gamma_multiply(hud));
            p.galley(pos2(x, cy - ng.size().y / 2.0), ng.clone(), Color32::WHITE.gamma_multiply(hud));
            x += ng.size().x + 10.0;
            let pg = p.layout_no_wrap("LIVE".into(), bold(10.5), Color32::WHITE.gamma_multiply(hud));
            let live_r = Rect::from_min_size(pos2(x, cy - 9.5), vec2(pg.size().x + 12.0, 19.0));
            p.rect_filled(live_r, 9.5, LIVE_RED.gamma_multiply(hud));
            p.galley(live_r.center() - pg.size() / 2.0, pg, Color32::WHITE.gamma_multiply(hud));
            x = live_r.right() + 6.0;
            if let Some(q) = RustCord::quality_label(&stats) {
                let qg = p.layout_no_wrap(q, bold(10.5), Color32::WHITE.gamma_multiply(hud));
                let qr = Rect::from_min_size(pos2(x, cy - 9.5), vec2(qg.size().x + 14.0, 19.0));
                p.rect_filled(qr, 9.5, Color32::from_rgba_unmultiplied(18, 19, 24, (190.0 * hud) as u8));
                p.rect_stroke(qr, 9.5, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.14 * hud)));
                p.galley(qr.center() - qg.size() / 2.0, qg, Color32::WHITE.gamma_multiply(hud));
            }

            // Top-right: Stream Info, Hide/Show Strip, Stop Watching.
            let mut rx = rect.right() - 14.0;
            let close_r = Rect::from_center_size(pos2(rx - 15.0, cy), vec2(30.0, 30.0));
            out.close |= hud_icon_button(ui, &p, close_r, egui::Id::new(("watch_close", streamer.0)), crate::style::icon::CLOSE, 12.0, false, true, hud, "Stop Watching").clicked();
            rx = close_r.left() - 6.0;
            if !self.golive_ui.stream_grid {
                let strip_r = Rect::from_center_size(pos2(rx - 15.0, cy), vec2(30.0, 30.0));
                let strip_tip = if hide_strip { "Show Participants" } else { "Hide Participants" };
                out.toggle_strip |= hud_icon_button(ui, &p, strip_r, egui::Id::new(("watch_strip", streamer.0)), crate::style::icon::PEOPLE, 14.0, hide_strip, false, hud, strip_tip).clicked();
                rx = strip_r.left() - 6.0;
            }
            let info_r = Rect::from_center_size(pos2(rx - 15.0, cy), vec2(30.0, 30.0));
            out.toggle_info |= hud_icon_button(ui, &p, info_r, egui::Id::new(("watch_info", streamer.0)), crate::style::icon::CIRCLE_INFO, 15.0, show_info, false, hud, "Stream Info").clicked();

            // Bottom floating glass control pill.
            let pill_w = 342.0_f32.min(rect.width() - 32.0);
            let pill_h = 44.0;
            let pill = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - 32.0), vec2(pill_w, pill_h));
            p.rect_filled(pill, 22.0, Color32::from_rgba_unmultiplied(18, 19, 24, (220.0 * hud) as u8));
            p.rect_stroke(pill, 22.0, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.14 * hud)));

            let pcy = pill.center().y;
            let mute_r = Rect::from_center_size(pos2(pill.left() + 24.0, pcy), vec2(32.0, 32.0));
            let muted = volume <= 0.001;
            let mute_glyph = if muted { crate::style::icon::MUTE } else { crate::style::icon::SPEAK };
            if hud_icon_button(ui, &p, mute_r, egui::Id::new(("watch_mute", streamer.0)), mute_glyph, 15.0, false, false, hud, if muted { "Unmute Stream" } else { "Mute Stream" }).clicked() {
                out.set_volume = Some((if muted { 1.0 } else { 0.0 }, true));
            }
            let track_w = (pill.width() - 230.0).clamp(52.0, 96.0);
            let track = Rect::from_center_size(pos2(mute_r.right() + 6.0 + track_w / 2.0, pcy), vec2(track_w, 4.0));
            let tr = ui.interact(track.expand2(vec2(6.0, 12.0)), egui::Id::new(("watch_vol_track", streamer.0)), Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
            let mut v = volume;
            if let Some(pos) = tr.interact_pointer_pos().filter(|_| tr.dragged() || tr.clicked()) {
                v = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) * 2.0;
                out.set_volume = Some((v, tr.drag_stopped() || tr.clicked()));
            }
            p.rect_filled(track, 2.0, Color32::WHITE.gamma_multiply(0.22 * hud));
            let fill_w = (track.width() * (v / 2.0)).clamp(0.0, track.width());
            p.rect_filled(Rect::from_min_size(track.min, vec2(fill_w, track.height())), 2.0, Color32::from_rgb(0x58, 0x65, 0xf2).gamma_multiply(hud));
            p.circle_filled(pos2(track.left() + fill_w, pcy), if tr.hovered() || tr.dragged() { 6.5 } else { 5.0 }, Color32::WHITE.gamma_multiply(hud));
            p.text(pos2(track.right() + 10.0, pcy), Align2::LEFT_CENTER, format!("{:.0}%", v * 100.0), FontId::proportional(11.5), Color32::WHITE.gamma_multiply(0.8 * hud));

            let mut bx = pill.right() - 24.0;
            let stop_r = Rect::from_center_size(pos2(bx, pcy), vec2(32.0, 32.0));
            out.close |= hud_icon_button(ui, &p, stop_r, egui::Id::new(("watch_pill_stop", streamer.0)), crate::style::icon::CLOSE, 12.0, false, true, hud, "Stop Watching").clicked();
            bx -= 38.0;
            let more_r = Rect::from_center_size(pos2(bx, pcy), vec2(32.0, 32.0));
            if hud_icon_button(ui, &p, more_r, egui::Id::new(("watch_pill_more", streamer.0)), crate::style::icon::MORE, 15.0, false, false, hud, "Stream Options").clicked() {
                out.menu_at = Some(more_r.left_top());
            }
            bx -= 38.0;
            let fs_r = Rect::from_center_size(pos2(bx, pcy), vec2(32.0, 32.0));
            let fs_glyph = if fullscreen { EXIT_FULLSCREEN } else { FULLSCREEN };
            out.toggle_fullscreen |= hud_icon_button(ui, &p, fs_r, egui::Id::new(("watch_pill_fs", streamer.0)), fs_glyph, 14.0, fullscreen, false, hud, if fullscreen { "Exit Full Screen" } else { "Full Screen" }).clicked();
            bx -= 38.0;
            if !self.golive_ui.stream_grid {
                let grid_r = Rect::from_center_size(pos2(bx, pcy), vec2(32.0, 32.0));
                if hud_icon_button(ui, &p, grid_r, egui::Id::new(("watch_pill_grid", streamer.0)), "", 14.0, false, false, hud, "Grid View").clicked() {
                    out.toggle_grid = true;
                }
                let grid_icon = crate::ui::add_server::tinted_svg("grid-square", include_bytes!("../assets/call/grid-square.svg"), Color32::WHITE.gamma_multiply(hud));
                egui::Image::new(grid_icon).fit_to_exact_size(vec2(15.0, 15.0)).paint_at(ui, Rect::from_center_size(grid_r.center(), vec2(15.0, 15.0)));
            }
        }

        // Toggleable Stream Info glass card (stays open even when mouse moves away until toggled off).
        if show_info && tex.is_some() && !small {
            paint_stream_info_card(&p, pos2(rect.right() - 14.0, rect.top() + 50.0), true, &stats, size, 1.0);
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        // Double-click the picture: full screen, like Discord. Right-click: the stream's menu.
        out.double_clicked = resp.double_clicked();
        if resp.secondary_clicked() {
            out.menu_at = Some(resp.interact_pointer_pos().unwrap_or(rect.center()));
        }
        out
    }

    /// Full screen for `streamer`'s stream (or back); only one stream at a time.
    pub fn toggle_watch_fullscreen(&mut self, streamer: Id) {
        let mut on = false;
        for w in self.watching.iter_mut() {
            w.fullscreen = w.streamer == streamer && !w.fullscreen;
            on |= w.fullscreen;
        }
        if on {
            self.golive_ui.focused = Some(streamer);
        }
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// `streamer`'s stream volume (0–2), applied at once; remembered for that
    /// streamer and saved when `save` (the slider let go).
    pub fn set_watch_volume(&mut self, streamer: Id, v: f32, save: bool) {
        let Some(w) = self.watching.iter_mut().find(|w| w.streamer == streamer) else { return };
        w.volume = v.clamp(0.0, 2.0);
        if let Some(h) = &w.handle {
            h.set_volume(w.volume);
        }
        let percent = w.volume * 100.0;
        let volumes = &mut self.voice_ui.prefs.stream_volumes;
        if (percent - 100.0).abs() < 0.5 {
            volumes.remove(&streamer.0);
        } else {
            volumes.insert(streamer.0, percent);
        }
        if save {
            self.voice_ui.changed();
        }
    }

    /// The volume of `streamer`'s stream in percent, while you watch it.
    pub fn watched_stream_volume(&self, streamer: Id) -> Option<f32> {
        self.watching.iter().find(|w| w.streamer == streamer).map(|w| w.volume * 100.0)
    }

    /// Whether `streamer`'s stream is the one shown full screen.
    pub fn watch_is_fullscreen(&self, streamer: Id) -> bool {
        self.watching.iter().any(|w| w.streamer == streamer && w.fullscreen)
    }

    /// Full screen: the picture over everything with auto-hiding top & bottom
    /// translucent HUD bars (fade out after 2.5 s of pointer stillness).
    pub fn watching_fullscreen_ui(&mut self, ctx: &egui::Context) {
        let Some((streamer, tex, size, channel, volume, stats)) = self
            .watching
            .iter()
            .find(|w| w.fullscreen)
            .map(|w| (w.streamer, w.frame.clone(), w.size, w.channel, w.volume, w.handle.as_ref().map(|h| h.stats()).unwrap_or_default()))
        else {
            return;
        };
        self.refresh_frames(ctx);
        let screen = ctx.screen_rect();
        let gid = self.store.channels.get(&channel).and_then(|c| c.guild_id);
        let user = self.store.users.get(&streamer).cloned();
        let name = self
            .store
            .nick_in(gid, Some(channel), streamer)
            .or_else(|| user.as_ref().map(|u| u.display_name().to_string()))
            .unwrap_or_else(|| "Stream".into());
        // Track pointer movement so the HUD auto-hides after 2.5 s of stillness.
        let now = ctx.input(|i| i.time);
        let ptr_id = egui::Id::new("watch_fs_last_move");
        let last_pos_id = egui::Id::new("watch_fs_last_pos");
        let cur_pos = ctx.input(|i| i.pointer.hover_pos());
        let prev_pos = ctx.data(|d| d.get_temp::<Option<egui::Pos2>>(last_pos_id)).flatten();
        let moved = cur_pos.is_some() && cur_pos != prev_pos;
        if moved {
            ctx.data_mut(|d| {
                d.insert_temp(ptr_id, now);
                d.insert_temp(last_pos_id, cur_pos);
            });
        }
        let last_move = ctx.data(|d| d.get_temp::<f64>(ptr_id)).unwrap_or(now);
        let active_hud = (now - last_move) < 2.5 || self.golive_ui.show_info;
        if (now - last_move) < 2.6 && !self.golive_ui.show_info {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let hud = if crate::ui::REDUCED_MOTION.load(std::sync::atomic::Ordering::Relaxed) {
            f32::from(u8::from(active_hud))
        } else {
            ctx.animate_bool_with_time(egui::Id::new("watch_fs_hud"), active_hud, 0.2)
        };
        let show_info = self.golive_ui.show_info;
        let menu_open = self.voice_menu_open(crate::ui::voice_menu::VoiceMenuKind::Stream(streamer));
        let mut leave = !menu_open && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut stop_watch = false;
        let mut toggle_info = false;
        let mut set_volume: Option<(f32, bool)> = None;
        let mut menu_at = None;
        let bold = |size: f32| FontId::new(size, egui::FontFamily::Name(crate::style::BOLD.into()));
        egui::Area::new(egui::Id::new("watch_fullscreen")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            let p = ui.painter_at(r);
            p.rect_filled(r, 0.0, Color32::from_rgb(8, 9, 12));
            if let Some(tex) = &tex {
                let video = fit(r, size.0 as f32, size.1 as f32);
                egui::Image::new((tex.id(), video.size())).paint_at(ui, video);
            }
            if hud > 0.01 {
                paint_scrim(&p, Rect::from_min_size(r.min, vec2(r.width(), 80.0)), 0.0, (190.0 * hud) as u8, true);
                paint_scrim(&p, Rect::from_min_size(pos2(r.left(), r.bottom() - 96.0), vec2(r.width(), 96.0)), 0.0, (195.0 * hud) as u8, false);
                // Top bar.
                let cy = r.top() + 34.0;
                let mut x = r.left() + 24.0;
                let av = Rect::from_center_size(pos2(x + 14.0, cy), vec2(28.0, 28.0));
                crate::ui::paint_avatar(ui, av, user.as_ref().map(|u| u.avatar_or_default(64)), &name);
                x = av.right() + 10.0;
                let ng = p.layout_no_wrap(name.clone(), bold(15.0), Color32::WHITE.gamma_multiply(hud));
                p.galley(pos2(x, cy - ng.size().y / 2.0), ng.clone(), Color32::WHITE.gamma_multiply(hud));
                x += ng.size().x + 12.0;
                let pg = p.layout_no_wrap("LIVE".into(), bold(11.0), Color32::WHITE.gamma_multiply(hud));
                let live_r = Rect::from_min_size(pos2(x, cy - 10.0), vec2(pg.size().x + 14.0, 20.0));
                p.rect_filled(live_r, 10.0, LIVE_RED.gamma_multiply(hud));
                p.galley(live_r.center() - pg.size() / 2.0, pg, Color32::WHITE.gamma_multiply(hud));
                x = live_r.right() + 8.0;
                if let Some(q) = RustCord::quality_label(&stats) {
                    let qg = p.layout_no_wrap(q, bold(11.0), Color32::WHITE.gamma_multiply(hud));
                    let qr = Rect::from_min_size(pos2(x, cy - 10.0), vec2(qg.size().x + 16.0, 20.0));
                    p.rect_filled(qr, 10.0, Color32::from_rgba_unmultiplied(18, 19, 24, (200.0 * hud) as u8));
                    p.rect_stroke(qr, 10.0, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.15 * hud)));
                    p.galley(qr.center() - qg.size() / 2.0, qg, Color32::WHITE.gamma_multiply(hud));
                }
                let esc_g = p.layout_no_wrap("Esc to exit".into(), FontId::proportional(12.0), Color32::WHITE.gamma_multiply(0.8 * hud));
                let esc_r = Rect::from_min_size(pos2(r.right() - 24.0 - esc_g.size().x - 18.0, cy - 13.0), vec2(esc_g.size().x + 18.0, 26.0));
                p.rect_filled(esc_r, 13.0, Color32::from_black_alpha((110.0 * hud) as u8));
                p.rect_stroke(esc_r, 13.0, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.14 * hud)));
                p.galley(esc_r.center() - esc_g.size() / 2.0, esc_g, Color32::WHITE.gamma_multiply(0.85 * hud));
                let info_r = Rect::from_center_size(pos2(esc_r.left() - 26.0, cy), vec2(32.0, 32.0));
                toggle_info |= hud_icon_button(ui, &p, info_r, egui::Id::new("watch_fs_info"), crate::style::icon::CIRCLE_INFO, 15.0, show_info, false, hud, "Stream Info").clicked();

                // Bottom floating glass pill.
                let pill = Rect::from_center_size(pos2(r.center().x, r.bottom() - 40.0), vec2(340.0, 48.0));
                p.rect_filled(pill, 24.0, Color32::from_rgba_unmultiplied(18, 19, 24, (225.0 * hud) as u8));
                p.rect_stroke(pill, 24.0, Stroke::new(1.0_f32, Color32::WHITE.gamma_multiply(0.14 * hud)));
                let pcy = pill.center().y;
                let mute_r = Rect::from_center_size(pos2(pill.left() + 26.0, pcy), vec2(34.0, 34.0));
                let muted = volume <= 0.001;
                let mute_glyph = if muted { crate::style::icon::MUTE } else { crate::style::icon::SPEAK };
                if hud_icon_button(ui, &p, mute_r, egui::Id::new("watch_fs_mute"), mute_glyph, 16.0, false, false, hud, if muted { "Unmute Stream" } else { "Mute Stream" }).clicked() {
                    set_volume = Some((if muted { 1.0 } else { 0.0 }, true));
                }
                let track = Rect::from_center_size(pos2(mute_r.right() + 58.0, pcy), vec2(104.0, 4.0));
                let tr = ui.interact(track.expand2(vec2(6.0, 12.0)), egui::Id::new("watch_fs_vol"), Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
                let mut v = volume;
                if let Some(pos) = tr.interact_pointer_pos().filter(|_| tr.dragged() || tr.clicked()) {
                    v = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) * 2.0;
                    set_volume = Some((v, tr.drag_stopped() || tr.clicked()));
                }
                p.rect_filled(track, 2.0, Color32::WHITE.gamma_multiply(0.22 * hud));
                let fill_w = (track.width() * (v / 2.0)).clamp(0.0, track.width());
                p.rect_filled(Rect::from_min_size(track.min, vec2(fill_w, track.height())), 2.0, Color32::from_rgb(0x58, 0x65, 0xf2).gamma_multiply(hud));
                p.circle_filled(pos2(track.left() + fill_w, pcy), if tr.hovered() || tr.dragged() { 6.5 } else { 5.0 }, Color32::WHITE.gamma_multiply(hud));
                p.text(pos2(track.right() + 10.0, pcy), Align2::LEFT_CENTER, format!("{:.0}%", v * 100.0), FontId::proportional(12.0), Color32::WHITE.gamma_multiply(0.8 * hud));

                let stop_r = Rect::from_center_size(pos2(pill.right() - 26.0, pcy), vec2(34.0, 34.0));
                stop_watch |= hud_icon_button(ui, &p, stop_r, egui::Id::new("watch_fs_stop"), crate::style::icon::CLOSE, 13.0, false, true, hud, "Stop Watching").clicked();
                let fs_r = Rect::from_center_size(pos2(stop_r.left() - 24.0, pcy), vec2(34.0, 34.0));
                leave |= hud_icon_button(ui, &p, fs_r, egui::Id::new("watch_fs_exit"), EXIT_FULLSCREEN, 15.0, false, false, hud, "Exit Full Screen").clicked();
            }
            if show_info && tex.is_some() {
                paint_stream_info_card(&p, pos2(r.right() - 24.0, r.top() + 62.0), true, &stats, size, 1.0);
                ctx.request_repaint_after(Duration::from_millis(500));
            }
            leave |= resp.double_clicked();
            if resp.secondary_clicked() {
                menu_at = resp.interact_pointer_pos();
            }
        });
        if toggle_info {
            self.golive_ui.show_info = !self.golive_ui.show_info;
        }
        if let Some((v, save)) = set_volume {
            self.set_watch_volume(streamer, v, save);
        }
        if let Some(at) = menu_at {
            self.toggle_voice_menu(crate::ui::voice_menu::VoiceMenuKind::Stream(streamer), Rect::from_min_size(at, vec2(1.0, 1.0)));
        }
        if stop_watch {
            self.stop_watch(streamer);
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        } else if leave {
            for w in self.watching.iter_mut() {
                w.fullscreen = false;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }

    /// The picture Discord shows for a live stream (refreshed every minute while
    /// something shows it): `GET /streams/<key>/preview` → `{ "url": … }`.
    pub fn stream_preview(&mut self, key: &str) -> Option<String> {
        let tag = format!("stream_preview:{key}");
        if let Some(r) = self.api_take(&tag) {
            let url = r.ok().and_then(|v| v["url"].as_str().map(String::from));
            let at = self.golive_ui.previews.get(key).map(|(at, _)| *at).unwrap_or_else(Instant::now);
            let keep = url.or_else(|| self.golive_ui.previews.get(key).and_then(|(_, u)| u.clone()));
            self.golive_ui.previews.insert(key.to_string(), (at, keep));
        }
        let stale = self.golive_ui.previews.get(key).is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(60));
        if stale && !self.api_busy(&tag) {
            let old = self.golive_ui.previews.get(key).and_then(|(_, u)| u.clone());
            self.golive_ui.previews.insert(key.to_string(), (Instant::now(), old));
            let version = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            self.api(&tag, reqwest::Method::GET, format!("/streams/{key}/preview?version={version}"), None);
        }
        self.golive_ui.previews.get(key).and_then(|(_, u)| u.clone())
    }

    /// What `user` is doing, for stream cards and the stream header:
    /// (verb, name, picture, started at ms).
    pub fn stream_activity(&self, user: Id) -> Option<(&'static str, String, Option<String>, Option<u64>)> {
        let p = self.store.presences.get(&user)?;
        let a = p.activities.iter().find(|a| a.kind != 4)?;
        let verb = match a.kind {
            1 => "Streaming",
            2 => "Listening to",
            3 => "Watching",
            5 => "Competing in",
            _ => "Playing",
        };
        let icon = a.large_image_url().or_else(|| a.application_id.and_then(|id| self.apps.get(&id)).and_then(|app| app.icon_url()));
        if let (None, Some(app)) = (&icon, a.application_id) {
            if !self.apps.contains_key(&app) {
                self.apps_wanted.borrow_mut().insert(app);
            }
        }
        Some((verb, a.name.clone(), icon, a.timestamps.as_ref().and_then(|t| t.start)))
    }

    /// "Watch Stream" from the channel list: joins the call first if needed.
    pub fn watch_from_list(&mut self, streamer: Id, channel: Id) {
        if self.voice.as_ref().is_some_and(|v| v.channel == channel && v.connected) {
            self.watch_stream(streamer);
        } else {
            if self.voice.as_ref().is_none_or(|v| v.channel != channel) {
                self.join_voice(channel);
            }
            self.golive_ui.pending_watch = Some((streamer, channel));
        }
        self.open_call_view_for(channel);
    }

    fn open_call_view_for(&mut self, channel: Id) {
        let guild = self.store.channels.get(&channel).and_then(|c| c.guild_id);
        self.current_guild = guild;
        self.select_channel(Some(channel));
    }

    /// The channel list's "Streaming Now" card for a hovered streamer: the
    /// stream's picture, what they're doing, and Watch Stream. Stays while the
    /// pointer is on the row or the card.
    pub fn stream_card_ui(&mut self, ctx: &egui::Context) {
        let Some((streamer, channel, at, seen)) = self.golive_ui.card else { return };
        let frame = ctx.cumulative_pass_nr();
        if frame > seen + 2 {
            self.golive_ui.card = None;
            return;
        }
        let t = self.theme.clone();
        let guild = self.store.channels.get(&channel).and_then(|c| c.guild_id);
        let key = stream_key(guild, channel, streamer);
        let preview = self.stream_preview(&key);
        let activity = self.stream_activity(streamer);
        let watching = self.watching.iter().any(|w| w.streamer == streamer);
        let mut watch = false;
        let area = egui::Area::new(egui::Id::new("stream_card")).order(Order::Foreground).fixed_pos(at).constrain(true).show(ctx, |ui| {
            Frame::none()
                .fill(t.bg_floating)
                .rounding(12.0)
                .stroke(Stroke::new(1.0_f32, t.border_subtle))
                .shadow(egui::epaint::Shadow { offset: vec2(0.0, 8.0), blur: 24.0, spread: 0.0, color: Color32::from_black_alpha(140) })
                .inner_margin(Margin::same(12.0))
                .show(ui, |ui| {
                    ui.set_width(256.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Streaming Now").font(FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into()))).color(t.header_secondary));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(40.0, 18.0), Sense::hover());
                            paint_live(ui.painter(), r.left_center(), 11.0);
                        });
                    });
                    ui.add_space(8.0);
                    let (pic, _) = ui.allocate_exact_size(vec2(256.0, 144.0), Sense::hover());
                    ui.painter().rect_filled(pic, 8.0, Color32::BLACK);
                    match &preview {
                        Some(u) => egui::Image::new(u.as_str()).rounding(Rounding::same(8.0)).paint_at(ui, pic),
                        None => {
                            ui.painter().text(pic.center(), Align2::CENTER_CENTER, SCREEN, icon_font(28.0), t.text_muted);
                        }
                    }
                    if let Some((verb, name, icon, start)) = &activity {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                            match icon {
                                Some(u) => egui::Image::new(u.as_str()).rounding(Rounding::same(8.0)).paint_at(ui, r),
                                None => {
                                    ui.painter().rect_filled(r, 8.0, overlay(0.16));
                                    ui.painter().text(r.center(), Align2::CENTER_CENTER, crate::style::icon::GAME, icon_font(17.0), t.interactive_normal);
                                }
                            }
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(egui::Label::new(RichText::new(name).font(FontId::new(14.0, egui::FontFamily::Name(crate::style::BOLD.into()))).color(t.header_primary)).truncate());
                                let sub = match start {
                                    Some(s) => {
                                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                                        let secs = now.saturating_sub(*s) / 1000;
                                        ui.ctx().request_repaint_after(Duration::from_secs(1));
                                        format!("{} {}:{:02}:{:02}", crate::style::icon::GAME, secs / 3600, secs / 60 % 60, secs % 60)
                                    }
                                    None => verb.to_string(),
                                };
                                ui.label(RichText::new(sub).font(icon_font(12.5)).color(crate::voice_call::VOICE_GREEN));
                            });
                        });
                    }
                    ui.add_space(10.0);
                    let label = if watching { "Watching Stream" } else { "Watch Stream" };
                    let b = ui.add_enabled(
                        !watching,
                        egui::Button::new(RichText::new(format!("{SCREEN}  {label}")).font(icon_font(14.0)).color(Color32::WHITE))
                            .fill(if watching { overlay(0.12) } else { t.accent })
                            .rounding(8.0)
                            .min_size(vec2(256.0, 36.0)),
                    );
                    watch = b.clicked();
                });
        });
        if area.response.hovered() || ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| area.response.rect.contains(p)) {
            if let Some(c) = self.golive_ui.card.as_mut() {
                c.3 = frame;
            }
        }
        if watch {
            self.golive_ui.card = None;
            self.watch_from_list(streamer, channel);
        }
    }

    /// Discord's "Screen Share" window: Screens / Applications with a still of
    /// each, then Resolution, Frame Rate, "Share audio" and Go Live.
    pub fn share_picker_ui(&mut self, ctx: &egui::Context) {
        let t = self.theme.clone();
        let Some(pk) = self.share_picker.as_mut() else { return };
        while let Ok(msg) = pk.rx.try_recv() {
            match msg {
                PickerMsg::Sources(s) => {
                    // Start on Screens; preselect the first one unless editing an existing share.
                    if let Ok(list) = &s {
                        if pk.selected.as_ref().is_none_or(|id| !list.iter().any(|item| &item.id == id)) {
                            pk.selected = list.iter().find(|s| !s.is_window).or(list.first()).map(|s| s.id.clone());
                        }
                    }
                    pk.sources = Some(s);
                }
                PickerMsg::Thumb(id, f) => {
                    let mut slot = None;
                    upload(ctx, &mut slot, &format!("share-thumb-{id}"), &f);
                    if let Some(tex) = slot {
                        pk.thumbs.insert(id, tex);
                    }
                }
            }
        }
        let screen = ctx.screen_rect();
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut stop_live = false;
        let is_editing = pk.editing && self.go_live.is_some();
        let mut go: Option<(voice::ScreenSource, voice::StreamQuality, bool)> = None;
        egui::Area::new(egui::Id::new("share_picker_dim")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha(160));
            close |= resp.clicked() && ctx.cumulative_pass_nr() > pk.opened + 1;
        });
        egui::Area::new(egui::Id::new("share_picker")).order(Order::Foreground).anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0)).show(ctx, |ui| {
            ui.ctx().move_to_top(ui.layer_id());
            Frame::none()
                .fill(t.bg_floating)
                .rounding(12.0)
                .stroke(Stroke::new(1.0_f32, t.border_subtle))
                .shadow(egui::epaint::Shadow { offset: vec2(0.0, 10.0), blur: 30.0, spread: 0.0, color: Color32::from_black_alpha(150) })
                .inner_margin(Margin::same(20.0))
                .show(ui, |ui| {
                    ui.set_width(620.0);
                    ui.horizontal(|ui| {
                        let title = if is_editing { "Change Stream Source & Quality" } else { "Screen Share" };
                        ui.label(RichText::new(title).font(FontId::new(20.0, egui::FontFamily::Name(crate::style::BOLD.into()))).color(t.header_primary));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (x, r) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                            if r.hovered() {
                                ui.painter().rect_filled(x, 6.0, overlay(0.16));
                            }
                            ui.painter().text(x.center(), Align2::CENTER_CENTER, crate::style::icon::CLOSE, icon_font(12.0), t.interactive_normal);
                            close |= r.clicked();
                        });
                    });
                    ui.add_space(12.0);
                    // Tabs.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for (windows, label) in [(false, "Screens"), (true, "Applications")] {
                            let on = pk.windows_tab == windows;
                            let g = ui.painter().layout_no_wrap(label.into(), FontId::new(14.0, egui::FontFamily::Name(crate::style::BOLD.into())), Color32::PLACEHOLDER);
                            let (r, resp) = ui.allocate_exact_size(g.size() + vec2(24.0, 12.0), Sense::click());
                            if on || resp.hovered() {
                                ui.painter().rect_filled(r, 8.0, overlay(if on { 0.16 } else { 0.08 }));
                            }
                            ui.painter().galley(r.min + vec2(12.0, 6.0), g, if on { t.header_primary } else { t.interactive_normal });
                            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                pk.windows_tab = windows;
                            }
                        }
                    });
                    ui.add_space(10.0);
                    // Sources.
                    egui::ScrollArea::vertical().max_height(300.0).auto_shrink([false, true]).show(ui, |ui| match &pk.sources {
                        None => {
                            ui.add_space(40.0);
                            ui.vertical_centered(|ui| ui.spinner());
                            ui.add_space(40.0);
                        }
                        Some(Err(e)) => {
                            ui.add_space(20.0);
                            ui.label(RichText::new(format!("Screen sharing isn't available: {e}")).size(14.0).color(t.text_muted));
                            ui.add_space(20.0);
                        }
                        Some(Ok(list)) => {
                            let shown: Vec<&voice::ScreenSource> = list.iter().filter(|s| s.is_window == pk.windows_tab).collect();
                            if shown.is_empty() {
                                ui.add_space(20.0);
                                ui.label(RichText::new("Nothing to share here.").size(14.0).color(t.text_muted));
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
                                for s in shown {
                                    let (cell, resp) = ui.allocate_exact_size(vec2(190.0, 136.0), Sense::click());
                                    let selected = pk.selected.as_deref() == Some(s.id.as_str());
                                    let thumb = Rect::from_min_size(cell.min, vec2(190.0, 107.0));
                                    ui.painter().rect_filled(thumb, 8.0, Color32::BLACK);
                                    match pk.thumbs.get(&s.id) {
                                        Some(tex) => {
                                            let sz = tex.size_vec2();
                                            let r = fit(thumb.shrink(2.0), sz.x, sz.y);
                                            egui::Image::new((tex.id(), r.size())).rounding(Rounding::same(6.0)).paint_at(ui, r);
                                        }
                                        None => {
                                            ui.painter().text(thumb.center(), Align2::CENTER_CENTER, SCREEN, icon_font(26.0), t.text_muted);
                                        }
                                    }
                                    let edge = if selected { Stroke::new(2.0_f32, t.accent) } else if resp.hovered() { Stroke::new(1.0_f32, overlay(0.4)) } else { Stroke::new(1.0_f32, overlay(0.12)) };
                                    ui.painter().rect_stroke(thumb, 8.0, edge);
                                    let mut job = egui::text::LayoutJob::simple_singleline(s.name.clone(), FontId::proportional(13.0), t.text_normal);
                                    job.wrap = egui::text::TextWrapping::truncate_at_width(cell.width());
                                    let g = ui.painter().layout_job(job);
                                    ui.painter().galley(pos2(cell.left(), thumb.bottom() + 8.0), g, if selected { t.header_primary } else { t.text_normal });
                                    if resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(&s.name).clicked() {
                                        pk.selected = Some(s.id.clone());
                                    }
                                }
                            });
                        }
                    });
                    ui.add_space(14.0);
                    ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), Stroke::new(1.0_f32, t.border_subtle));
                    ui.add_space(14.0);
                    // Quality and audio.
                    let chip = |ui: &mut Ui, label: &str, on: bool| -> bool {
                        let g = ui.painter().layout_no_wrap(label.into(), FontId::new(13.0, egui::FontFamily::Name(crate::style::BOLD.into())), Color32::PLACEHOLDER);
                        let (r, resp) = ui.allocate_exact_size(g.size() + vec2(22.0, 12.0), Sense::click());
                        ui.painter().rect(r, 16.0, if on { t.accent } else { overlay(if resp.hovered() { 0.16 } else { 0.08 }) }, Stroke::NONE);
                        ui.painter().galley(r.min + vec2(11.0, 6.0), g, if on { Color32::WHITE } else { t.text_normal });
                        resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(RichText::new("RESOLUTION").size(11.5).strong().color(t.header_secondary));
                        ui.add_space(6.0);
                        for (h, label) in [(720u32, "720p"), (1080, "1080p"), (1440, "1440p"), (0, "Source")] {
                            if chip(ui, label, pk.quality.max_height == h) {
                                pk.quality.max_height = h;
                            }
                        }
                        ui.add_space(18.0);
                        ui.label(RichText::new("FRAME RATE").size(11.5).strong().color(t.header_secondary));
                        ui.add_space(6.0);
                        for fps in [15u32, 30, 60] {
                            if chip(ui, &format!("{fps} FPS"), pk.quality.fps == fps) {
                                pk.quality.fps = fps;
                            }
                        }
                    });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        crate::ui::toggle_switch(ui, &mut pk.audio, &t);
                        ui.label(RichText::new("Share audio").size(14.0).color(t.text_normal));
                    });
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        if is_editing {
                            let stop_btn = ui.add(
                                egui::Button::new(RichText::new("Stop Streaming").font(FontId::new(13.5, egui::FontFamily::Name(crate::style::BOLD.into()))).color(Color32::WHITE))
                                    .fill(LIVE_RED)
                                    .rounding(8.0)
                                    .min_size(vec2(124.0, 38.0)),
                            );
                            if stop_btn.clicked() {
                                stop_live = true;
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let chosen = pk.selected.as_ref().and_then(|id| pk.sources.as_ref()?.as_ref().ok()?.iter().find(|s| &s.id == id).cloned());
                            let enabled = chosen.is_some();
                            let action_label = if is_editing { "Apply Changes" } else { "Go Live" };
                            let b = ui.add_enabled(
                                enabled,
                                egui::Button::new(RichText::new(action_label).font(FontId::new(14.0, egui::FontFamily::Name(crate::style::BOLD.into()))).color(Color32::WHITE))
                                    .fill(t.accent)
                                    .rounding(8.0)
                                    .min_size(vec2(120.0, 38.0)),
                            );
                            if b.clicked() {
                                if let Some(s) = chosen {
                                    go = Some((s, pk.quality, pk.audio));
                                }
                            }
                            if ui.add(egui::Button::new(RichText::new("Cancel").size(14.0).color(t.header_primary)).frame(false)).clicked() {
                                close = true;
                            }
                        });
                    });
                });
        });
        if stop_live {
            self.share_picker = None;
            self.stop_go_live();
        } else if let Some((s, q, a)) = go {
            self.share_picker = None;
            if is_editing {
                self.update_go_live(s, q, a);
            } else {
                self.start_go_live(s, q, a);
            }
        } else if close {
            self.share_picker = None;
        }
    }
}

/// The "p" number Discord's badge shows for a picture: the standard tier (360, 480, 720,
/// 1080, 1440, 2160) its height is within 5 % of, so a 1920x1072 cropped window or a
/// decoder's 1088-row surface still reads as "1080p"; other heights show as they are.
/// Judged by height only: an ultrawide 2560x1080 share is "1080p", as Discord has it.
pub fn quality_tier(_width: u32, height: u32) -> u32 {
    [360u32, 480, 720, 1080, 1440, 2160].into_iter().find(|tier| height.abs_diff(*tier) * 20 <= *tier).unwrap_or(height)
}

/// Frame rates read as the standard rates when they're within a frame or two of them:
/// a 60 fps stream decoded at 58-59 fps is "60FPS", like Discord shows it.
pub fn quality_fps(fps: f32) -> u32 {
    let rounded = fps.round() as u32;
    [15u32, 24, 30, 60].into_iter().find(|rate| rounded.abs_diff(*rate) <= 2).unwrap_or(rounded)
}

fn is_fatal_capture_error(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("stopped sharing")
        || r.contains("source")
        || r.contains("permission")
        || r.contains("4k")
        || r.contains("unavailable")
        || r.contains("exceeds")
        || r.contains("camera")
        || r.contains("4014")
        || r.contains("4022")
}

fn ids(v: &Value) -> Vec<Id> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().and_then(|s| s.parse().ok()).map(Id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_badges_read_like_discords() {
        assert_eq!(quality_tier(2560, 1440), 1440);
        assert_eq!(quality_tier(2560, 1417), 1440, "a cropped 1440p window");
        assert_eq!(quality_tier(1920, 1088), 1080, "a decoder's padded surface");
        assert_eq!(quality_tier(2560, 1080), 1080, "ultrawide is judged by height");
        assert_eq!(quality_tier(1280, 720), 720);
        assert_eq!(quality_tier(1000, 900), 900, "odd sizes show their own height");
        assert_eq!(quality_fps(59.4), 60);
        assert_eq!(quality_fps(29.6), 30);
        assert_eq!(quality_fps(45.0), 45);
        let stats = voice::StreamStats { codec: "H264", width: 2560, height: 1440, fps: 58.7, ..Default::default() };
        assert_eq!(RustCord::quality_label(&stats).as_deref(), Some("1440p 60FPS"));
        assert!(RustCord::quality_label(&voice::StreamStats::default()).is_none());
    }

    #[test]
    fn wgpu_same_frame_texture_free_and_reuse_do_not_panic() {
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");
        let wgpu = eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
            backends: if cfg!(windows) {
                eframe::wgpu::Backends::DX12
            } else {
                eframe::wgpu::Backends::all()
            },
            ..Default::default()
        });
        let Some(adapter) = rt.block_on(wgpu.request_adapter(&eframe::wgpu::RequestAdapterOptions::default())) else {
            eprintln!("skipping wgpu regression test: no adapter available");
            return;
        };
        let info = adapter.get_info();
        eprintln!("running wgpu regression test on backend={:?} name={:?}", info.backend, info.name);
        let (device, queue) = rt
            .block_on(adapter.request_device(&eframe::wgpu::DeviceDescriptor::default(), None))
            .expect("request_device");

        let format = eframe::wgpu::TextureFormat::Bgra8Unorm;
        let mut renderer = eframe::egui_wgpu::Renderer::new(&device, format, None, 1, false);
        let target = device.create_texture(&eframe::wgpu::TextureDescriptor {
            label: Some("golive_test_target"),
            size: eframe::wgpu::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: eframe::wgpu::TextureDimension::D2,
            format,
            usage: eframe::wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let target_view = target.create_view(&eframe::wgpu::TextureViewDescriptor::default());

        let id = egui::epaint::TextureId::Managed(37);
        let delta_a = egui::epaint::ImageDelta::full(
            egui::ColorImage::new([4, 4], Color32::from_rgb(0x58, 0x65, 0xf2)),
            egui::TextureOptions::LINEAR,
        );
        let delta_b = egui::epaint::ImageDelta::full(
            egui::ColorImage::new([4, 4], Color32::from_rgb(0xed, 0x42, 0x45)),
            egui::TextureOptions::LINEAR,
        );
        renderer.update_texture(&device, &queue, id, &delta_a);
        // Same-size full update exercises in-place texture + bind group reuse.
        renderer.update_texture(&device, &queue, id, &delta_b);

        let mut mesh = egui::Mesh::with_texture(id);
        mesh.add_rect_with_uv(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(64.0, 64.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let primitives = vec![egui::ClippedPrimitive {
            clip_rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(64.0, 64.0)),
            primitive: egui::epaint::Primitive::Mesh(mesh),
        }];
        let screen = eframe::egui_wgpu::ScreenDescriptor {
            size_in_pixels: [64, 64],
            pixels_per_point: 1.0,
        };
        let mut encoder = device.create_command_encoder(&eframe::wgpu::CommandEncoderDescriptor {
            label: Some("golive_test_encoder"),
        });
        let user_cmd_bufs = renderer.update_buffers(&device, &queue, &mut encoder, &primitives, &screen);
        {
            let render_pass = encoder.begin_render_pass(&eframe::wgpu::RenderPassDescriptor {
                label: Some("golive_test_pass"),
                color_attachments: &[Some(eframe::wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: eframe::wgpu::Operations {
                        load: eframe::wgpu::LoadOp::Clear(eframe::wgpu::Color::BLACK),
                        store: eframe::wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            renderer.render(&mut render_pass.forget_lifetime(), &primitives, &screen);
        }

        // Directly reproduce the original ordering: free_texture before encoder.finish() / queue.submit().
        renderer.free_texture(&id);
        let encoded = encoder.finish();
        queue.submit(user_cmd_bufs.into_iter().chain([encoded]));
        device.poll(eframe::wgpu::Maintain::Wait);
        assert!(renderer.texture(&id).is_none());
    }
}
