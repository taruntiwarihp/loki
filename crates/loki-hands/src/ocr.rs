//! Screen OCR with the built-in Windows OCR engine: capture a window with
//! GDI, hand the pixels to `Windows.Media.Ocr`. Offline, no extra models.

use crate::win::Win;
use anyhow::{anyhow, Result};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, GetWindowRect, SM_CXSCREEN, SM_CYSCREEN};

/// BGRA pixels of a screen rectangle.
fn capture(r: RECT) -> Result<(Vec<u8>, i32, i32)> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return Err(anyhow!("window has no visible area"));
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let blit = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        blit?;
        if lines == 0 {
            return Err(anyhow!("screen capture failed"));
        }
        for px in buf.chunks_mut(4) {
            px[3] = 255;
        }
        Ok((buf, w, h))
    }
}

/// OCR the visible part of a window.
pub fn read_window(win: &Win) -> Result<String> {
    crate::dpi_aware();
    let mut r = RECT::default();
    unsafe { GetWindowRect(HWND(win.hwnd as *mut _), &mut r) }?;
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    r.left = r.left.max(0);
    r.top = r.top.max(0);
    r.right = r.right.min(sw);
    r.bottom = r.bottom.min(sh);
    let (pixels, w, h) = capture(r)?;
    let buffer = CryptographicBuffer::CreateFromByteArray(&pixels)?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w, h)?;
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| anyhow!("no OCR language pack installed"))?;
    let result = engine.RecognizeAsync(&bitmap)?.get()?;
    let lines = result.Lines()?;
    let mut out = Vec::new();
    for line in lines {
        out.push(line.Text()?.to_string());
    }
    Ok(out.join("\n"))
}
