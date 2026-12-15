//! Transparent-background per-pixel-alpha Win32 layered HUD overlay.
//!
//! Replaces child OpenGL viewports on Windows so there is zero opaque black rectangle
//! background, near-zero CPU/RAM overhead (only re-rasterizes when snapshot changes),
//! true click-through while locked (`WS_EX_TRANSPARENT`), and clean dragging/buttons
//! when unlocked.

#[derive(Clone, Debug, PartialEq)]
pub struct OverlayUser {
    pub name: String,
    pub color: [u8; 3],
    pub speaking: bool,
    pub muted: bool,
    pub deafened: bool,
    pub sound_effect: Option<(String, f32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSnapshot {
    pub quality: String,
    pub viewer_names: Vec<String>,
    pub viewer_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MusicSnapshot {
    pub title: String,
    pub artist: String,
    pub paused: bool,
    pub in_call: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct PerfSnapshot {
    pub cpu_percent: f32,
    pub ram_percent: u32,
    pub app_ram_mb: u64,
    pub ping_ms: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct OverlaySnapshot {
    pub visible: bool,
    pub locked: bool,
    pub scale: f32,
    pub pos_px: Option<(i32, i32)>,
    pub perf: Option<PerfSnapshot>,
    pub live: Option<LiveSnapshot>,
    pub music: Option<MusicSnapshot>,
    pub users: Vec<OverlayUser>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCommand {
    ToggleLock,
    Hide,
    Moved(i32, i32),
}

#[cfg(windows)]
pub fn update(snapshot: OverlaySnapshot, ctx: &eframe::egui::Context) {
    win::update(snapshot, ctx);
}

#[cfg(windows)]
pub fn drain_commands() -> Vec<OverlayCommand> {
    win::drain_commands()
}

#[cfg(windows)]
pub fn shutdown() {
    win::shutdown();
}

#[cfg(not(windows))]
pub fn update(_snapshot: OverlaySnapshot, _ctx: &eframe::egui::Context) {}

#[cfg(not(windows))]
pub fn drain_commands() -> Vec<OverlayCommand> {
    Vec::new()
}

#[cfg(not(windows))]
pub fn shutdown() {}

#[cfg(windows)]
mod win {
    use super::{OverlayCommand, OverlaySnapshot};
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    #[cfg(windows)]
use std::sync::{Arc, Mutex, OnceLock};
    use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GdiFlush, SelectObject,
        SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, DT_CALCRECT,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBITMAP, HDC, HFONT, TRANSPARENT,
        ValidateRect,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowLongPtrW,
        GetWindowRect, GWL_EXSTYLE, HTCAPTION, HTCLIENT, HWND_TOPMOST, IDC_ARROW, LoadCursorW, PostMessageW,
        PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, SetWindowPos, ShowWindow, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, TranslateMessage,
        ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_LBUTTONUP,
        WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WM_APP_REFRESH: u32 = WM_APP + 42;
    const BASE_W: f32 = 308.0;

    static STARTED: AtomicBool = AtomicBool::new(false);
    static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static STATE: OnceLock<Arc<Mutex<SharedState>>> = OnceLock::new();

    #[derive(Default)]
    struct SharedState {
        snapshot: OverlaySnapshot,
        last_sent: Option<OverlaySnapshot>,
        egui_ctx: Option<eframe::egui::Context>,
        commands: Vec<OverlayCommand>,
        lock_btn: Option<[i32; 4]>,
        hide_btn: Option<[i32; 4]>,
        drag_bar_h: i32,
        locked: bool,
    }

    fn state() -> &'static Arc<Mutex<SharedState>> {
        STATE.get_or_init(|| Arc::new(Mutex::new(SharedState::default())))
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn update(snapshot: OverlaySnapshot, ctx: &eframe::egui::Context) {
        if !snapshot.visible && OVERLAY_HWND.load(Ordering::Acquire) == 0 {
            return;
        }
        if !STARTED.swap(true, Ordering::AcqRel) {
            if let Ok(mut st) = state().lock() {
                st.egui_ctx = Some(ctx.clone());
            }
            let _ = std::thread::Builder::new().name("rustcord-overlay".into()).spawn(|| unsafe { run_thread() });
        }

        let changed = if let Ok(mut st) = state().lock() {
            if st.egui_ctx.is_none() {
                st.egui_ctx = Some(ctx.clone());
            }
            if st.last_sent.as_ref() == Some(&snapshot) {
                false
            } else {
                st.last_sent = Some(snapshot.clone());
                st.snapshot = snapshot;
                true
            }
        } else {
            false
        };

        if changed {
            let hwnd = OVERLAY_HWND.load(Ordering::Acquire);
            if hwnd != 0 {
                unsafe {
                    PostMessageW(hwnd as HWND, WM_APP_REFRESH, 0, 0);
                }
            }
        }
    }

    pub fn drain_commands() -> Vec<OverlayCommand> {
        state().lock().map(|mut s| std::mem::take(&mut s.commands)).unwrap_or_default()
    }

    pub fn shutdown() {
        let hwnd = OVERLAY_HWND.swap(0, Ordering::AcqRel);
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }

    fn push_cmd(cmd: OverlayCommand) {
        if let Ok(mut st) = state().lock() {
            st.commands.push(cmd);
            if let Some(ctx) = &st.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    struct GdiCanvas {
        hdc_screen_dc: HDC,
        win_bmp: HBITMAP,
        win_bits: *mut u8,
        win_w: i32,
        win_h: i32,

        txt_dc: HDC,
        txt_bmp: HBITMAP,
        txt_bits: *mut u32,
        txt_w: i32,
        txt_h: i32,

        font_bold: HFONT,
        font_reg: HFONT,
        font_small: HFONT,
        font_scale_q: u32,
    }

    impl GdiCanvas {
        unsafe fn new() -> Self {
            let hdc_screen_dc = CreateCompatibleDC(std::ptr::null_mut());
            let txt_dc = CreateCompatibleDC(std::ptr::null_mut());
            SetBkMode(txt_dc, TRANSPARENT as i32);
            SetTextColor(txt_dc, 0x00FF_FFFF as COLORREF);
            Self {
                hdc_screen_dc,
                win_bmp: std::ptr::null_mut(),
                win_bits: std::ptr::null_mut(),
                win_w: 0,
                win_h: 0,
                txt_dc,
                txt_bmp: std::ptr::null_mut(),
                txt_bits: std::ptr::null_mut(),
                txt_w: 0,
                txt_h: 0,
                font_bold: std::ptr::null_mut(),
                font_reg: std::ptr::null_mut(),
                font_small: std::ptr::null_mut(),
                font_scale_q: 0,
            }
        }

        unsafe fn ensure_fonts(&mut self, scale: f32) {
            let q = (scale * 100.0).round() as u32;
            if self.font_scale_q == q && !self.font_bold.is_null() {
                return;
            }
            for f in [&mut self.font_bold, &mut self.font_reg, &mut self.font_small] {
                if !f.is_null() {
                    DeleteObject(*f as _);
                    *f = std::ptr::null_mut();
                }
            }
            let face = wide("Segoe UI");
            let make = |px: f32, weight: i32| -> HFONT {
                CreateFontW(
                    -(px * scale).round() as i32,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    1,   // DEFAULT_CHARSET
                    0,   // OUT_DEFAULT_PRECIS
                    0,   // CLIP_DEFAULT_PRECIS
                    4,   // ANTIALIASED_QUALITY (clean grayscale alpha, no ClearType fringing)
                    0,   // DEFAULT_PITCH
                    face.as_ptr(),
                )
            };
            self.font_bold = make(13.0, 700);
            self.font_reg = make(12.5, 500);
            self.font_small = make(11.0, 600);
            self.font_scale_q = q;
        }

        unsafe fn ensure_win_dib(&mut self, w: i32, h: i32) -> bool {
            if self.win_w == w && self.win_h == h && !self.win_bmp.is_null() {
                return true;
            }
            if !self.win_bmp.is_null() {
                DeleteObject(self.win_bmp as _);
                self.win_bmp = std::ptr::null_mut();
                self.win_bits = std::ptr::null_mut();
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(self.hdc_screen_dc, &bmi, DIB_RGB_COLORS, &mut ptr, std::ptr::null_mut(), 0);
            if bmp.is_null() || ptr.is_null() {
                return false;
            }
            SelectObject(self.hdc_screen_dc, bmp as _);
            self.win_bmp = bmp;
            self.win_bits = ptr as *mut u8;
            self.win_w = w;
            self.win_h = h;
            true
        }

        unsafe fn ensure_txt_dib(&mut self, w: i32, h: i32) -> bool {
            if w <= self.txt_w && h <= self.txt_h && !self.txt_bmp.is_null() {
                return true;
            }
            let nw = w.max(self.txt_w).max(256);
            let nh = h.max(self.txt_h).max(48);
            if !self.txt_bmp.is_null() {
                DeleteObject(self.txt_bmp as _);
                self.txt_bmp = std::ptr::null_mut();
                self.txt_bits = std::ptr::null_mut();
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: nw,
                    biHeight: -nh,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(self.txt_dc, &bmi, DIB_RGB_COLORS, &mut ptr, std::ptr::null_mut(), 0);
            if bmp.is_null() || ptr.is_null() {
                return false;
            }
            SelectObject(self.txt_dc, bmp as _);
            self.txt_bmp = bmp;
            self.txt_bits = ptr as *mut u32;
            self.txt_w = nw;
            self.txt_h = nh;
            true
        }

        unsafe fn measure_text(&mut self, text: &str, font: HFONT) -> i32 {
            if text.is_empty() {
                return 0;
            }
            SelectObject(self.txt_dc, font as _);
            let wtext = wide(text);
            let mut rc = RECT { left: 0, top: 0, right: 2048, bottom: 128 };
            DrawTextW(
                self.txt_dc,
                wtext.as_ptr(),
                -1,
                &mut rc,
                DT_CALCRECT | DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
            );
            rc.right.max(0)
        }

        #[allow(clippy::too_many_arguments)]
        unsafe fn draw_text(
            &mut self,
            pixmap: &mut Pixmap,
            x: i32,
            y: i32,
            max_w: i32,
            h: i32,
            text: &str,
            font: HFONT,
            rgba: [u8; 4],
        ) {
            if text.is_empty() || max_w <= 2 || h <= 2 || rgba[3] == 0 {
                return;
            }
            let pw = pixmap.width() as i32;
            let ph = pixmap.height() as i32;
            let cw = max_w.min(pw - x);
            let ch = h.min(ph - y);
            if cw <= 0 || ch <= 0 || !self.ensure_txt_dib(cw, ch) {
                return;
            }
            // Clear only the scratch slice we draw into.
            for row in 0..ch {
                let row_ptr = self.txt_bits.add((row * self.txt_w) as usize);
                std::ptr::write_bytes(row_ptr, 0, cw as usize);
            }
            SelectObject(self.txt_dc, font as _);
            let wtext = wide(text);
            let mut rc = RECT { left: 0, top: 0, right: cw, bottom: ch };
            DrawTextW(
                self.txt_dc,
                wtext.as_ptr(),
                -1,
                &mut rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            GdiFlush();

            let dst_data = pixmap.data_mut();
            let stride = self.txt_w as usize;
            let ta = rgba[3] as u32;
            let tr = rgba[0] as u32;
            let tg = rgba[1] as u32;
            let tb = rgba[2] as u32;

            for row in 0..ch {
                let dy = y + row;
                if dy < 0 || dy >= ph {
                    continue;
                }
                let src_row = std::slice::from_raw_parts(self.txt_bits.add(row as usize * stride), cw as usize);
                for (col, &px) in src_row.iter().enumerate() {
                    if px == 0 {
                        continue;
                    }
                    let dx = x + col as i32;
                    if dx < 0 || dx >= pw {
                        continue;
                    }
                    let r = (px >> 16) & 0xFF;
                    let g = (px >> 8) & 0xFF;
                    let b = px & 0xFF;
                    let cov = r.max(g).max(b);
                    if cov == 0 {
                        continue;
                    }
                    let src_a = (cov * ta + 127) / 255;
                    if src_a == 0 {
                        continue;
                    }
                    let sr = (tr * src_a + 127) / 255;
                    let sg = (tg * src_a + 127) / 255;
                    let sb = (tb * src_a + 127) / 255;
                    let inv = 255 - src_a;
                    let i = (dy as usize * pw as usize + dx as usize) * 4;
                    dst_data[i] = (sr + (dst_data[i] as u32 * inv + 127) / 255).min(255) as u8;
                    dst_data[i + 1] = (sg + (dst_data[i + 1] as u32 * inv + 127) / 255).min(255) as u8;
                    dst_data[i + 2] = (sb + (dst_data[i + 2] as u32 * inv + 127) / 255).min(255) as u8;
                    dst_data[i + 3] = (src_a + (dst_data[i + 3] as u32 * inv + 127) / 255).min(255) as u8;
                }
            }
        }
    }

    impl Drop for GdiCanvas {
        fn drop(&mut self) {
            unsafe {
                for f in [self.font_bold, self.font_reg, self.font_small] {
                    if !f.is_null() {
                        DeleteObject(f as _);
                    }
                }
                if !self.win_bmp.is_null() {
                    DeleteObject(self.win_bmp as _);
                }
                if !self.txt_bmp.is_null() {
                    DeleteObject(self.txt_bmp as _);
                }
                if !self.hdc_screen_dc.is_null() {
                    DeleteDC(self.hdc_screen_dc);
                }
                if !self.txt_dc.is_null() {
                    DeleteDC(self.txt_dc);
                }
            }
        }
    }

    fn round_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
        let k = r * 0.55228475;
        let mut pb = PathBuilder::new();
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
        pb.line_to(x, y + r);
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
        pb.close();
        pb.finish()
    }

    fn fill_rr(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, rgba: [u8; 4]) {
        if let Some(path) = round_rect_path(x, y, w, h, r) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
            paint.anti_alias = true;
            pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    fn stroke_rr(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, rgba: [u8; 4]) {
        if let Some(path) = round_rect_path(x, y, w, h, r) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
            paint.anti_alias = true;
            let stroke = Stroke { width, ..Default::default() };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, rgba: [u8; 4]) {
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
            paint.anti_alias = true;
            pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    fn stroke_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, width: f32, rgba: [u8; 4]) {
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
            paint.anti_alias = true;
            let stroke = Stroke { width, ..Default::default() };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    unsafe fn render_and_present(hwnd: HWND, canvas: &mut GdiCanvas, snap: &OverlaySnapshot) {
        if !snap.visible {
            ShowWindow(hwnd, SW_HIDE);
            return;
        }
        let s = snap.scale.clamp(1.0, 3.0);
        canvas.ensure_fonts(s);

        // Update click-through ex-style cleanly when lock changes.
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let has_trans = (cur_ex & (WS_EX_TRANSPARENT as isize)) != 0;
        if snap.locked != has_trans {
            let next_ex = if snap.locked {
                cur_ex | (WS_EX_TRANSPARENT as isize)
            } else {
                cur_ex & !(WS_EX_TRANSPARENT as isize)
            };
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }

        let px = |dp: f32| -> f32 { dp * s };
        let ipx = |dp: f32| -> i32 { (dp * s).round() as i32 };

        // Compute dynamic height from active sections.
        let mut h_dp = 8.0_f32;
        if !snap.locked {
            h_dp += 28.0;
        }
        if snap.perf.is_some() {
            h_dp += 24.0;
        }
        if let Some(live) = &snap.live {
            h_dp += 24.0;
            if !live.viewer_names.is_empty() {
                h_dp += 20.0;
            }
        }
        if snap.music.is_some() {
            h_dp += 24.0;
        }
        if snap.users.is_empty() {
            if !snap.locked {
                h_dp += 22.0;
            }
        } else {
            h_dp += snap.users.len() as f32 * 26.0 + (snap.users.len().saturating_sub(1)) as f32 * 4.0;
        }
        h_dp = h_dp.max(if !snap.locked { 60.0 } else { 24.0 });

        let w = ipx(BASE_W).max(64);
        let h = ipx(h_dp).max(24);
        let Some(mut pixmap) = Pixmap::new(w as u32, h as u32) else { return };

        let pad = px(6.0);
        let inner_w = w as f32 - pad * 2.0;
        let mut y = px(4.0);

        // Store hit regions for unlocked interactions.
        let mut lock_btn = None;
        let mut hide_btn = None;
        let drag_bar_h = if snap.locked { 0 } else { ipx(30.0) };

        if !snap.locked {
            fill_rr(&mut pixmap, 1.0, 1.0, w as f32 - 2.0, h as f32 - 2.0, px(10.0), [16, 18, 22, 210]);
            stroke_rr(&mut pixmap, 1.0, 1.0, w as f32 - 2.0, h as f32 - 2.0, px(10.0), px(1.5), [88, 101, 242, 220]);

            let bar_h = px(24.0);
            fill_rr(&mut pixmap, pad, y, inner_w, bar_h, px(6.0), [32, 35, 42, 225]);
            canvas.draw_text(
                &mut pixmap,
                (pad + px(8.0)) as i32,
                y as i32,
                ipx(165.0),
                bar_h as i32,
                "HUD Unlocked · Drag",
                canvas.font_bold,
                [235, 237, 240, 255],
            );

            let hb_x = (w as f32 - pad - px(24.0)) as i32;
            let hb_w = ipx(22.0);
            let hb_y = (y + px(2.0)) as i32;
            let hb_h = ipx(20.0);
            fill_rr(&mut pixmap, hb_x as f32, hb_y as f32, hb_w as f32, hb_h as f32, px(5.0), [218, 55, 60, 200]);
            canvas.draw_text(&mut pixmap, hb_x + ipx(6.0), hb_y, hb_w, hb_h, "X", canvas.font_bold, [255, 255, 255, 255]);
            hide_btn = Some([hb_x, hb_y, hb_x + hb_w, hb_y + hb_h]);

            let lb_w = ipx(46.0);
            let lb_x = hb_x - lb_w - ipx(4.0);
            fill_rr(&mut pixmap, lb_x as f32, hb_y as f32, lb_w as f32, hb_h as f32, px(5.0), [88, 101, 242, 235]);
            canvas.draw_text(&mut pixmap, lb_x + ipx(7.0), hb_y, lb_w, hb_h, "Lock", canvas.font_bold, [255, 255, 255, 255]);
            lock_btn = Some([lb_x, hb_y, lb_x + lb_w, hb_y + hb_h]);

            y += px(28.0);
        }

        if let Ok(mut st) = state().lock() {
            st.locked = snap.locked;
            st.lock_btn = lock_btn;
            st.hide_btn = hide_btn;
            st.drag_bar_h = drag_bar_h;
        }

        // Resource monitor pill: CPU%, RAM%, RustCord RAM MB, Voice Ping
        if let Some(perf) = &snap.perf {
            let ph = px(20.0);
            let mut label = format!("CPU {:>2.0}%  ·  RAM {}%  ·  {} MB", perf.cpu_percent, perf.ram_percent, perf.app_ram_mb);
            if let Some(ms) = perf.ping_ms {
                label.push_str(&format!("  ·  {}ms", ms));
            }
            let tw = canvas.measure_text(&label, canvas.font_small) as f32;
            let pill_w = (tw + px(18.0)).min(inner_w);
            fill_rr(&mut pixmap, pad, y, pill_w, ph, px(6.0), [16, 18, 22, 185]);
            let dot_col = if perf.cpu_percent > 85.0 { [242, 63, 67, 255] } else { [35, 165, 90, 255] };
            fill_circle(&mut pixmap, pad + px(7.0), y + ph * 0.5, px(3.0), dot_col);
            canvas.draw_text(
                &mut pixmap,
                (pad + px(13.0)) as i32,
                y as i32,
                (pill_w - px(16.0)) as i32,
                ph as i32,
                &label,
                canvas.font_small,
                [210, 214, 220, 255],
            );
            y += px(24.0);
        }

        // Go Live pill + Who is watching
        if let Some(live) = &snap.live {
            let lh = px(20.0);
            let badge_w = px(36.0);
            fill_rr(&mut pixmap, pad, y, badge_w, lh, px(5.0), [242, 63, 67, 235]);
            canvas.draw_text(&mut pixmap, (pad + px(6.0)) as i32, y as i32, badge_w as i32, lh as i32, "LIVE", canvas.font_small, [255, 255, 255, 255]);

            let info = if live.viewer_count == 1 {
                format!("{}  ·  1 viewer", live.quality)
            } else {
                format!("{}  ·  {} viewers", live.quality, live.viewer_count)
            };
            let iw = canvas.measure_text(&info, canvas.font_small) as f32;
            let ipill_w = (iw + px(14.0)).min(inner_w - badge_w - px(4.0));
            fill_rr(&mut pixmap, pad + badge_w + px(4.0), y, ipill_w, lh, px(5.0), [16, 18, 22, 185]);
            canvas.draw_text(
                &mut pixmap,
                (pad + badge_w + px(11.0)) as i32,
                y as i32,
                (ipill_w - px(10.0)) as i32,
                lh as i32,
                &info,
                canvas.font_small,
                [235, 237, 240, 255],
            );
            y += px(24.0);

            if !live.viewer_names.is_empty() {
                let vw_h = px(17.0);
                let mut names = live.viewer_names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                if live.viewer_names.len() > 4 {
                    names.push_str(&format!(" +{}", live.viewer_names.len() - 4));
                }
                let txt = format!("Watching: {names}");
                let tw = canvas.measure_text(&txt, canvas.font_small) as f32;
                let pw_box = (tw + px(14.0)).min(inner_w);
                fill_rr(&mut pixmap, pad, y, pw_box, vw_h, px(5.0), [24, 27, 34, 185]);
                canvas.draw_text(
                    &mut pixmap,
                    (pad + px(7.0)) as i32,
                    y as i32,
                    (pw_box - px(10.0)) as i32,
                    vw_h as i32,
                    &txt,
                    canvas.font_small,
                    [168, 210, 255, 255],
                );
                y += px(20.0);
            }
        }

        // Now Playing Music pill
        if let Some(music) = &snap.music {
            let mh = px(20.0);
            let tag = if music.in_call { "CALL" } else if music.paused { "PAUSED" } else { "MUSIC" };
            let tag_bg = if music.in_call {
                [35, 165, 90, 235]
            } else if music.paused {
                [130, 134, 145, 210]
            } else {
                [88, 101, 242, 225]
            };
            let tag_w = canvas.measure_text(tag, canvas.font_small) as f32 + px(10.0);
            fill_rr(&mut pixmap, pad, y, tag_w, mh, px(5.0), tag_bg);
            canvas.draw_text(&mut pixmap, (pad + px(5.0)) as i32, y as i32, tag_w as i32, mh as i32, tag, canvas.font_small, [255, 255, 255, 255]);

            let title = if music.artist.is_empty() {
                music.title.clone()
            } else {
                format!("{} — {}", music.title, music.artist)
            };
            let mw = (canvas.measure_text(&title, canvas.font_small) as f32 + px(12.0)).min(inner_w - tag_w - px(4.0));
            fill_rr(&mut pixmap, pad + tag_w + px(4.0), y, mw, mh, px(5.0), [16, 18, 22, 185]);
            canvas.draw_text(
                &mut pixmap,
                (pad + tag_w + px(10.0)) as i32,
                y as i32,
                (mw - px(10.0)) as i32,
                mh as i32,
                &title,
                canvas.font_small,
                [235, 237, 240, 255],
            );
            y += px(24.0);
        }

        // Voice participants + Speaking rings + Soundboard authors
        if snap.users.is_empty() && !snap.locked {
            canvas.draw_text(
                &mut pixmap,
                (pad + px(4.0)) as i32,
                y as i32,
                inner_w as i32,
                ipx(20.0),
                "No active speakers",
                canvas.font_small,
                [160, 164, 172, 220],
            );
        } else {
            let row_h = px(24.0);
            let av_r = px(10.5);
            for u in &snap.users {
                let cx = pad + px(12.0);
                let cy = y + row_h * 0.5;
                fill_circle(&mut pixmap, cx, cy, av_r, [u.color[0], u.color[1], u.color[2], 245]);
                if u.speaking {
                    stroke_circle(&mut pixmap, cx, cy, av_r + px(1.0), px(2.0), [35, 165, 90, 255]);
                } else {
                    stroke_circle(&mut pixmap, cx, cy, av_r, px(1.0), [15, 17, 21, 180]);
                }
                let initial: String = u.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
                canvas.draw_text(
                    &mut pixmap,
                    (cx - px(4.5)) as i32,
                    (cy - px(9.0)) as i32,
                    ipx(12.0),
                    ipx(18.0),
                    &initial,
                    canvas.font_small,
                    [255, 255, 255, 255],
                );

                // Name pill hugging username width
                let badge = if u.deafened { Some("DEAF") } else if u.muted { Some("MUTE") } else { None };
                let name_x = pad + px(27.0);
                let name_tw = canvas.measure_text(&u.name, canvas.font_bold) as f32;
                let badge_extra = badge.map_or(0.0, |_| px(36.0));
                let has_fx = u.sound_effect.is_some();
                let max_pill = if has_fx { inner_w * 0.52 } else { inner_w - px(28.0) };
                let pill_w = (name_tw + px(14.0) + badge_extra).min(max_pill).max(px(46.0));
                let pill_alpha = if u.speaking { 205 } else { 155 };
                fill_rr(&mut pixmap, name_x, y + px(2.0), pill_w, px(20.0), px(6.0), [16, 18, 22, pill_alpha]);
                if u.speaking {
                    stroke_rr(&mut pixmap, name_x, y + px(2.0), pill_w, px(20.0), px(6.0), px(1.0), [35, 165, 90, 170]);
                }

                let name_col = if u.speaking { [255, 255, 255, 255] } else { [215, 218, 224, 240] };
                canvas.draw_text(
                    &mut pixmap,
                    (name_x + px(7.0)) as i32,
                    (y + px(2.0)) as i32,
                    (pill_w - px(10.0) - badge_extra) as i32,
                    ipx(20.0),
                    &u.name,
                    canvas.font_bold,
                    name_col,
                );
                if let Some(b) = badge {
                    canvas.draw_text(
                        &mut pixmap,
                        (name_x + pill_w - px(34.0)) as i32,
                        (y + px(2.0)) as i32,
                        ipx(32.0),
                        ipx(20.0),
                        b,
                        canvas.font_small,
                        [242, 63, 67, 255],
                    );
                }

                // Soundboard pill triggered by this user
                if let Some((fx_name, alpha)) = &u.sound_effect {
                    let fx_x = name_x + pill_w + px(4.0);
                    let avail = (w as f32 - pad - fx_x).max(0.0);
                    if avail >= px(32.0) {
                        let a8 = (alpha.clamp(0.0, 1.0) * 235.0).round() as u8;
                        let ta8 = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
                        let tw = canvas.measure_text(fx_name, canvas.font_small) as f32;
                        let fx_w = (tw + px(14.0)).min(avail);
                        fill_rr(&mut pixmap, fx_x, y + px(2.0), fx_w, px(20.0), px(6.0), [88, 101, 242, a8]);
                        canvas.draw_text(
                            &mut pixmap,
                            (fx_x + px(7.0)) as i32,
                            (y + px(2.0)) as i32,
                            (fx_w - px(10.0)) as i32,
                            ipx(20.0),
                            fx_name,
                            canvas.font_small,
                            [255, 255, 255, ta8],
                        );
                    }
                }
                y += px(26.0 + 4.0);
            }
        }

        if !canvas.ensure_win_dib(w, h) {
            return;
        }
        // Convert premultiplied RGBA -> premultiplied BGRA for UpdateLayeredWindow.
        let src = pixmap.data();
        let dst = std::slice::from_raw_parts_mut(canvas.win_bits, (w * h * 4) as usize);
        for (sp, dp) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            dp[0] = sp[2]; // B
            dp[1] = sp[1]; // G
            dp[2] = sp[0]; // R
            dp[3] = sp[3]; // A
        }

        let mut rc: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut rc);
        let (dx, dy) = snap.pos_px.unwrap_or((rc.left, rc.top));
        let mut pt_dst = POINT { x: dx, y: dy };
        let mut pt_src = POINT { x: 0, y: 0 };
        let mut sz = SIZE { cx: w, cy: h };
        let mut blend = BLENDFUNCTION {
            BlendOp: 0, // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(hwnd, HWND_TOPMOST, dx, dy, w, h, SWP_NOACTIVATE);
        UpdateLayeredWindow(
            hwnd,
            std::ptr::null_mut(),
            &mut pt_dst,
            &mut sz,
            canvas.hdc_screen_dc,
            &mut pt_src,
            0,
            &mut blend,
            ULW_ALPHA,
        );
    }

    static CANVAS_PTR: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_APP_REFRESH => {
                let snap = state().lock().map(|s| s.snapshot.clone()).unwrap_or_default();
                let ptr = CANVAS_PTR.load(Ordering::Acquire) as *mut GdiCanvas;
                if !ptr.is_null() {
                    render_and_present(hwnd, &mut *ptr, &snap);
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                ValidateRect(hwnd, std::ptr::null());
                0
            }
            WM_NCHITTEST => {
                let sx = (lp & 0xFFFF) as i16 as i32;
                let sy = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let mut rc: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut rc);
                let cx = sx - rc.left;
                let cy = sy - rc.top;
                if let Ok(st) = state().lock() {
                    if !st.locked {
                        let in_rect = |r: [i32; 4]| cx >= r[0] && cx <= r[2] && cy >= r[1] && cy <= r[3];
                        if st.lock_btn.is_some_and(in_rect) || st.hide_btn.is_some_and(in_rect) {
                            return HTCLIENT as LRESULT;
                        }
                        if cy >= 0 && cy <= st.drag_bar_h {
                            return HTCAPTION as LRESULT;
                        }
                    }
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_LBUTTONUP => {
                let cx = (lp & 0xFFFF) as i16 as i32;
                let cy = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let hit = state().lock().ok().and_then(|st| {
                    let in_rect = |r: [i32; 4]| cx >= r[0] && cx <= r[2] && cy >= r[1] && cy <= r[3];
                    if st.lock_btn.is_some_and(in_rect) {
                        Some(OverlayCommand::ToggleLock)
                    } else if st.hide_btn.is_some_and(in_rect) {
                        Some(OverlayCommand::Hide)
                    } else {
                        None
                    }
                });
                if let Some(cmd) = hit {
                    push_cmd(cmd);
                }
                0
            }
            WM_EXITSIZEMOVE => {
                let mut rc: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut rc);
                push_cmd(OverlayCommand::Moved(rc.left, rc.top));
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                OVERLAY_HWND.store(0, Ordering::Release);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    unsafe fn run_thread() {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = wide("RustCordOverlayHudClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);

        let initial = state().lock().map(|s| s.snapshot.clone()).unwrap_or_default();
        let (x, y) = initial.pos_px.unwrap_or((20, 20));
        let title = wide("RustCord Overlay");
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            x,
            y,
            308,
            120,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            STARTED.store(false, Ordering::Release);
            return;
        }
        OVERLAY_HWND.store(hwnd as isize, Ordering::Release);

        let mut canvas = Box::new(GdiCanvas::new());
        let canvas_raw = &mut *canvas as *mut GdiCanvas;
        CANVAS_PTR.store(canvas_raw as isize, Ordering::Release);

        render_and_present(hwnd, &mut *canvas_raw, &initial);

        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        CANVAS_PTR.store(0, Ordering::Release);
        drop(canvas);
        STARTED.store(false, Ordering::Release);
    }
}
