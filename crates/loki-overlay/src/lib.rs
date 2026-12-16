//! Loki's orb as a desktop overlay: small, transparent, always on top of
//! every app, click-through, never takes focus, not in the taskbar or
//! Alt+Tab. Drawn in software (see `render.rs`) into a per-pixel-alpha
//! layered window at ~30 fps.
//!
//! ```no_run
//! let o = loki_overlay::Overlay::start(Default::default()).unwrap();
//! o.state("listening", Some("open notepad"));
//! ```

pub mod render;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct OverlayConfig {
    /// Orb diameter in logical pixels (scaled for DPI).
    pub size: u32,
    /// Distance from the top of the screen.
    pub top: i32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self { size: 96, top: 4 }
    }
}

#[derive(Default)]
struct Shared {
    state: String,
    caption: String,
    caption_until: Option<Instant>,
    level: Option<f32>,
    quit: bool,
}

#[derive(Clone)]
pub struct Overlay {
    shared: Arc<Mutex<Shared>>,
}

impl Overlay {
    pub fn start(cfg: OverlayConfig) -> anyhow::Result<Self> {
        let shared = Arc::new(Mutex::new(Shared { state: "idle".into(), ..Default::default() }));
        #[cfg(windows)]
        {
            let s = shared.clone();
            let (ok_tx, ok_rx) = std::sync::mpsc::channel();
            std::thread::Builder::new().name("loki-overlay".into()).spawn(move || {
                if let Err(e) = win::run(cfg, s, &ok_tx) {
                    let _ = ok_tx.send(Err(e.to_string()));
                }
            })?;
            ok_rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow::anyhow!("overlay didn't start"))?.map_err(anyhow::Error::msg)?;
        }
        Ok(Self { shared })
    }

    /// Set the state; `text` shows as a caption under the orb.
    pub fn state(&self, state: &str, text: Option<&str>) {
        let mut s = self.shared.lock().unwrap();
        s.state = state.to_string();
        if let Some(t) = text {
            s.caption = t.to_string();
            s.caption_until = if state == "confirm" { None } else { Some(Instant::now() + caption_time(t)) };
        }
    }

    pub fn caption(&self, text: &str) {
        let mut s = self.shared.lock().unwrap();
        s.caption = text.to_string();
        s.caption_until = Some(Instant::now() + caption_time(text));
    }

    pub fn level(&self, v: Option<f32>) {
        self.shared.lock().unwrap().level = v;
    }

    pub fn close(&self) {
        self.shared.lock().unwrap().quit = true;
    }
}

fn caption_time(t: &str) -> Duration {
    Duration::from_millis(2500 + 60 * t.chars().count() as u64).min(Duration::from_secs(12))
}

#[cfg(windows)]
mod win {
    use super::*;
    use crate::render::{self, Orb};
    use windows::core::w;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// Text rendered once with GDI, kept as a coverage mask.
    struct TextMask {
        text: String,
        w: usize,
        h: usize,
        cov: Vec<f32>,
        /// Inked columns (for the backing pill).
        x0: usize,
        x1: usize,
    }

    unsafe fn text_mask(text: &str, w: usize, h: usize, px: i32, weight: i32) -> TextMask {
        let mut cov = vec![0f32; w * h];
        let (mut x0, mut x1) = (w, 0);
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if let Ok(dib) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                let old = SelectObject(dc, dib.into());
                std::ptr::write_bytes(bits as *mut u8, 0, w * h * 4);
                let font = CreateFontW(-px, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
                let oldf = SelectObject(dc, font.into());
                SetTextColor(dc, COLORREF(0x00FF_FFFF));
                SetBkMode(dc, TRANSPARENT);
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                let mut rc = RECT { left: 4, top: 0, right: w as i32 - 4, bottom: h as i32 };
                DrawTextW(dc, &mut wide, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                let px = std::slice::from_raw_parts(bits as *const u32, w * h);
                for (i, p) in px.iter().enumerate() {
                    // ClearType subpixels → plain coverage (average of the three).
                    let c = ((p >> 16 & 0xff) + (p >> 8 & 0xff) + (p & 0xff)) as f32 / 765.0;
                    cov[i] = c;
                    if c > 0.05 {
                        x0 = x0.min(i % w);
                        x1 = x1.max(i % w);
                    }
                }
                SelectObject(dc, oldf);
                let _ = DeleteObject(font.into());
                SelectObject(dc, old);
                let _ = DeleteObject(dib.into());
            }
            let _ = DeleteDC(dc);
        }
        TextMask { text: text.to_string(), w, h, cov, x0, x1 }
    }

    fn blit_text(buf: &mut [[f32; 4]], bw: usize, m: &TextMask, oy: usize, col: [f32; 3], a: f32, pill: bool) {
        if pill && m.x1 > m.x0 {
            // Dark rounded backing so the text reads on any wallpaper or app.
            let (px0, px1) = (m.x0.saturating_sub(10) as f32, (m.x1 + 10).min(m.w - 1) as f32);
            let r = m.h as f32 / 2.0;
            for y in 0..m.h {
                for x in px0 as usize..=px1 as usize {
                    let cx = (x as f32).clamp(px0 + r, (px1 - r).max(px0 + r));
                    let d = ((x as f32 - cx).powi(2) + (y as f32 + 0.5 - r).powi(2)).sqrt();
                    let cov = (r - d).clamp(0.0, 1.0) * 0.55 * a;
                    let p = &mut buf[(oy + y) * bw + x];
                    p[3] = p[3] + cov * (1.0 - p[3]);
                    for c in 0..3 {
                        p[c] *= 1.0 - cov;
                    }
                }
            }
        }
        for y in 0..m.h {
            for x in 0..m.w.min(bw) {
                let c = m.cov[y * m.w + x] * a;
                if c > 0.0 {
                    let p = &mut buf[(oy + y) * bw + x];
                    for k in 0..3 {
                        p[k] = p[k] * (1.0 - c) + col[k] * c;
                    }
                    p[3] = p[3] + c * (1.0 - p[3]);
                }
            }
        }
    }

    pub fn run(cfg: OverlayConfig, shared: Arc<Mutex<Shared>>, ok: &std::sync::mpsc::Sender<Result<(), String>>) -> windows::core::Result<()> {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let scale = GetDpiForSystem() as f32 / 96.0;
            let orb_px = (cfg.size as f32 * scale) as usize;
            let w = (orb_px as f32 * 3.4) as usize;
            let label_h = (13.0 * scale) as usize;
            let cap_h = (22.0 * scale) as usize;
            let h = orb_px + label_h + cap_h + (6.0 * scale) as usize;
            let sw = GetSystemMetrics(SM_CXSCREEN);
            let x = (sw - w as i32) / 2;
            let y = (cfg.top as f32 * scale) as i32;

            let hinst = GetModuleHandleW(None)?;
            unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
                match m {
                    // Never accept activation or mouse input.
                    WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                    WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
                    _ => unsafe { DefWindowProcW(h, m, wp, lp) },
                }
            }
            let class = w!("LokiOrbOverlay");
            let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst.into(), lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Loki Orb"),
                WS_POPUP,
                x,
                y,
                w as i32,
                h as i32,
                None,
                None,
                Some(hinst.into()),
                None,
            )?;

            // Frame DIB.
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            SelectObject(mem, dib.into());
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, w * h);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(Some(hwnd), 1, 33, None);
            let _ = ok.send(Ok(()));

            let mut orb = Orb::default();
            let mut frame = vec![[0f32; 4]; w * h];
            let mut label: Option<TextMask> = None;
            let mut cap: Option<TextMask> = None;
            let mut last = Instant::now();
            let mut topmost_at = Instant::now();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message != WM_TIMER {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    continue;
                }
                let (state, caption, level, quit) = {
                    let mut s = shared.lock().unwrap();
                    if s.caption_until.is_some_and(|t| Instant::now() > t) {
                        s.caption.clear();
                        s.caption_until = None;
                    }
                    (s.state.clone(), s.caption.clone(), s.level, s.quit)
                };
                if quit {
                    break;
                }
                let dt = last.elapsed().as_secs_f32().min(0.1);
                last = Instant::now();
                frame.iter_mut().for_each(|p| *p = [0.0; 4]);
                let r = orb_px as f32 * 0.47;
                let sim = match state.as_str() {
                    "speaking" => 0.3 + 0.3 * (last.elapsed().as_secs_f32() * 0.0 + orb_angle_wobble()).abs(),
                    _ => 0.0,
                };
                orb.draw(&mut frame, w, h, w as f32 / 2.0, orb_px as f32 / 2.0, r, &state, level.unwrap_or(sim), dt);

                let lab = render::label(&state);
                if label.as_ref().is_none_or(|m| m.text != lab) {
                    label = Some(text_mask(lab, w, label_h, (9.5 * scale) as i32, 600));
                }
                let tint = render::look(&state).tint;
                blit_text(&mut frame, w, label.as_ref().unwrap(), orb_px, [tint[0] * 0.8 + 0.2, tint[1] * 0.8 + 0.2, tint[2] * 0.8 + 0.2], 0.9, true);
                if !caption.is_empty() {
                    if cap.as_ref().is_none_or(|m| m.text != caption) {
                        cap = Some(text_mask(&caption, w, cap_h, (13.0 * scale) as i32, 500));
                    }
                    let col = if state == "confirm" { [0.85, 0.75, 1.0] } else { [0.92, 1.0, 0.96] };
                    blit_text(&mut frame, w, cap.as_ref().unwrap(), orb_px + label_h + (2.0 * scale) as usize, col, 1.0, true);
                }

                render::to_bgra(&frame, pixels);
                let size = SIZE { cx: w as i32, cy: h as i32 };
                let src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
                let _ = UpdateLayeredWindow(hwnd, Some(screen), None, Some(&size), Some(mem), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);

                // Other "always on top" windows can jump above us; reclaim it now and then.
                if topmost_at.elapsed() > Duration::from_secs(2) {
                    topmost_at = Instant::now();
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
            let _ = DestroyWindow(hwnd);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            Ok(())
        }
    }

    /// Speaking with no mic level: a speech-like wobble.
    fn orb_angle_wobble() -> f32 {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f32() % 1000.0).unwrap_or(0.0);
        (t * 9.0).sin() * (0.5 + 0.5 * (t * 2.3).sin())
    }
}
