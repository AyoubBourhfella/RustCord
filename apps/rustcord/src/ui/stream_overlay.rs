//! Discord-style Voice & Stream Overlay: a compact, transparent, click-through
//! corner HUD while you are in a voice call or streaming.
//!
//! - When locked (the default): 100% transparent background and click-through
//!   (`mouse_passthrough`), showing only compact participant rows (avatar, green
//!   speaking ring, name pill, mute/deaf icons, active soundboard effect badge)
//!   plus a tiny LIVE pill if you are streaming.
//! - When unlocked (via `Shift + \`` anywhere, right-clicking the Voice Panel's
//!   overlay button, or Settings -> Voice & Video): reveals a compact drag bar
//!   with Lock, Only-Speaking, Mute, Deafen, Stop Stream, and Hide controls.

#[cfg(not(windows))]
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontFamily, FontId, Frame, Margin, Pos2, Rect, Sense, Stroke, Ui, Vec2,
    ViewportBuilder, ViewportCommand, ViewportId, WindowLevel, pos2, vec2,
};
#[cfg(windows)]
use eframe::egui;
#[cfg(not(windows))]
use crate::style::{icon, icon_font, overlay, BOLD};
use crate::app::RustCord;
use crate::golive::GoLive;
#[cfg(not(windows))]
use crate::golive::{paint_live, LIVE_RED};
use discord::model::Id;
use std::time::Duration;

#[cfg(not(windows))]
const OVERLAY_W: f32 = 290.0;
#[cfg(not(windows))]
const ROW_H: f32 = 26.0;
#[cfg(not(windows))]
const ROW_GAP: f32 = 4.0;
#[cfg(not(windows))]
const GREEN: Color32 = Color32::from_rgb(0x23, 0xa5, 0x5a);
#[cfg(not(windows))]
const BLURPLE: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);

#[derive(Clone, Debug)]
pub struct StreamOverlay {
    /// Master preference: automatically show the overlay when in voice / streaming.
    pub enabled: bool,
    /// Click-through locked state (true = transparent HUD, false = draggable/interactive).
    pub locked: bool,
    /// Show only users currently speaking or playing a soundboard effect.
    pub only_speaking: bool,
    /// Show CPU, RAM, RustCord MB, and voice ping on the overlay HUD.
    pub show_perf: bool,
    /// Show currently playing music on the overlay HUD.
    pub show_music: bool,
    /// Keep the overlay visible even when not inside a voice channel.
    pub always_show: bool,
    /// Hidden for the current voice channel session (cleared on channel change or manual toggle).
    pub dismissed_for_call: Option<Id>,
    /// Remembered top-left screen position of the overlay window (egui fallback).
    #[cfg(not(windows))]
    pub pos: Option<Pos2>,
    /// Remembered top-left physical screen coordinates on Windows.
    pub pos_px: Option<(i32, i32)>,
    perf_cache: Option<(std::time::Instant, crate::diagnostics::SystemStats)>,
    #[cfg(not(windows))]
    last_size: Vec2,
    #[cfg(not(windows))]
    last_passthrough: Option<bool>,
}

impl Default for StreamOverlay {
    fn default() -> Self {
        Self {
            enabled: true,
            locked: true,
            only_speaking: false,
            show_perf: true,
            show_music: true,
            always_show: false,
            dismissed_for_call: None,
            #[cfg(not(windows))]
            pos: None,
            pos_px: Some((20, 20)),
            perf_cache: None,
            #[cfg(not(windows))]
            last_size: Vec2::ZERO,
            #[cfg(not(windows))]
            last_passthrough: None,
        }
    }
}

fn avatar_palette_rgb(id: u64) -> [u8; 3] {
    const PALETTE: [[u8; 3]; 6] = [
        [0x58, 0x65, 0xf2],
        [0x23, 0xa5, 0x5a],
        [0xf0, 0xb2, 0x32],
        [0xeb, 0x45, 0x9e],
        [0x00, 0xa8, 0xfc],
        [0xed, 0x42, 0x45],
    ];
    PALETTE[(id % 6) as usize]
}

#[cfg(not(windows))]
struct ParticipantRow {
    id: Id,
    name: String,
    avatar: Option<String>,
    speaking: bool,
    muted: bool,
    deafened: bool,
    sound_effect: Option<ActiveSoundEffect>,
}

#[cfg(not(windows))]
#[derive(Default)]
struct OverlayActions {
    toggle_lock: bool,
    toggle_only_speaking: bool,
    toggle_mute: bool,
    toggle_deaf: bool,
    stop_stream: bool,
    hide: bool,
}

impl RustCord {
    /// Whether the Discord-style corner overlay is currently visible.
    pub fn stream_overlay_visible(&self) -> bool {
        if let Some(v) = &self.voice {
            self.stream_overlay.enabled && self.stream_overlay.dismissed_for_call != Some(v.channel)
        } else {
            self.stream_overlay.enabled && self.stream_overlay.always_show
        }
    }

    /// Toggle the overlay on/off for the active voice call (or outside voice).
    pub fn toggle_stream_overlay(&mut self) {
        if let Some(ch) = self.voice.as_ref().map(|v| v.channel) {
            if self.stream_overlay_visible() {
                self.stream_overlay.dismissed_for_call = Some(ch);
            } else {
                self.stream_overlay.enabled = true;
                self.stream_overlay.dismissed_for_call = None;
            }
        } else {
            self.stream_overlay.always_show = !self.stream_overlay.always_show;
            if self.stream_overlay.always_show {
                self.stream_overlay.enabled = true;
            }
        }
    }

    /// Toggle click-through lock state (also ensures overlay is visible when unlocked).
    pub fn toggle_overlay_lock(&mut self) {
        self.stream_overlay.locked = !self.stream_overlay.locked;
        if !self.stream_overlay.locked {
            self.stream_overlay.enabled = true;
            self.stream_overlay.dismissed_for_call = None;
            if self.voice.is_none() {
                self.stream_overlay.always_show = true;
            }
        }
        self.ctx.request_repaint();
    }

    /// Render the compact Discord-style corner overlay HUD (native Win32 layered window on Windows).
    pub fn stream_overlay_ui(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            self.stream_overlay_win(ctx);
            return;
        }
        #[cfg(not(windows))]
        {
            self.stream_overlay_egui(ctx);
        }
    }

    #[cfg(windows)]
    fn stream_overlay_win(&mut self, ctx: &egui::Context) {
        use crate::win_overlay::{LiveSnapshot, MusicSnapshot, OverlayCommand, OverlaySnapshot, OverlayUser, PerfSnapshot};

        for cmd in crate::win_overlay::drain_commands() {
            match cmd {
                OverlayCommand::ToggleLock => self.toggle_overlay_lock(),
                OverlayCommand::Hide => {
                    if let Some(ch) = self.voice.as_ref().map(|v| v.channel) {
                        self.stream_overlay.dismissed_for_call = Some(ch);
                    } else {
                        self.stream_overlay.always_show = false;
                    }
                }
                OverlayCommand::Moved(x, y) => {
                    self.stream_overlay.pos_px = Some((x, y));
                }
            }
        }

        let visible = self.stream_overlay_visible();
        if !visible {
            crate::win_overlay::update(OverlaySnapshot { visible: false, ..Default::default() }, ctx);
            return;
        }

        let perf = if self.stream_overlay.show_perf {
            let need_refresh = self
                .stream_overlay
                .perf_cache
                .as_ref()
                .is_none_or(|(ts, _)| ts.elapsed() >= Duration::from_secs(1));
            if need_refresh {
                let stats = crate::diagnostics::sample_system_stats();
                self.stream_overlay.perf_cache = Some((std::time::Instant::now(), stats));
            }
            let stats = self.stream_overlay.perf_cache.map(|(_, s)| s).unwrap_or_default();
            Some(PerfSnapshot {
                cpu_percent: stats.cpu_percent,
                ram_percent: stats.ram_percent,
                app_ram_mb: stats.app_ram_mb,
                ping_ms: self.voice.as_ref().and_then(|v| v.ping),
            })
        } else {
            None
        };

        let gid = self.voice.as_ref().and_then(|v| v.guild);
        let ch_opt = self.voice.as_ref().map(|v| v.channel);
        let live = self.go_live.as_ref().map(|g| {
            let stats = g.handle.as_ref().map(|h| h.stats()).unwrap_or_default();
            let viewer_names = g
                .viewers
                .iter()
                .map(|&uid| {
                    self.store
                        .nick_in(gid, ch_opt, uid)
                        .or_else(|| self.store.users.get(&uid).map(|u| u.display_name().to_string()))
                        .unwrap_or_else(|| format!("User {}", uid.0 % 1000))
                })
                .collect();
            LiveSnapshot {
                quality: GoLive::overlay_quality_label(g, &stats),
                viewer_names,
                viewer_count: g.viewers.len(),
            }
        });

        let music = if self.stream_overlay.show_music {
            self.music.current_track().map(|tr| MusicSnapshot {
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                paused: self.music.paused,
                in_call: self.music.broadcast_to_call && self.voice.is_some(),
            })
        } else {
            None
        };

        let mut users = Vec::new();
        if let Some(v) = self.voice.as_ref() {
            let ch = v.channel;
            let me = self.store.me_id();
            let mut ids = self.store.voice.get(&ch).cloned().unwrap_or_default();
            if let Some(me) = me {
                if !ids.contains(&me) {
                    ids.insert(0, me);
                }
            }
            let mut rows: Vec<(bool, bool, OverlayUser)> = ids
                .into_iter()
                .map(|id| {
                    let is_me = Some(id) == me;
                    let user = if is_me { self.store.me.as_ref() } else { self.store.users.get(&id) };
                    let name = self
                        .store
                        .nick_in(gid, Some(ch), id)
                        .or_else(|| user.map(|u| u.display_name().to_string()))
                        .unwrap_or_else(|| "User".to_string());
                    let flags = self.store.voice_flags.get(&id).copied().unwrap_or_default();
                    let (muted, deafened) = if is_me {
                        (self.self_mute || self.self_deaf, self.self_deaf)
                    } else {
                        (flags.muted, flags.deafened)
                    };
                    let speaking = self.is_speaking(id);
                    let sound_effect = self.soundboard_effect_for(id).map(|fx| (fx.sound_name.clone(), fx.alpha()));
                    let active = speaking || sound_effect.is_some();
                    (
                        active,
                        is_me,
                        OverlayUser {
                            name,
                            color: avatar_palette_rgb(id.0),
                            speaking,
                            muted,
                            deafened,
                            sound_effect,
                        },
                    )
                })
                .collect();

            rows.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()))
            });
            if self.stream_overlay.only_speaking && self.stream_overlay.locked {
                rows.retain(|r| r.0);
            }
            users = rows.into_iter().take(8).map(|r| r.2).collect();
        }

        let has_effects = !self.soundboard.active_effects.is_empty();
        let snap = OverlaySnapshot {
            visible: true,
            locked: self.stream_overlay.locked,
            scale: ctx.pixels_per_point(),
            pos_px: self.stream_overlay.pos_px,
            perf,
            live,
            music,
            users,
        };
        crate::win_overlay::update(snap, ctx);

        let perf = super::performance_mode();
        if has_effects {
            let ms = match perf {
                0 => 180,
                1 => 350,
                _ => 750,
            };
            ctx.request_repaint_after(Duration::from_millis(ms));
        } else if self.stream_overlay.show_perf {
            let ms = match perf {
                0 => 1000,
                1 => 1500,
                _ => 2500,
            };
            ctx.request_repaint_after(Duration::from_millis(ms));
        }
    }

    #[cfg(not(windows))]
    fn stream_overlay_egui(&mut self, ctx: &egui::Context) {
        if !self.stream_overlay_visible() {
            self.stream_overlay.last_passthrough = None;
            return;
        }
        let Some(v) = self.voice.as_ref() else { return };
        let ch = v.channel;
        let gid = v.guild;
        let me = self.store.me_id();

        let mut ids = self.store.voice.get(&ch).cloned().unwrap_or_default();
        if let Some(me) = me {
            if !ids.contains(&me) {
                ids.insert(0, me);
            }
        }

        let mut rows: Vec<ParticipantRow> = ids
            .into_iter()
            .map(|id| {
                let is_me = Some(id) == me;
                let user = if is_me { self.store.me.as_ref() } else { self.store.users.get(&id) };
                let name = self
                    .store
                    .nick_in(gid, Some(ch), id)
                    .or_else(|| user.map(|u| u.display_name().to_string()))
                    .unwrap_or_else(|| "User".to_string());
                let avatar = user.map(|u| u.avatar_or_default(64));
                let flags = self.store.voice_flags.get(&id).copied().unwrap_or_default();
                let (muted, deafened) = if is_me {
                    (self.self_mute || self.self_deaf, self.self_deaf)
                } else {
                    (flags.muted, flags.deafened)
                };
                let speaking = self.is_speaking(id);
                let sound_effect = self.soundboard_effect_for(id).cloned();
                ParticipantRow { id, name, avatar, speaking, muted, deafened, sound_effect }
            })
            .collect();

        // Put active speakers and soundboard triggers first, then you, then others alphabetically.
        rows.sort_by(|a, b| {
            let a_active = a.speaking || a.sound_effect.is_some();
            let b_active = b.speaking || b.sound_effect.is_some();
            b_active
                .cmp(&a_active)
                .then_with(|| (Some(b.id) == me).cmp(&(Some(a.id) == me)))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        if self.stream_overlay.only_speaking && self.stream_overlay.locked {
            rows.retain(|r| r.speaking || r.sound_effect.is_some());
        }
        rows.truncate(8);

        let locked = self.stream_overlay.locked;
        let only_speaking = self.stream_overlay.only_speaking;
        let self_mute = self.self_mute || self.self_deaf;
        let self_deaf = self.self_deaf;
        let live_info = self.go_live.as_ref().map(|g| {
            let stats = g.handle.as_ref().map(|h| h.stats()).unwrap_or_default();
            (GoLive::overlay_quality_label(g, &stats), g.viewers.len())
        });
        let has_effects = !self.soundboard.active_effects.is_empty();

        // Compute exact compact height for the visible HUD rows.
        let header_h = if locked { 0.0 } else { 30.0 };
        let live_h = if live_info.is_some() { 24.0 } else { 0.0 };
        let rows_h = if rows.is_empty() {
            if locked { 2.0 } else { 24.0 }
        } else {
            rows.len() as f32 * ROW_H + (rows.len().saturating_sub(1)) as f32 * ROW_GAP
        };
        let pad = if locked { 8.0 } else { 14.0 };
        let total_h = (pad + header_h + live_h + rows_h).max(if locked && rows.is_empty() && live_info.is_none() { 2.0 } else { 32.0 });
        let target_size = vec2(OVERLAY_W, total_h);

        let vp_id = ViewportId::from_hash_of("rustcord_voice_overlay");
        let start_pos = self.stream_overlay.pos.unwrap_or_else(|| pos2(16.0, 16.0));
        let builder = ViewportBuilder::default()
            .with_title("RustCord Overlay")
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_decorations(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_transparent(true)
            .with_active(false)
            .with_mouse_passthrough(locked)
            .with_position(start_pos)
            .with_inner_size(target_size);

        let size_changed = (self.stream_overlay.last_size - target_size).length_sq() > 1.0;
        let passthrough_changed = self.stream_overlay.last_passthrough != Some(locked);
        self.stream_overlay.last_size = target_size;
        self.stream_overlay.last_passthrough = Some(locked);

        let t = self.theme.clone();
        let mut actions = OverlayActions::default();
        let mut new_pos: Option<Pos2> = None;

        ctx.show_viewport_immediate(vp_id, builder, |vctx, _class| {
            if size_changed {
                vctx.send_viewport_cmd(ViewportCommand::InnerSize(target_size));
            }
            if passthrough_changed {
                vctx.send_viewport_cmd(ViewportCommand::MousePassthrough(locked));
            }
            if let Some(r) = vctx.input(|i| i.viewport().outer_rect) {
                new_pos = Some(r.min);
            }

            let bold = |sz: f32| FontId::new(sz, FontFamily::Name(BOLD.into()));
            let frame = if locked {
                Frame::none().fill(Color32::TRANSPARENT).inner_margin(Margin::same(4.0))
            } else {
                Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(17, 18, 20, 215))
                    .rounding(8.0)
                    .stroke(Stroke::new(1.0_f32, BLURPLE.gamma_multiply(0.85)))
                    .inner_margin(Margin::same(6.0))
            };

            egui::CentralPanel::default().frame(frame).show(vctx, |ui| {
                if !locked {
                    let (hdr, hdr_resp) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click_and_drag());
                    let p = ui.painter();
                    p.text(
                        pos2(hdr.left() + 4.0, hdr.center().y),
                        Align2::LEFT_CENTER,
                        "Overlay (Shift+`)",
                        bold(11.0),
                        Color32::from_rgb(0xdb, 0xde, 0xe1),
                    );

                    // Controls on the right of the edit bar: Mute, Deaf, Stop Stream (if live), Only-Speaking, Lock, Hide.
                    let mut rx = hdr.right() - 10.0;
                    let mut bar_btn = |id: &str, glyph: &str, active_bg: Option<Color32>, tip: &str| -> (bool, bool) {
                        let r = Rect::from_center_size(pos2(rx, hdr.center().y), vec2(20.0, 20.0));
                        rx -= 22.0;
                        let resp = ui.interact(r, egui::Id::new(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        if let Some(bg) = active_bg {
                            p.rect_filled(r, 4.0, bg);
                        } else if resp.hovered() {
                            p.rect_filled(r, 4.0, overlay(0.22));
                        }
                        p.text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            glyph,
                            icon_font(10.5),
                            if active_bg.is_some() || resp.hovered() { Color32::WHITE } else { t.interactive_normal },
                        );
                        (resp.hovered(), resp.on_hover_text(tip).clicked())
                    };

                    let mut btn_hovered = false;
                    let (h, c) = bar_btn("ov_hide", icon::CLOSE, None, "Hide Overlay");
                    btn_hovered |= h;
                    if c { actions.hide = true; }

                    let (h, c) = bar_btn("ov_lock", "\u{E72E}", Some(BLURPLE), "Lock Overlay (Click-Through)");
                    btn_hovered |= h;
                    if c { actions.toggle_lock = true; }

                    let (h, c) = bar_btn(
                        "ov_spk_only",
                        icon::PEOPLE,
                        only_speaking.then_some(GREEN),
                        if only_speaking { "Showing Speaking Only" } else { "Showing All Call Members" },
                    );
                    btn_hovered |= h;
                    if c { actions.toggle_only_speaking = true; }

                    if live_info.is_some() {
                        let (h, c) = bar_btn("ov_stop", crate::golive::SCREEN, Some(LIVE_RED), "Stop Streaming");
                        btn_hovered |= h;
                        if c { actions.stop_stream = true; }
                    }

                    let (h, c) = bar_btn(
                        "ov_deaf",
                        if self_deaf { icon::DEAFENED } else { icon::HEADPHONES },
                        self_deaf.then_some(LIVE_RED),
                        if self_deaf { "Undeafen" } else { "Deafen" },
                    );
                    btn_hovered |= h;
                    if c { actions.toggle_deaf = true; }

                    let (h, c) = bar_btn(
                        "ov_mute",
                        if self_mute { icon::MIC_OFF } else { icon::MIC },
                        self_mute.then_some(LIVE_RED),
                        if self_mute { "Unmute" } else { "Mute" },
                    );
                    btn_hovered |= h;
                    if c { actions.toggle_mute = true; }

                    if hdr_resp.drag_started() && !btn_hovered {
                        vctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }
                    ui.add_space(4.0);
                }

                // Optional compact LIVE pill when streaming.
                if let Some((quality_text, viewers)) = &live_info {
                    let (lr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
                    let p = ui.painter();
                    let pill_text = if *viewers > 0 {
                        format!("{quality_text} · {viewers}")
                    } else {
                        quality_text.clone()
                    };
                    let tg = p.layout_no_wrap(pill_text, bold(10.5), Color32::WHITE);
                    let pill_w = (36.0 + tg.size().x + 14.0).min(lr.width());
                    let pill = Rect::from_min_size(lr.min, vec2(pill_w, 20.0));
                    p.rect_filled(pill, 10.0, Color32::from_rgba_unmultiplied(17, 18, 20, 195));
                    let lw = paint_live(p, pos2(pill.left() + 4.0, pill.center().y), 9.0);
                    p.galley(pos2(pill.left() + lw + 10.0, pill.center().y - tg.size().y / 2.0), tg, Color32::WHITE);
                    ui.add_space(4.0);
                }

                if rows.is_empty() && !locked {
                    let (er, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
                    ui.painter().text(
                        pos2(er.left() + 4.0, er.center().y),
                        Align2::LEFT_CENTER,
                        "No active speakers",
                        FontId::proportional(11.5),
                        t.text_muted,
                    );
                }

                for (idx, row) in rows.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(ROW_GAP);
                    }
                    let (rr, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
                    let p = ui.painter();
                    let av_r = Rect::from_min_size(pos2(rr.left() + 2.0, rr.center().y - 11.0), vec2(22.0, 22.0));
                    let active_fx = row.sound_effect.as_ref().filter(|fx| fx.alpha() > 0.0);
                    let active = row.speaking || active_fx.is_some();

                    // Avatar + speaking / soundboard ring (dimmed slightly when silent, Discord-style).
                    p.circle_filled(av_r.center(), 12.0, Color32::from_rgba_unmultiplied(17, 18, 20, if active { 220 } else { 150 }));
                    crate::ui::paint_avatar(ui, av_r, row.avatar.clone(), &row.name);
                    if !active {
                        p.circle_filled(av_r.center(), 11.0, Color32::from_rgba_unmultiplied(0, 0, 0, 75));
                    }
                    if row.speaking {
                        p.circle_stroke(av_r.center(), 12.0, Stroke::new(2.0_f32, GREEN));
                    } else if let Some(fx) = active_fx {
                        p.circle_stroke(av_r.center(), 12.0, Stroke::new(2.0_f32, BLURPLE.gamma_multiply(fx.alpha())));
                    }

                    // Compact name pill fitted tightly to the user's name.
                    let name_color = if active { Color32::WHITE } else { Color32::from_rgba_unmultiplied(210, 214, 220, 205) };
                    let short_name: String = row.name.chars().take(16).collect();
                    let ng = p.layout_no_wrap(short_name.clone(), bold(11.5), name_color);
                    let mark = if row.deafened {
                        Some(icon::DEAFENED)
                    } else if row.muted {
                        Some(icon::MIC_OFF)
                    } else {
                        None
                    };
                    let mark_w = if mark.is_some() { 15.0 } else { 0.0 };
                    let max_name_w = if active_fx.is_some() { 130.0 } else { (rr.right() - av_r.right() - 8.0).max(40.0) };
                    let pill_w = (ng.size().x + 14.0 + mark_w).min(max_name_w);
                    let pill = Rect::from_min_size(pos2(av_r.right() + 6.0, rr.center().y - 10.5), vec2(pill_w, 21.0));
                    let pill_alpha = if active { 200 } else { 150 };
                    p.rect_filled(pill, 6.0, Color32::from_rgba_unmultiplied(17, 18, 20, pill_alpha));

                    let mut tx = pill.left() + 7.0;
                    if let Some(g) = mark {
                        p.text(pos2(tx + 5.0, pill.center().y), Align2::CENTER_CENTER, g, icon_font(10.5), LIVE_RED);
                        tx += 14.0;
                    }
                    let nclip = ui.painter_at(Rect::from_min_max(pos2(tx, pill.top()), pos2(pill.right() - 5.0, pill.bottom())));
                    crate::ui::paint_text_emoji(ui, &nclip, pos2(tx, pill.center().y), &short_name, bold(11.5), name_color);

                    // Soundboard badge next to the user who triggered it.
                    if let Some(fx) = active_fx {
                        let a = fx.alpha();
                        let fx_label: String = fx.sound_name.chars().take(14).collect();
                        let fg = Color32::WHITE.gamma_multiply(a);
                        let fxg = p.layout_no_wrap(fx_label.clone(), bold(10.5), fg);
                        let avail = (rr.right() - pill.right() - 6.0).max(0.0);
                        if avail >= 28.0 {
                            let fxb_w = (fxg.size().x + 26.0).min(avail);
                            let fxb = Rect::from_min_size(pos2(pill.right() + 4.0, rr.center().y - 10.0), vec2(fxb_w, 20.0));
                            p.rect_filled(fxb, 6.0, BLURPLE.gamma_multiply(0.92 * a));
                            let mut fx_x = fxb.left() + 5.0;
                            if let Some(eid) = fx.emoji_id {
                                let er = Rect::from_center_size(pos2(fx_x + 6.0, fxb.center().y), vec2(13.0, 13.0));
                                egui::Image::new(format!("https://cdn.discordapp.com/emojis/{eid}.webp?size=48")).tint(fg).paint_at(ui, er);
                                fx_x += 16.0;
                            } else if let Some(en) = &fx.emoji_name {
                                let er = crate::ui::paint_text_emoji(ui, &ui.painter_at(fxb), pos2(fx_x, fxb.center().y), en, FontId::proportional(11.5), fg);
                                fx_x = er.right() + 3.0;
                            } else {
                                p.text(pos2(fx_x + 5.0, fxb.center().y), Align2::CENTER_CENTER, SOUNDBOARD, icon_font(10.5), fg);
                                fx_x += 14.0;
                            }
                            if fxb.right() - fx_x > 10.0 {
                                let fclip = ui.painter_at(Rect::from_min_max(pos2(fx_x, fxb.top()), pos2(fxb.right() - 5.0, fxb.bottom())));
                                crate::ui::paint_text_emoji(ui, &fclip, pos2(fx_x, fxb.center().y), &fx_label, bold(10.5), fg);
                            }
                        }
                    }
                }
            });

            if vctx.input(|i| i.viewport().close_requested()) {
                actions.hide = true;
            }
            if has_effects || !locked {
                let ms = match super::performance_mode() {
                    0 => 180,
                    1 => 350,
                    _ => 750,
                };
                vctx.request_repaint_after(Duration::from_millis(ms));
            }
        });

        if let Some(p) = new_pos {
            self.stream_overlay.pos = Some(p);
        }
        if actions.hide {
            self.stream_overlay.dismissed_for_call = Some(ch);
        }
        if actions.toggle_lock {
            self.toggle_overlay_lock();
        }
        if actions.toggle_only_speaking {
            self.stream_overlay.only_speaking = !self.stream_overlay.only_speaking;
        }
        if actions.toggle_mute {
            self.toggle_self_mute();
        }
        if actions.toggle_deaf {
            self.toggle_self_deaf();
        }
        if actions.stop_stream {
            self.stop_go_live();
        }
    }
}

impl GoLive {
    fn overlay_quality_label(&self, stats: &voice::StreamStats) -> String {
        if let Some(q) = RustCord::quality_label(stats) {
            if stats.bitrate_kbps > 0 {
                return format!("{q} · {:.1}M", stats.bitrate_kbps as f32 / 1000.0);
            }
            return q;
        }
        format!("{}p {}FPS", self.quality.max_height, self.quality.fps)
    }
}
