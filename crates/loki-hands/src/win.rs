//! Win32 + UI Automation primitives. Everything here is blocking; callers
//! run it on a blocking thread. COM is initialised per call (MTA).

use anyhow::{anyhow, bail, Result};
use std::time::{Duration, Instant};
use windows::core::{BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Debug, Clone)]
pub struct Win {
    pub hwnd: isize,
    pub title: String,
    pub class: String,
}

fn h(w: isize) -> HWND {
    HWND(w as *mut _)
}

fn text_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Visible, titled top-level windows.
pub fn windows() -> Vec<Win> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lp.0 as *mut Vec<Win>) };
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let title = text_of(hwnd);
            if !title.trim().is_empty() {
                out.push(Win { hwnd: hwnd.0 as isize, title, class: class_of(hwnd) });
            }
        }
        BOOL(1)
    }
    let mut out: Vec<Win> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

pub fn foreground() -> Option<Win> {
    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.0.is_null()).then(|| Win { hwnd: hwnd.0 as isize, title: text_of(hwnd), class: class_of(hwnd) })
}

/// First window whose title contains `needle` (case-insensitive).
pub fn find_window(needle: &str) -> Option<Win> {
    let n = needle.to_lowercase();
    windows().into_iter().find(|w| w.title.to_lowercase().contains(&n))
}

pub fn wait_for_window(needle: &str, timeout: Duration) -> Option<Win> {
    let until = Instant::now() + timeout;
    loop {
        if let Some(w) = find_window(needle) {
            return Some(w);
        }
        if Instant::now() > until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Primary screen size in pixels.
pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

pub fn window_exists(hwnd: isize) -> bool {
    unsafe { IsWindow(Some(h(hwnd))) }.as_bool()
}

/// Bring a window to the front. Windows only lets the foreground thread
/// hand focus over, so if a plain request is refused, briefly attach to the
/// foreground thread's input. (Never tap Alt: it opens menu bars.)
pub fn focus(w: &Win) -> bool {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    if foreground().is_some_and(|f| f.hwnd == w.hwnd) {
        return true;
    }
    unsafe {
        let hwnd = h(w.hwnd);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            let fg = GetForegroundWindow();
            let fg_thread = GetWindowThreadProcessId(fg, None);
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool() {
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = AttachThreadInput(me, fg_thread, false);
            }
        }
    }
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        if foreground().is_some_and(|f| f.hwnd == w.hwnd) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

pub fn close(w: &Win) -> Result<()> {
    unsafe { PostMessageW(Some(h(w.hwnd)), WM_CLOSE, WPARAM(0), LPARAM(0)) }?;
    Ok(())
}

/// `ShellExecute("open", target)`. Only called with targets from the app table.
pub fn launch(target: &str) -> Result<()> {
    let r = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(target), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if (r.0 as isize) <= 32 {
        bail!("Windows could not start '{target}' (code {})", r.0 as isize);
    }
    Ok(())
}

// ------------------------------------------------------------- keyboard

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if matches!(vk, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_INSERT | VK_DELETE) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn unicode(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: unit, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn send(inputs: &[INPUT]) -> u32 {
    unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) }
}

/// The control with keyboard focus inside the foreground window.
fn focused_control() -> Option<HWND> {
    let fg = unsafe { GetForegroundWindow() };
    let tid = unsafe { GetWindowThreadProcessId(fg, None) };
    let mut gui = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(tid, &mut gui) }.ok()?;
    (!gui.hwndFocus.0.is_null()).then_some(gui.hwndFocus)
}

/// Type text into the focused control. Characters are posted straight to
/// the control (reliable, no dropped or reordered keys); if there is no
/// focused native control (some UWP/Chromium surfaces), fall back to
/// synthesized Unicode keystrokes.
pub fn type_text(text: &str) -> Result<()> {
    if let Some(ctrl) = focused_control() {
        for ch in text.chars() {
            if ch == '\n' {
                // Enter needs the full key sequence, not just the character.
                let enter = VK_RETURN.0 as usize;
                unsafe {
                    PostMessageW(Some(ctrl), WM_KEYDOWN, WPARAM(enter), LPARAM(0x001C_0001))?;
                    PostMessageW(Some(ctrl), WM_CHAR, WPARAM(b'\r' as usize), LPARAM(0x001C_0001))?;
                    PostMessageW(Some(ctrl), WM_KEYUP, WPARAM(enter), LPARAM(0xC01C_0001u32 as isize))?;
                }
                continue;
            }
            let mut buf = [0u16; 2];
            let units: &[u16] = match ch {
                '\r' => &[],
                c => c.encode_utf16(&mut buf),
            };
            for &u in units {
                unsafe { PostMessageW(Some(ctrl), WM_CHAR, WPARAM(u as usize), LPARAM(1)) }?;
            }
        }
        return Ok(());
    }
    type_keystrokes(text)
}

/// Unicode keystrokes via SendInput; newlines become Enter.
pub fn type_keystrokes(text: &str) -> Result<()> {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if ch == '\n' {
            inputs.push(key(VK_RETURN, false));
            inputs.push(key(VK_RETURN, true));
            continue;
        }
        if ch == '\r' {
            continue;
        }
        let mut buf = [0u16; 2];
        for unit in ch.encode_utf16(&mut buf) {
            inputs.push(unicode(*unit, false));
            inputs.push(unicode(*unit, true));
        }
    }
    // One key (down+up) at a time with a short gap: bursts get dropped by
    // apps that are busy (e.g. Notepad just after opening a tab).
    for pair in inputs.chunks(2) {
        if send(pair) as usize != pair.len() {
            bail!("Windows blocked the keystrokes (another app may have input locked)");
        }
        std::thread::sleep(Duration::from_millis(6));
    }
    Ok(())
}

/// Press a combination: modifiers down, last key tap, modifiers up.
pub fn press(vks: &[u16]) -> Result<()> {
    let (mods, last) = vks.split_at(vks.len().saturating_sub(1));
    let mut inputs = Vec::new();
    for m in mods {
        inputs.push(key(VIRTUAL_KEY(*m), false));
    }
    for k in last {
        inputs.push(key(VIRTUAL_KEY(*k), false));
        inputs.push(key(VIRTUAL_KEY(*k), true));
    }
    for m in mods.iter().rev() {
        inputs.push(key(VIRTUAL_KEY(*m), true));
    }
    if send(&inputs) as usize != inputs.len() {
        bail!("Windows blocked the key press");
    }
    Ok(())
}

pub fn click_at(x: i32, y: i32) -> Result<()> {
    unsafe { SetCursorPos(x, y) }?;
    let m = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    send(&[m(MOUSEEVENTF_LEFTDOWN), m(MOUSEEVENTF_LEFTUP)]);
    Ok(())
}

// ------------------------------------------------------------- UI Automation

pub struct Uia(IUIAutomation);

impl Uia {
    pub fn new() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            Ok(Self(CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?))
        }
    }

    pub fn focused(&self) -> Result<IUIAutomationElement> {
        Ok(unsafe { self.0.GetFocusedElement() }?)
    }

    pub fn is_password(e: &IUIAutomationElement) -> bool {
        unsafe { e.CurrentIsPassword() }.map(|b| b.as_bool()).unwrap_or(false)
    }

    /// Text of an editable element (TextPattern, else ValuePattern).
    pub fn text(e: &IUIAutomationElement) -> Option<String> {
        unsafe {
            if let Ok(tp) = e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                if let Ok(t) = tp.DocumentRange().and_then(|r| r.GetText(200_000)) {
                    return Some(t.to_string());
                }
            }
            if let Ok(vp) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                if let Ok(v) = vp.CurrentValue() {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    /// Walk the control view of a window: (type, name) pairs, bounded.
    pub fn outline(&self, w: &Win, max_items: usize, max_depth: usize) -> Result<Vec<(String, String)>> {
        let root = unsafe { self.0.ElementFromHandle(h(w.hwnd)) }?;
        let walker = unsafe { self.0.ControlViewWalker() }?;
        let mut out = Vec::new();
        fn walk(walker: &IUIAutomationTreeWalker, e: &IUIAutomationElement, depth: usize, max_depth: usize, max: usize, out: &mut Vec<(String, String)>) {
            if depth > max_depth || out.len() >= max {
                return;
            }
            let mut child = unsafe { walker.GetFirstChildElement(e) }.ok();
            while let Some(c) = child {
                if out.len() >= max {
                    return;
                }
                let offscreen = unsafe { c.CurrentIsOffscreen() }.map(|b| b.as_bool()).unwrap_or(false);
                if !offscreen {
                    let name = unsafe { c.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
                    let kind = unsafe { c.CurrentLocalizedControlType() }.map(|b| b.to_string()).unwrap_or_default();
                    if !name.trim().is_empty() {
                        out.push((kind, name.trim().chars().take(120).collect()));
                    }
                    walk(walker, &c, depth + 1, max_depth, max, out);
                }
                child = unsafe { walker.GetNextSiblingElement(&c) }.ok();
            }
        }
        walk(&walker, &root, 0, max_depth, max_items, &mut out);
        Ok(out)
    }

    /// Find a visible element by name in a window and activate it:
    /// InvokePattern if it has one, else a real click on its centre.
    pub fn click(&self, w: &Win, name: &str) -> Result<String> {
        let root = unsafe { self.0.ElementFromHandle(h(w.hwnd)) }?;
        let walker = unsafe { self.0.ControlViewWalker() }?;
        let needle = name.to_lowercase();
        let mut stack = vec![(root, 0usize)];
        let mut best: Option<(IUIAutomationElement, String, bool)> = None;
        let mut seen = 0;
        while let Some((e, depth)) = stack.pop() {
            seen += 1;
            if seen > 3000 {
                break;
            }
            let n = unsafe { e.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
            let offscreen = unsafe { e.CurrentIsOffscreen() }.map(|b| b.as_bool()).unwrap_or(true);
            if !offscreen && !n.is_empty() {
                let lower = n.to_lowercase();
                let exact = lower == needle;
                if exact || lower.contains(&needle) {
                    if best.as_ref().is_none_or(|(_, _, was_exact)| exact && !was_exact) {
                        best = Some((e.clone(), n.clone(), exact));
                    }
                    if exact {
                        break;
                    }
                }
            }
            if depth < 12 {
                let mut child = unsafe { walker.GetFirstChildElement(&e) }.ok();
                while let Some(c) = child {
                    child = unsafe { walker.GetNextSiblingElement(&c) }.ok();
                    stack.push((c, depth + 1));
                }
            }
        }
        let (e, found, _) = best.ok_or_else(|| anyhow!("no '{name}' on screen in '{}'", w.title))?;
        unsafe {
            if let Ok(inv) = e.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                inv.Invoke()?;
                return Ok(found);
            }
            let r = e.CurrentBoundingRectangle()?;
            click_at((r.left + r.right) / 2, (r.top + r.bottom) / 2)?;
        }
        Ok(found)
    }
}

/// Terminals and consoles: Loki never types into these.
pub fn is_terminal(w: &Win) -> bool {
    matches!(w.class.as_str(), "ConsoleWindowClass" | "CASCADIA_HOSTING_WINDOW_CLASS" | "PseudoConsoleWindow" | "mintty" | "VirtualConsoleClass")
}
