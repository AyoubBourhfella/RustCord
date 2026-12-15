//! Lightweight built-in Music Player UI:
//! - Compact mini-player card stacked above the User / Voice panel when a track
//!   is active (`music_panel_ui`).
//! - Floating `460 x 500` Music Popout opened from the title bar or mini-player
//!   for searching YouTube, pasting YouTube/SoundCloud URLs & playlists,
//!   opening local audio files, managing the Queue & Saved tracks.

use crate::app::RustCord;
use crate::music::{format_time, LoopMode, MusicTab, ToolsProvisionState, Track, UrlLoadMode};
use crate::style::{icon, icon_font, overlay, Theme, BOLD};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CursorIcon, FontFamily, FontId, Frame, Margin, Order, Rect,
    ScrollArea, Sense, Stroke, TextEdit, Ui,
};

const MINI_H: f32 = 84.0;
const POPOUT_W: f32 = 468.0;
const POPOUT_H: f32 = 524.0;
const GREEN: Color32 = Color32::from_rgb(0x23, 0xa5, 0x5a);
const BLURPLE: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);

pub const MUSIC_ICON: &str = "\u{E8D6}";

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(BOLD.into()))
}

impl RustCord {
    /// Height of the mini-player in the bottom-left panel stack (0 when no track is loaded).
    pub fn music_panel_height(&self) -> f32 {
        if self.music.has_active_track() {
            MINI_H
        } else {
            0.0
        }
    }

    /// Compact mini-player card above the Voice Connected / User Panel.
    pub fn music_panel_ui(&mut self, ui: &mut Ui, area: Rect, t: &Theme) {
        let Some(track) = self.music.current_track().cloned() else { return };
        let paused = self.music.paused;
        let loading = self.music.loading;
        let muted = self.music.muted;
        let broadcast = self.music.broadcast_to_call;
        let in_call = self.voice.is_some();
        let vol = self.music.volume;
        let elapsed = self.music.elapsed();
        let loop_mode = self.music.loop_mode;

        let mut toggle_pause = false;
        let mut do_prev = false;
        let mut do_next = false;
        let mut do_stop = false;
        let mut do_mute = false;
        let mut toggle_broadcast = false;
        let mut open_popout = false;
        let mut seek_to: Option<u64> = None;

        let p = ui.painter_at(area);
        let pad_x = 10.0;
        let left = area.left() + pad_x;
        let right = area.right() - pad_x;

        // Row 1: Music note + Title (opens popout on click) + Stream-to-Call pill + Stop button.
        let top_y = area.top() + 17.0;
        p.text(pos2(left + 7.0, top_y), Align2::CENTER_CENTER, MUSIC_ICON, icon_font(14.0), GREEN);

        let stop_r = Rect::from_center_size(pos2(right - 10.0, top_y), vec2(20.0, 20.0));
        let sr = ui.interact(stop_r, egui::Id::new("mp_mini_stop"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        if sr.hovered() {
            p.rect_filled(stop_r, 5.0, overlay(0.2));
        }
        p.text(stop_r.center(), Align2::CENTER_CENTER, icon::CLOSE, icon_font(10.0), if sr.hovered() { Color32::WHITE } else { t.interactive_normal });
        if sr.on_hover_text("Stop Music").clicked() {
            do_stop = true;
        }

        let call_r = Rect::from_center_size(pos2(stop_r.left() - 22.0, top_y), vec2(36.0, 18.0));
        let cr = ui.interact(call_r, egui::Id::new("mp_mini_call"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let call_bg = if broadcast {
            GREEN.gamma_multiply(if cr.hovered() { 0.95 } else { 0.82 })
        } else if cr.hovered() {
            overlay(0.24)
        } else {
            overlay(0.12)
        };
        p.rect_filled(call_r, 5.0, call_bg);
        p.text(
            call_r.center(),
            Align2::CENTER_CENTER,
            "CALL",
            bold(9.5),
            if broadcast || cr.hovered() { Color32::WHITE } else { t.text_muted },
        );
        let call_tip = if broadcast {
            if in_call { "Streaming music to voice call (click to stop)" } else { "Call stream armed — join voice to broadcast" }
        } else {
            "Stream music into active voice call"
        };
        if cr.on_hover_text(call_tip).clicked() {
            toggle_broadcast = true;
        }

        let title_area = Rect::from_min_max(pos2(left + 20.0, area.top() + 5.0), pos2(call_r.left() - 6.0, area.top() + 29.0));
        let tr = ui.interact(title_area, egui::Id::new("mp_mini_title"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let tclip = ui.painter_at(title_area);
        let title_str = if loading { format!("Loading: {}", track.title) } else { track.title.clone() };
        super::paint_text_emoji(ui, &tclip, pos2(title_area.left(), top_y), &title_str, bold(12.5), if tr.hovered() { Color32::WHITE } else { t.header_primary });
        if tr.on_hover_text(format!("{}\n{}\nClick to open Music Player", track.title, track.artist)).clicked() {
            open_popout = true;
        }

        // Row 2: Artist on left; Prev, Play/Pause, Next, Mute on right.
        let mid_y = area.top() + 41.0;
        let mut rx = right - 10.0;
        let mut mini_btn = |id: &str, glyph: &str, active: bool, tip: &str| -> bool {
            let r = Rect::from_center_size(pos2(rx, mid_y), vec2(22.0, 22.0));
            rx -= 24.0;
            let resp = ui.interact(r, egui::Id::new(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
            if resp.hovered() || active {
                p.rect_filled(r, 5.0, overlay(if active { 0.24 } else { 0.16 }));
            }
            p.text(r.center(), Align2::CENTER_CENTER, glyph, icon_font(12.0), if active || resp.hovered() { Color32::WHITE } else { t.interactive_normal });
            resp.on_hover_text(tip).clicked()
        };

        if mini_btn("mp_mini_mute", if muted || vol <= 0.01 { "\u{E74F}" } else { icon::SPEAK }, muted, if muted { "Unmute" } else { "Mute" }) {
            do_mute = true;
        }
        if mini_btn("mp_mini_next", "\u{E893}", false, "Next Track") {
            do_next = true;
        }
        if mini_btn("mp_mini_play", if paused { "\u{E768}" } else { "\u{E769}" }, !paused, if paused { "Play" } else { "Pause" }) {
            toggle_pause = true;
        }
        if mini_btn("mp_mini_prev", "\u{E892}", false, "Previous Track") {
            do_prev = true;
        }

        let artist_r = Rect::from_min_max(pos2(left, mid_y - 10.0), pos2(rx - 4.0, mid_y + 10.0));
        let aclip = ui.painter_at(artist_r);
        let sub = if let Some(err) = &self.music.last_error {
            err.clone()
        } else if loop_mode != LoopMode::Off {
            format!("{} · {}", track.artist, loop_mode.label())
        } else {
            track.artist.clone()
        };
        let sub_color = if self.music.last_error.is_some() { crate::golive::LIVE_RED } else { t.text_muted };
        aclip.text(pos2(artist_r.left(), mid_y), Align2::LEFT_CENTER, sub, FontId::proportional(11.5), sub_color);

        // Row 3: Progress bar + time (or LIVE pill).
        let bot_y = area.bottom() - 14.0;
        let el_str = format_time(elapsed.as_secs());
        let dur_secs = track.duration_secs;
        let dur_str = if track.is_live {
            "LIVE".to_string()
        } else {
            dur_secs.map(format_time).unwrap_or_else(|| "--:--".into())
        };
        let eg = p.layout_no_wrap(el_str, FontId::proportional(10.5), t.text_muted);
        let dg = p.layout_no_wrap(dur_str, FontId::proportional(10.5), if track.is_live { crate::golive::LIVE_RED } else { t.text_muted });
        let el_w = eg.size().x;
        let dur_w = dg.size().x;
        p.galley(pos2(left, bot_y - eg.size().y / 2.0), eg, t.text_muted);
        p.galley(pos2(right - dur_w, bot_y - dg.size().y / 2.0), dg, if track.is_live { crate::golive::LIVE_RED } else { t.text_muted });

        let bar_r = Rect::from_min_max(pos2(left + el_w + 8.0, bot_y - 8.0), pos2(right - dur_w - 8.0, bot_y + 8.0));
        if bar_r.width() > 24.0 {
            let track_r = Rect::from_center_size(bar_r.center(), vec2(bar_r.width(), 4.0));
            p.rect_filled(track_r, 2.0, overlay(0.22));
            let frac = if let Some(d) = dur_secs.filter(|d| *d > 0 && !track.is_live) {
                if let Some(drag) = self.music.seek_drag() {
                    drag
                } else {
                    (elapsed.as_secs_f32() / d as f32).clamp(0.0, 1.0)
                }
            } else if track.is_live {
                1.0
            } else {
                0.0
            };
            let fill_w = (track_r.width() * frac).max(0.0);
            let fill_r = Rect::from_min_size(track_r.min, vec2(fill_w, track_r.height()));
            p.rect_filled(fill_r, 2.0, if track.is_live { crate::golive::LIVE_RED } else { GREEN });
            if let Some(d) = dur_secs.filter(|d| *d > 0 && !track.is_live) {
                let sresp = ui.interact(bar_r, egui::Id::new("mp_mini_seek"), Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
                if sresp.hovered() || sresp.dragged() {
                    p.circle_filled(pos2(track_r.left() + fill_w, track_r.center().y), 5.0, Color32::WHITE);
                }
                if sresp.dragged() {
                    if let Some(pos) = sresp.interact_pointer_pos() {
                        let f = ((pos.x - track_r.left()) / track_r.width()).clamp(0.0, 1.0);
                        self.music.set_seek_drag(Some(f));
                    }
                }
                if sresp.drag_stopped() {
                    if let Some(f) = self.music.seek_drag() {
                        seek_to = Some((f * d as f32).round() as u64);
                    }
                    self.music.set_seek_drag(None);
                } else if sresp.clicked() {
                    if let Some(pos) = sresp.interact_pointer_pos() {
                        let f = ((pos.x - track_r.left()) / track_r.width()).clamp(0.0, 1.0);
                        seek_to = Some((f * d as f32).round() as u64);
                    }
                }
            }
        }

        let ctx = ui.ctx().clone();
        if toggle_pause {
            self.music.toggle_pause();
        }
        if do_prev {
            self.music.prev(&mut self.audio, ctx.clone());
        }
        if do_next {
            self.music.next(&mut self.audio, ctx.clone());
        }
        if do_stop {
            self.music.stop();
        }
        if do_mute {
            self.music.toggle_mute();
        }
        if toggle_broadcast {
            self.music.set_broadcast_to_call(!broadcast);
        }
        if let Some(secs) = seek_to {
            self.music.seek(secs, &mut self.audio, ctx);
        }
        if open_popout {
            self.music.popout_open = !self.music.popout_open;
            self.music.popout_opened_frame = self.ctx.cumulative_pass_nr();
        }
    }

    /// Floating Music Player window (YouTube Search / URL / Playlists / Local Audio).
    pub fn music_popout_ui(&mut self, ctx: &egui::Context) {
        if !self.music.popout_open {
            return;
        }
        let t = self.theme.clone();
        let screen = ctx.screen_rect();
        let pos = pos2((screen.right() - POPOUT_W - 16.0).max(screen.left() + 8.0), screen.top() + 40.0);

        let mut submit_search = false;
        let mut submit_queue = false;
        let mut pick_local = false;
        let mut play_now: Option<Track> = None;
        let mut enqueue: Option<Track> = None;
        let mut play_all: Option<Vec<Track>> = None;
        let mut queue_all: Option<Vec<Track>> = None;
        let mut toggle_fav: Option<Track> = None;
        let mut play_queue_idx: Option<usize> = None;
        let mut remove_queue_idx: Option<usize> = None;
        let mut clear_queue = false;
        let mut toggle_pause = false;
        let mut do_prev = false;
        let mut do_next = false;
        let mut do_stop = false;
        let mut toggle_loop = false;
        let mut toggle_shuffle = false;
        let mut toggle_mute = false;
        let mut toggle_broadcast = false;
        let mut trigger_tools_download = false;
        let mut close_popout = false;

        let mut search_text = std::mem::take(&mut self.music.search_input);
        let mut tab = self.music.tab;
        let mut vol_pct = self.music.volume * 100.0;
        let vol_before = vol_pct;
        let mut vol_done = false;
        let mut call_vol_pct = self.music.call_volume * 100.0;
        let call_vol_before = call_vol_pct;

        let searching = self.music.searching;
        let loading = self.music.loading;
        let paused = self.music.paused;
        let muted = self.music.muted;
        let broadcast = self.music.broadcast_to_call;
        let in_call = self.voice.is_some();
        let shuffle = self.music.shuffle;
        let loop_mode = self.music.loop_mode;
        let last_error = self.music.last_error.clone();
        let tools_missing = self.music.yt_dlp_path.is_none() || self.music.ffmpeg_path.is_none();
        let tools_state = self.music.tools_state.clone();
        let current_idx = self.music.current_index;
        let current_track = self.music.current_track().cloned();
        let results = self.music.search_results.clone();
        let queue = self.music.queue.clone();
        let favorites = self.music.favorites.clone();
        let opened = self.music.popout_opened_frame;

        let area = egui::Area::new(egui::Id::new("music_player_popout"))
            .order(Order::Foreground)
            .fixed_pos(pos)
            .constrain(true)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(t.bg_floating)
                    .rounding(10.0)
                    .stroke(Stroke::new(1.0_f32, t.border_subtle))
                    .shadow(egui::epaint::Shadow {
                        offset: vec2(0.0, 12.0),
                        blur: 24.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(100),
                    })
                    .inner_margin(Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.set_width(POPOUT_W - 24.0);
                        ui.set_height(POPOUT_H - 24.0);

                        // Header
                        let (hdr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
                        let p = ui.painter();
                        p.text(pos2(hdr.left() + 8.0, hdr.center().y), Align2::CENTER_CENTER, MUSIC_ICON, icon_font(16.0), GREEN);
                        p.text(pos2(hdr.left() + 24.0, hdr.center().y), Align2::LEFT_CENTER, "Music Player", bold(15.0), t.header_primary);
                        p.text(pos2(hdr.left() + 126.0, hdr.center().y), Align2::LEFT_CENTER, "Native · Low RAM", FontId::proportional(11.5), t.text_muted);

                        let close_r = Rect::from_center_size(pos2(hdr.right() - 12.0, hdr.center().y), vec2(24.0, 24.0));
                        let cr = ui.interact(close_r, egui::Id::new("mp_pop_close"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        if cr.hovered() {
                            p.rect_filled(close_r, 6.0, overlay(0.2));
                        }
                        p.text(close_r.center(), Align2::CENTER_CENTER, icon::CLOSE, icon_font(11.0), t.interactive_normal);
                        if cr.clicked() {
                            close_popout = true;
                        }

                        ui.add_space(8.0);

                        // Search / URL input + Queue URL/Playlist + Local files button
                        let (sbar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
                        let local_w = 62.0;
                        let queue_w = 66.0;
                        let go_w = 48.0;
                        let field_r = Rect::from_min_max(sbar.min, pos2(sbar.right() - local_w - queue_w - go_w - 18.0, sbar.bottom()));
                        let sid = egui::Id::new("mp_search_box");
                        let focused = ui.memory(|m| m.has_focus(sid));
                        ui.painter().rect(field_r, 8.0, t.bg_tertiary, Stroke::new(1.0_f32, if focused { BLURPLE } else { t.border_subtle }));
                        ui.painter().text(pos2(field_r.left() + 14.0, field_r.center().y), Align2::CENTER_CENTER, icon::SEARCH, icon_font(13.0), t.text_muted);
                        let edit_r = Rect::from_min_max(pos2(field_r.left() + 26.0, field_r.top()), pos2(field_r.right() - 6.0, field_r.bottom()));
                        let mut eui = ui.new_child(egui::UiBuilder::new().max_rect(edit_r).layout(egui::Layout::left_to_right(egui::Align::Center)));
                        let eresp = eui.add(
                            TextEdit::singleline(&mut search_text)
                                .id(sid)
                                .frame(false)
                                .hint_text(egui::RichText::new("Search YouTube or paste URL / playlist…").color(t.text_muted))
                                .font(FontId::proportional(13.0))
                                .text_color(t.text_normal)
                                .desired_width(edit_r.width()),
                        );
                        if ctx.cumulative_pass_nr() <= opened + 1 {
                            eresp.request_focus();
                        }
                        if eresp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit_search = true;
                        }

                        let go_r = Rect::from_min_size(pos2(field_r.right() + 6.0, sbar.top()), vec2(go_w, 34.0));
                        let gr = ui.interact(go_r, egui::Id::new("mp_go_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        ui.painter().rect_filled(go_r, 8.0, if gr.hovered() { BLURPLE } else { BLURPLE.gamma_multiply(0.88) });
                        ui.painter().text(go_r.center(), Align2::CENTER_CENTER, if searching { "…" } else { "Find" }, bold(12.0), Color32::WHITE);
                        if gr.on_hover_text("Search or preview playlist/video").clicked() && !searching {
                            submit_search = true;
                        }

                        let addq_r = Rect::from_min_size(pos2(go_r.right() + 6.0, sbar.top()), vec2(queue_w, 34.0));
                        let aqr = ui.interact(addq_r, egui::Id::new("mp_addq_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        ui.painter().rect_filled(addq_r, 8.0, if aqr.hovered() { GREEN } else { GREEN.gamma_multiply(0.84) });
                        ui.painter().text(addq_r.center(), Align2::CENTER_CENTER, if searching { "…" } else { "+ Queue" }, bold(11.5), Color32::WHITE);
                        if aqr.on_hover_text("Load URL or full YouTube playlist directly into the Queue").clicked() && !searching {
                            submit_queue = true;
                        }

                        let loc_r = Rect::from_min_size(pos2(addq_r.right() + 6.0, sbar.top()), vec2(local_w, 34.0));
                        let lr = ui.interact(loc_r, egui::Id::new("mp_local_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        ui.painter().rect_filled(loc_r, 8.0, if lr.hovered() { overlay(0.24) } else { overlay(0.14) });
                        ui.painter().text(loc_r.center(), Align2::CENTER_CENTER, "+ Local", bold(11.5), t.header_primary);
                        if lr.on_hover_text("Open local MP3/WAV/FLAC/OGG/M4A files").clicked() {
                            pick_local = true;
                        }

                        if let ToolsProvisionState::Downloading { label, percent } = &tools_state {
                            ui.add_space(6.0);
                            let (wr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
                            ui.painter().rect_filled(wr, 6.0, BLURPLE.gamma_multiply(0.18));
                            let frac = percent.map(|p| p as f32 / 100.0).unwrap_or(0.35);
                            let bar = Rect::from_min_max(pos2(wr.left(), wr.bottom() - 3.0), pos2(wr.left() + wr.width() * frac, wr.bottom()));
                            ui.painter().rect_filled(bar, 1.5, BLURPLE);
                            let txt = match percent {
                                Some(p) => format!("{label} {p}%"),
                                None => label.clone(),
                            };
                            ui.painter().text(pos2(wr.left() + 8.0, wr.center().y - 1.0), Align2::LEFT_CENTER, txt, FontId::proportional(11.5), t.header_primary);
                        } else if tools_missing {
                            ui.add_space(6.0);
                            let (wr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                            ui.painter().rect_filled(wr, 6.0, overlay(0.12));
                            ui.painter().text(
                                pos2(wr.left() + 8.0, wr.center().y),
                                Align2::LEFT_CENTER,
                                "Portable YouTube tools (yt-dlp & ffmpeg) needed",
                                FontId::proportional(11.5),
                                t.text_normal,
                            );
                            let btn_r = Rect::from_min_size(pos2(wr.right() - 102.0, wr.top() + 3.0), vec2(96.0, 20.0));
                            let br = ui.interact(btn_r, egui::Id::new("mp_dl_tools_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            ui.painter().rect_filled(btn_r, 5.0, if br.hovered() { GREEN } else { GREEN.gamma_multiply(0.86) });
                            ui.painter().text(btn_r.center(), Align2::CENTER_CENTER, "Download Now", bold(11.0), Color32::WHITE);
                            if br.on_hover_text("Automatically download portable yt-dlp.exe & ffmpeg.exe (no install required)").clicked() {
                                trigger_tools_download = true;
                            }
                        }
                        if let Some(err) = &last_error {
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new(err).size(11.5).color(crate::golive::LIVE_RED));
                        }

                        ui.add_space(8.0);

                        // Tabs: Search | Queue (N) | Saved (N)
                        let (trow, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
                        let tabs = [
                            (MusicTab::Search, format!("Search ({})", results.len())),
                            (MusicTab::Queue, format!("Queue ({})", queue.len())),
                            (MusicTab::Saved, format!("Saved ({})", favorites.len())),
                        ];
                        let tw = (trow.width() - 12.0) / 3.0;
                        for (i, (tb, lbl)) in tabs.into_iter().enumerate() {
                            let r = Rect::from_min_size(pos2(trow.left() + i as f32 * (tw + 6.0), trow.top()), vec2(tw, 28.0));
                            let resp = ui.interact(r, egui::Id::new(("mp_tab", i)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            let active = tab == tb;
                            ui.painter().rect_filled(r, 6.0, if active { BLURPLE } else if resp.hovered() { overlay(0.18) } else { overlay(0.1) });
                            ui.painter().text(r.center(), Align2::CENTER_CENTER, lbl, bold(12.0), if active { Color32::WHITE } else { t.text_normal });
                            if resp.clicked() {
                                tab = tb;
                            }
                        }
                        if tab == MusicTab::Queue && !queue.is_empty() {
                            ui.add_space(4.0);
                            let (qr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
                            ui.painter().text(
                                pos2(qr.left() + 4.0, qr.center().y),
                                Align2::LEFT_CENTER,
                                format!("{} track{} queued", queue.len(), if queue.len() == 1 { "" } else { "s" }),
                                FontId::proportional(11.0),
                                t.text_muted,
                            );
                            let cb = Rect::from_min_size(pos2(qr.right() - 78.0, qr.top()), vec2(78.0, 20.0));
                            let cr = ui.interact(cb, egui::Id::new("mp_clear_q"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            ui.painter().rect_filled(cb, 5.0, if cr.hovered() { crate::golive::LIVE_RED.gamma_multiply(0.8) } else { overlay(0.12) });
                            ui.painter().text(cb.center(), Align2::CENTER_CENTER, "Clear Queue", FontId::proportional(11.0), Color32::WHITE);
                            if cr.clicked() {
                                clear_queue = true;
                            }
                        } else if (tab == MusicTab::Search && !searching && !results.is_empty())
                            || (tab == MusicTab::Saved && !favorites.is_empty())
                        {
                            let list_ref = if tab == MusicTab::Search { &results } else { &favorites };
                            ui.add_space(4.0);
                            let (qr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
                            ui.painter().text(
                                pos2(qr.left() + 4.0, qr.center().y),
                                Align2::LEFT_CENTER,
                                format!("{} track{}", list_ref.len(), if list_ref.len() == 1 { "" } else { "s" }),
                                FontId::proportional(11.0),
                                t.text_muted,
                            );
                            let qa_r = Rect::from_min_size(pos2(qr.right() - 82.0, qr.top()), vec2(82.0, 22.0));
                            let qar = ui.interact(qa_r, egui::Id::new(("mp_qall", tab as u8)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            ui.painter().rect_filled(qa_r, 5.0, if qar.hovered() { overlay(0.24) } else { overlay(0.14) });
                            ui.painter().text(qa_r.center(), Align2::CENTER_CENTER, "+ Queue All", bold(11.0), t.header_primary);
                            if qar.clicked() {
                                queue_all = Some(list_ref.clone());
                            }

                            let pa_r = Rect::from_min_size(pos2(qa_r.left() - 80.0, qr.top()), vec2(74.0, 22.0));
                            let par = ui.interact(pa_r, egui::Id::new(("mp_pall", tab as u8)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            ui.painter().rect_filled(pa_r, 5.0, if par.hovered() { GREEN } else { GREEN.gamma_multiply(0.84) });
                            ui.painter().text(pa_r.center(), Align2::CENTER_CENTER, "\u{25B6} Play All", bold(11.0), Color32::WHITE);
                            if par.clicked() {
                                play_all = Some(list_ref.clone());
                            }
                        }

                        ui.add_space(6.0);

                        // Scrollable track list
                        let footer_h = 98.0;
                        let list_h = (ui.available_height() - footer_h).max(120.0);
                        ui.allocate_ui_with_layout(vec2(ui.available_width(), list_h), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ScrollArea::vertical().id_salt("mp_list_scroll").auto_shrink([false, false]).show(ui, |ui| {
                                let paint_row = |ui: &mut Ui, key: (&str, usize), track: &Track, active: bool, is_fav: bool, in_queue: bool| -> (bool, bool, bool, bool) {
                                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::click());
                                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                                    let over = ui.rect_contains_pointer(r);
                                    let bg = if active {
                                        GREEN.gamma_multiply(0.22)
                                    } else if over {
                                        overlay(0.16)
                                    } else {
                                        overlay(0.06)
                                    };
                                    ui.painter().rect_filled(r, 7.0, bg);
                                    if active {
                                        ui.painter().rect_stroke(r, 7.0, Stroke::new(1.0_f32, GREEN.gamma_multiply(0.7)));
                                    }

                                    // Buttons on right: Favorite, +Queue / Remove, Duration
                                    let mut rx = r.right() - 8.0;
                                    let del_r = Rect::from_center_size(pos2(rx - 10.0, r.center().y), vec2(22.0, 22.0));
                                    rx -= 24.0;
                                    let fav_r = Rect::from_center_size(pos2(rx - 10.0, r.center().y), vec2(22.0, 22.0));
                                    rx -= 26.0;

                                    let dur = if track.is_live {
                                        "LIVE".to_string()
                                    } else {
                                        track.duration_secs.map(format_time).unwrap_or_default()
                                    };
                                    if !dur.is_empty() {
                                        let dg = ui.painter().layout_no_wrap(dur, FontId::proportional(11.0), if track.is_live { crate::golive::LIVE_RED } else { t.text_muted });
                                        let dw = dg.size().x;
                                        ui.painter().galley(pos2(rx - dw, r.center().y - dg.size().y / 2.0), dg, t.text_muted);
                                        rx -= dw + 8.0;
                                    }

                                    let clip = ui.painter_at(Rect::from_min_max(pos2(r.left() + 8.0, r.top()), pos2(rx.max(r.left() + 40.0), r.bottom())));
                                    super::paint_text_emoji(ui, &clip, pos2(r.left() + 10.0, r.center().y - 7.0), &track.title, bold(12.5), if active { GREEN } else { t.header_primary });
                                    clip.text(pos2(r.left() + 10.0, r.center().y + 8.5), Align2::LEFT_CENTER, &track.artist, FontId::proportional(11.0), t.text_muted);

                                    let fr = ui.interact(fav_r, egui::Id::new(("mp_fav", key)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                                    ui.painter().text(fav_r.center(), Align2::CENTER_CENTER, if is_fav { "\u{E735}" } else { "\u{E734}" }, icon_font(12.5), if is_fav { Color32::from_rgb(0xf0, 0xb2, 0x32) } else { t.interactive_normal });
                                    let fav_clicked = fr.on_hover_text(if is_fav { "Remove from Saved" } else { "Save Favorite" }).clicked();

                                    let dr = ui.interact(del_r, egui::Id::new(("mp_act", key)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                                    let (glyph, tip) = if in_queue { (icon::CLOSE, "Remove from Queue") } else { ("\u{E710}", "Add to Queue") };
                                    ui.painter().text(del_r.center(), Align2::CENTER_CENTER, glyph, icon_font(11.5), if dr.hovered() { Color32::WHITE } else { t.interactive_normal });
                                    let act_clicked = dr.on_hover_text(tip).clicked();

                                    let row_clicked = resp.clicked() && !fav_clicked && !act_clicked;
                                    (row_clicked, fav_clicked, act_clicked, false)
                                };

                                match tab {
                                    MusicTab::Search => {
                                        if searching {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| ui.label(egui::RichText::new("Searching YouTube…").color(t.text_muted)));
                                        } else if results.is_empty() {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| {
                                                ui.label(egui::RichText::new("Search YouTube, paste a link/playlist, or click + Local.").size(12.5).color(t.text_muted));
                                            });
                                        } else {
                                            for (i, tr) in results.iter().enumerate() {
                                                let active = current_track.as_ref().is_some_and(|c| c.source_url == tr.source_url && c.id == tr.id);
                                                let fav = favorites.iter().any(|f| f.id == tr.id && f.source_url == tr.source_url);
                                                let (rc, fc, ac, _) = paint_row(ui, ("sr", i), tr, active, fav, false);
                                                if rc { play_now = Some(tr.clone()); }
                                                if fc { toggle_fav = Some(tr.clone()); }
                                                if ac { enqueue = Some(tr.clone()); }
                                                ui.add_space(4.0);
                                            }
                                        }
                                    }
                                    MusicTab::Queue => {
                                        if queue.is_empty() {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| ui.label(egui::RichText::new("Queue is empty.").color(t.text_muted)));
                                        } else {
                                            for (i, tr) in queue.iter().enumerate() {
                                                let active = current_idx == Some(i);
                                                let fav = favorites.iter().any(|f| f.id == tr.id && f.source_url == tr.source_url);
                                                let (rc, fc, ac, _) = paint_row(ui, ("q", i), tr, active, fav, true);
                                                if rc { play_queue_idx = Some(i); }
                                                if fc { toggle_fav = Some(tr.clone()); }
                                                if ac { remove_queue_idx = Some(i); }
                                                ui.add_space(4.0);
                                            }
                                        }
                                    }
                                    MusicTab::Saved => {
                                        if favorites.is_empty() {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| ui.label(egui::RichText::new("Star any track to save it here.").color(t.text_muted)));
                                        } else {
                                            for (i, tr) in favorites.iter().enumerate() {
                                                let active = current_track.as_ref().is_some_and(|c| c.source_url == tr.source_url && c.id == tr.id);
                                                let (rc, fc, ac, _) = paint_row(ui, ("fav", i), tr, active, true, false);
                                                if rc { play_now = Some(tr.clone()); }
                                                if fc { toggle_fav = Some(tr.clone()); }
                                                if ac { enqueue = Some(tr.clone()); }
                                                ui.add_space(4.0);
                                            }
                                        }
                                    }
                                }
                            });
                        });

                        ui.add_space(6.0);
                        // Bottom transport + local/call volume bar
                        let (bot, _) = ui.allocate_exact_size(vec2(ui.available_width(), 90.0), Sense::hover());
                        ui.painter().rect_filled(bot, 8.0, t.bg_tertiary);

                        let np_text = match &current_track {
                            Some(tr) if loading => format!("Loading: {}", tr.title),
                            Some(tr) => format!("{} — {}", tr.title, tr.artist),
                            None => "Nothing playing".into(),
                        };
                        let np_clip = ui.painter_at(Rect::from_min_max(pos2(bot.left() + 10.0, bot.top() + 4.0), pos2(bot.right() - 10.0, bot.top() + 24.0)));
                        super::paint_text_emoji(ui, &np_clip, pos2(bot.left() + 10.0, bot.top() + 14.0), &np_text, bold(12.0), t.header_primary);

                        let ctl_y = bot.top() + 39.0;
                        let mut cx = bot.left() + 20.0;
                        let mut ctl_btn = |id: &str, glyph: &str, active: bool, tip: &str| -> bool {
                            let r = Rect::from_center_size(pos2(cx, ctl_y), vec2(26.0, 26.0));
                            cx += 30.0;
                            let resp = ui.interact(r, egui::Id::new(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                            if active || resp.hovered() {
                                ui.painter().rect_filled(r, 6.0, if active { BLURPLE } else { overlay(0.18) });
                            }
                            ui.painter().text(r.center(), Align2::CENTER_CENTER, glyph, icon_font(13.0), if active || resp.hovered() { Color32::WHITE } else { t.interactive_normal });
                            resp.on_hover_text(tip).clicked()
                        };

                        if ctl_btn("mp_shuf", "\u{E8B1}", shuffle, if shuffle { "Shuffle: ON" } else { "Shuffle: OFF" }) {
                            toggle_shuffle = true;
                        }
                        if ctl_btn("mp_prev", "\u{E892}", false, "Previous") {
                            do_prev = true;
                        }
                        if ctl_btn("mp_play", if paused || current_track.is_none() { "\u{E768}" } else { "\u{E769}" }, !paused && current_track.is_some(), if paused { "Play" } else { "Pause" }) {
                            toggle_pause = true;
                        }
                        if ctl_btn("mp_next", "\u{E893}", false, "Next") {
                            do_next = true;
                        }
                        if ctl_btn("mp_loop", "\u{E8EE}", loop_mode != LoopMode::Off, loop_mode.label()) {
                            toggle_loop = true;
                        }
                        if current_track.is_some() && ctl_btn("mp_stop", "\u{E71A}", false, "Stop") {
                            do_stop = true;
                        }

                        // Mute + Local Volume slider on right
                        let mute_r = Rect::from_center_size(pos2(bot.right() - 122.0, ctl_y), vec2(24.0, 24.0));
                        let mr = ui.interact(mute_r, egui::Id::new("mp_vol_mute"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        ui.painter().text(mute_r.center(), Align2::CENTER_CENTER, if muted || vol_pct < 1.0 { "\u{E74F}" } else { icon::SPEAK }, icon_font(14.0), if muted { crate::golive::LIVE_RED } else { t.interactive_normal });
                        if mr.on_hover_text(if muted { "Unmute" } else { "Mute" }).clicked() {
                            toggle_mute = true;
                        }
                        let slider_r = Rect::from_min_max(pos2(mute_r.right() + 6.0, ctl_y - 12.0), pos2(bot.right() - 10.0, ctl_y + 12.0));
                        let (_, done) = super::voice_menu::paint_slider(ui, &t, egui::Id::new("mp_vol_slider"), slider_r, &mut vol_pct, 150.0);
                        vol_done = done;

                        // Row 3: Stream to Voice Call toggle + Call Volume slider
                        let row3_y = bot.bottom() - 17.0;
                        let call_pill = Rect::from_min_size(pos2(bot.left() + 10.0, row3_y - 11.0), vec2(142.0, 22.0));
                        let cpr = ui.interact(call_pill, egui::Id::new("mp_pop_call"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                        let call_pill_bg = if broadcast {
                            GREEN.gamma_multiply(if cpr.hovered() { 0.95 } else { 0.84 })
                        } else if cpr.hovered() {
                            overlay(0.22)
                        } else {
                            overlay(0.12)
                        };
                        ui.painter().rect_filled(call_pill, 6.0, call_pill_bg);
                        let pill_label = if broadcast {
                            if in_call { "Streaming to Call: ON" } else { "Stream to Call: Armed" }
                        } else {
                            "Stream to Call: OFF"
                        };
                        ui.painter().text(
                            call_pill.center(),
                            Align2::CENTER_CENTER,
                            pill_label,
                            bold(11.0),
                            if broadcast || cpr.hovered() { Color32::WHITE } else { t.text_normal },
                        );
                        if cpr.on_hover_text("Broadcast your music into the voice channel (works even when mic is on PTT or quiet)").clicked() {
                            toggle_broadcast = true;
                        }

                        ui.painter().text(pos2(bot.right() - 172.0, row3_y), Align2::LEFT_CENTER, "Call Vol", FontId::proportional(11.0), t.text_muted);
                        let cslider_r = Rect::from_min_max(pos2(bot.right() - 120.0, row3_y - 11.0), pos2(bot.right() - 10.0, row3_y + 11.0));
                        super::voice_menu::paint_slider(ui, &t, egui::Id::new("mp_call_vol_slider"), cslider_r, &mut call_vol_pct, 120.0);
                    });
            });

        self.music.search_input = search_text;
        self.music.tab = tab;

        if (vol_pct - vol_before).abs() > 0.1 {
            self.music.set_volume(vol_pct / 100.0);
        }
        if (call_vol_pct - call_vol_before).abs() > 0.1 {
            self.music.set_call_volume(call_vol_pct / 100.0);
        }
        if vol_done {
            self.prefs.music_volume = self.music.volume;
            crate::features::save_prefs(self.config_dir.as_deref(), &self.prefs);
        }
        if submit_search {
            let q = self.music.search_input.clone();
            self.music.search_or_load(&q, ctx.clone());
        }
        if submit_queue {
            let q = self.music.search_input.clone();
            self.music.load_with_mode(&q, UrlLoadMode::QueueAll, ctx.clone());
        }
        if pick_local {
            self.music.add_local_files(&mut self.audio, ctx.clone());
        }
        if let Some(tr) = play_now {
            self.music.play_now(tr, &mut self.audio, ctx.clone());
        }
        if let Some(tr) = enqueue {
            self.music.enqueue(tr, &mut self.audio, ctx.clone());
            self.toast("Added to music queue.", false);
        }
        if let Some(list) = play_all {
            let n = list.len();
            self.music.enqueue_all(list, true, &mut self.audio, ctx.clone());
            self.music.tab = MusicTab::Queue;
            self.toast(format!("Playing {n} track{} in queue.", if n == 1 { "" } else { "s" }), false);
        }
        if let Some(list) = queue_all {
            let n = list.len();
            self.music.enqueue_all(list, false, &mut self.audio, ctx.clone());
            self.toast(format!("Added {n} track{} to queue.", if n == 1 { "" } else { "s" }), false);
        }
        if let Some(tr) = toggle_fav {
            self.music.toggle_favorite(tr);
        }
        if let Some(i) = play_queue_idx {
            self.music.play_index(i, std::time::Duration::ZERO, &mut self.audio, ctx.clone());
        }
        if let Some(i) = remove_queue_idx {
            self.music.remove_from_queue(i, &mut self.audio, ctx.clone());
        }
        if clear_queue {
            self.music.clear_queue();
        }
        if toggle_pause {
            if self.music.current_track().is_some() {
                self.music.toggle_pause();
            } else if !self.music.queue.is_empty() {
                self.music.play_index(0, std::time::Duration::ZERO, &mut self.audio, ctx.clone());
            }
        }
        if do_prev {
            self.music.prev(&mut self.audio, ctx.clone());
        }
        if do_next {
            self.music.next(&mut self.audio, ctx.clone());
        }
        if do_stop {
            self.music.stop();
        }
        if toggle_loop {
            self.music.loop_mode = self.music.loop_mode.next();
        }
        if toggle_shuffle {
            self.music.shuffle = !self.music.shuffle;
        }
        if toggle_mute {
            self.music.toggle_mute();
        }
        if toggle_broadcast {
            self.music.set_broadcast_to_call(!broadcast);
        }
        if trigger_tools_download {
            self.music.start_portable_tools_download(ctx.clone());
        }

        let outside = ctx.cumulative_pass_nr() > opened
            && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p)));
        if close_popout || (outside && !pick_local) || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.music.popout_open = false;
        }
    }

    pub fn music_tick(&mut self, ctx: &egui::Context) {
        self.music.tick(&mut self.audio, ctx);
        let hidden = self.window_hidden || ctx.input(|i| i.viewport().minimized == Some(true));
        if self.music.is_playing() && !hidden {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }
}
