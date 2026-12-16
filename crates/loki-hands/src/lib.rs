//! Loki's eyes and hands on Windows, as registry capabilities.
//!
//! | capability       | risk | verifies by                                   |
//! |------------------|------|-----------------------------------------------|
//! | `app.open`       | R1   | the app's window appears and takes focus      |
//! | `window.focus`   | R1   | it is the foreground window                   |
//! | `keyboard.type`  | R2   | reading the text back via UI Automation       |
//! | `keyboard.press` | R2   | (key presses can't be read back: unverified)  |
//! | `ui.click`       | R2   | element found and invoked                     |
//! | `screen.read`    | R0   | UI Automation outline, OCR fallback           |
//! | `screen.ocr`     | R0   | Windows OCR of the window                     |
//! | `window.close`   | R3   | the window is gone (asks you first)           |
//!
//! Guards: never types into terminals or password fields, never types into
//! Loki's own window, only opens apps from a fixed table.

pub mod keys;

#[cfg(windows)]
mod ocr;
#[cfg(windows)]
pub mod win;

use async_trait::async_trait;
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Param, Reconciled, Registry, ResultState, RetryPolicy, Risk};
use serde_json::Value;
use std::sync::Arc;

/// Title of Loki's own UI window; hands never act on it.
pub const LOKI_WINDOW: &str = "Loki Orb";

/// An app Loki may open: spoken names, what to launch, a title hint for
/// verification, and keys that give a fresh document (so Loki never writes
/// into something you already had open).
pub struct App {
    pub names: &'static [&'static str],
    pub target: &'static str,
    pub title: &'static str,
    pub fresh: Option<&'static str>,
}

pub const APPS: &[App] = &[
    App { names: &["notepad", "note pad", "notes"], target: "notepad.exe", title: "Notepad", fresh: Some("ctrl+n") },
    App { names: &["calculator", "calc"], target: "calc.exe", title: "Calculator", fresh: None },
    App { names: &["paint", "ms paint"], target: "mspaint.exe", title: "Paint", fresh: None },
    App { names: &["file explorer", "explorer", "files", "my files", "this pc"], target: "explorer.exe", title: "", fresh: None },
    App { names: &["settings", "windows settings"], target: "ms-settings:", title: "Settings", fresh: None },
    App { names: &["edge", "microsoft edge", "browser", "internet"], target: "msedge", title: "Edge", fresh: None },
    App { names: &["chrome", "google chrome"], target: "chrome", title: "Chrome", fresh: None },
    App { names: &["vs code", "vscode", "visual studio code", "code"], target: "code", title: "Visual Studio Code", fresh: None },
    App { names: &["word", "microsoft word"], target: "winword", title: "Word", fresh: None },
    App { names: &["excel", "microsoft excel"], target: "excel", title: "Excel", fresh: None },
    App { names: &["powerpoint", "microsoft powerpoint"], target: "powerpnt", title: "PowerPoint", fresh: None },
    App { names: &["task manager"], target: "taskmgr", title: "Task Manager", fresh: None },
    App { names: &["terminal", "windows terminal"], target: "wt", title: "", fresh: None },
    App { names: &["spotify"], target: "spotify:", title: "Spotify", fresh: None },
    App { names: &["whatsapp", "whats app"], target: "whatsapp:", title: "WhatsApp", fresh: None },
    App { names: &["camera"], target: "microsoft.windows.camera:", title: "Camera", fresh: None },
    App { names: &["clock", "alarms", "timer"], target: "ms-clock:", title: "Clock", fresh: None },
];

pub fn find_app(name: &str) -> Option<&'static App> {
    let n: String = name.to_lowercase().replace(['.', ','], " ");
    let n = n.trim().trim_start_matches("the ").trim_end_matches(" app").trim_end_matches(" application").trim();
    APPS.iter().find(|a| a.names.contains(&n))
}

fn spec(name: &str, description: &str, risk: Risk, params: Vec<Param>, timeout_ms: u64, target: Option<&str>) -> CapabilitySpec {
    CapabilitySpec {
        name: name.into(),
        version: 1,
        description: description.into(),
        risk,
        params,
        timeout_ms,
        retry: RetryPolicy { max_attempts: 2, backoff_ms: 300 },
        online: false,
        target_param: target.map(String::from),
    }
}

fn arg<'a>(args: &'a Value, k: &str) -> &'a str {
    args.get(k).and_then(Value::as_str).unwrap_or("")
}

fn handed_off(summary: impl Into<String>) -> Outcome {
    Outcome { state: ResultState::HandedOff, summary: summary.into(), retryable: false }
}

fn unverified(summary: impl Into<String>) -> Outcome {
    Outcome { state: ResultState::SubmittedUnverified, summary: summary.into(), retryable: false }
}

/// Run blocking Win32 work off the async runtime.
async fn blocking<F: FnOnce() -> Outcome + Send + 'static>(f: F) -> Outcome {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Outcome::failed(format!("internal error: {e}"), false))
}

macro_rules! cap {
    ($ty:ident) => {
        pub struct $ty(CapabilitySpec);
    };
}
cap!(AppOpen);
cap!(WindowFocus);
cap!(KeyboardType);
cap!(KeyboardPress);
cap!(UiClick);
cap!(ScreenRead);
cap!(ScreenOcr);
cap!(WindowClose);

pub fn register_all(reg: &mut Registry) -> anyhow::Result<()> {
    let window = || Param::text("window", "Part of the target window's title; default: the window in front", 100).optional();
    reg.register(Arc::new(AppOpen(spec(
        "app.open",
        "Open an app (from Loki's known list) and bring it to the front. Notepad opens a fresh tab.",
        Risk::R1,
        vec![Param::text("app", "App name, e.g. notepad, calculator, chrome", 40)],
        15_000,
        Some("app"),
    ))))?;
    reg.register(Arc::new(WindowFocus(spec(
        "window.focus",
        "Bring an open window to the front.",
        Risk::R1,
        vec![Param::text("title", "Part of the window title", 100)],
        5_000,
        Some("title"),
    ))))?;
    reg.register(Arc::new(KeyboardType(spec(
        "keyboard.type",
        "Type text into a window. Never into terminals or password fields.",
        Risk::R2,
        vec![Param::text("text", "Text to type; \\n for Enter", 2000), window()],
        30_000,
        Some("window"),
    ))))?;
    reg.register(Arc::new(KeyboardPress(spec(
        "keyboard.press",
        "Press a key or shortcut, e.g. ctrl+s, enter, alt+tab.",
        Risk::R2,
        vec![Param::text("keys", "Keys joined by +", 40), window()],
        5_000,
        Some("window"),
    ))))?;
    reg.register(Arc::new(UiClick(spec(
        "ui.click",
        "Click a button, menu item or link by its visible name.",
        Risk::R2,
        vec![Param::text("name", "Visible name of the element", 100), window()],
        10_000,
        Some("window"),
    ))))?;
    reg.register(Arc::new(ScreenRead(spec(
        "screen.read",
        "Describe what is in a window: title, buttons, fields, text.",
        Risk::R0,
        vec![window()],
        10_000,
        None,
    ))))?;
    reg.register(Arc::new(ScreenOcr(spec(
        "screen.ocr",
        "Read the visible text of a window with OCR.",
        Risk::R0,
        vec![window()],
        15_000,
        None,
    ))))?;
    reg.register(Arc::new(WindowClose(spec(
        "window.close",
        "Close a window. Unsaved work may be lost, so this always asks first.",
        Risk::R3,
        vec![Param::text("title", "Part of the window title", 100)],
        8_000,
        Some("title"),
    ))))?;
    Ok(())
}

// ------------------------------------------------------------- Windows impl

#[cfg(windows)]
pub(crate) fn dpi_aware() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::time::Duration;
    use win::Win;

    /// The window to act on: named one (focused first) or the one in front.
    pub fn target(window: &str) -> Result<Win, Outcome> {
        let w = if window.is_empty() {
            win::foreground().ok_or_else(|| Outcome::failed("no window is in front", false))?
        } else {
            let w = win::find_window(window).ok_or_else(|| Outcome::failed(format!("no open window called '{window}'"), true))?;
            if !win::focus(&w) {
                return Err(Outcome::failed(format!("couldn't bring '{}' to the front", w.title), true));
            }
            w
        };
        if w.title.contains(LOKI_WINDOW) {
            return Err(Outcome::failed("that's my own window; tell me which app to use", false));
        }
        Ok(w)
    }

    pub fn open(app_name: &str) -> Outcome {
        let Some(app) = find_app(app_name) else {
            return Outcome::failed(format!("I don't know an app called '{app_name}' yet"), false);
        };
        // Already open? Reuse that window instead of starting another copy
        // (apps with tabs get a fresh tab below).
        let existing = (!app.title.is_empty()).then(|| win::find_window(app.title)).flatten().filter(|w| !w.title.contains(LOKI_WINDOW));
        let w = match existing {
            Some(w) => w,
            None => {
                if let Err(e) = win::launch(app.target) {
                    return Outcome::failed(format!("{e:#}"), true);
                }
                if app.title.is_empty() {
                    return handed_off(format!("started {}", app.names[0]));
                }
                match win::wait_for_window(app.title, Duration::from_secs(10)) {
                    Some(w) => w,
                    None => return unverified(format!("started {}, but its window hasn't appeared yet", app.names[0])),
                }
            }
        };
        let focused = win::focus(&w);
        if let (Some(k), true) = (app.fresh, focused) {
            std::thread::sleep(Duration::from_millis(300));
            if let Ok(vks) = keys::parse(k) {
                let _ = win::press(&vks);
                // Let the new document get focus before anyone types.
                std::thread::sleep(Duration::from_millis(900));
            }
        }
        if focused {
            Outcome::verified(format!("{} is open and in front", app.title))
        } else {
            unverified(format!("{} is open but another window kept focus", app.title))
        }
    }

    fn norm(s: &str) -> String {
        s.replace("\r\n", "\n").replace('\r', "\n")
    }

    pub fn type_text(text: &str, window: &str) -> Outcome {
        let w = match target(window) {
            Ok(w) => w,
            Err(o) => return o,
        };
        if win::is_terminal(&w) {
            return Outcome::failed("I don't type into terminals", false);
        }
        let uia = win::Uia::new().ok();
        let focused = uia.as_ref().and_then(|u| u.focused().ok());
        if focused.as_ref().is_some_and(win::Uia::is_password) {
            return Outcome::failed("that's a password field; I never type there", false);
        }
        let before = focused.as_ref().and_then(win::Uia::text).map(|t| norm(&t));
        if let Err(e) = win::type_text(text) {
            return Outcome::failed(format!("{e:#}"), false);
        }
        // Apps process queued keystrokes asynchronously: poll until it shows up.
        let want = norm(text);
        let mut after = None;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            after = uia.as_ref().and_then(|u| u.focused().ok()).and_then(|e| win::Uia::text(&e)).map(|t| norm(&t));
            if after.as_ref().is_some_and(|a| a.contains(&want)) {
                break;
            }
        }
        match after {
            Some(a) if a.contains(&want) && before.as_ref().is_none_or(|b| a.len() > b.len() || !b.contains(&want)) => {
                Outcome::verified(format!("typed {} characters into {} (read back and checked)", text.chars().count(), w.title))
            }
            Some(_) => Outcome::unknown(format!("typed into {}, but the text there doesn't match", w.title)),
            None => unverified(format!("typed into {}; this app doesn't let me read it back", w.title)),
        }
    }

    pub fn typed_already(text: &str, window: &str) -> Reconciled {
        let w = if window.is_empty() { win::foreground() } else { win::find_window(window) };
        let Some(_w) = w else { return Reconciled::NotDone };
        let got = win::Uia::new().ok().and_then(|u| u.focused().ok()).and_then(|e| win::Uia::text(&e));
        match got {
            Some(t) if norm(&t).contains(&norm(text)) => Reconciled::Done { outcome: Outcome::verified("the text is already there") },
            Some(_) => Reconciled::NotDone,
            None => Reconciled::Unknown,
        }
    }

    pub fn press(keys_s: &str, window: &str) -> Outcome {
        let vks = match keys::parse(keys_s) {
            Ok(v) => v,
            Err(e) => return Outcome::failed(e, false),
        };
        let w = match target(window) {
            Ok(w) => w,
            Err(o) => return o,
        };
        match win::press(&vks) {
            Ok(()) => unverified(format!("pressed {keys_s} in {}", w.title)),
            Err(e) => Outcome::failed(format!("{e:#}"), false),
        }
    }

    pub fn click(name: &str, window: &str) -> Outcome {
        crate::dpi_aware();
        let w = match target(window) {
            Ok(w) => w,
            Err(o) => return o,
        };
        let uia = match win::Uia::new() {
            Ok(u) => u,
            Err(e) => return Outcome::failed(format!("UI Automation unavailable: {e:#}"), false),
        };
        match uia.click(&w, name) {
            Ok(found) => unverified(format!("clicked '{found}' in {}", w.title)),
            Err(e) => Outcome::failed(format!("{e:#}"), true),
        }
    }

    pub fn read(window: &str) -> Outcome {
        let w = match target(window) {
            Ok(w) => w,
            Err(o) => return o,
        };
        let uia = win::Uia::new().ok();
        // The document or field you're in, if the app exposes its text.
        let doc = uia.as_ref().and_then(|u| u.focused().ok()).filter(|e| !win::Uia::is_password(e)).and_then(|e| win::Uia::text(&e));
        let items = uia.as_ref().and_then(|u| u.outline(&w, 80, 6).ok()).unwrap_or_default();
        if items.len() >= 3 || doc.as_ref().is_some_and(|d| !d.trim().is_empty()) {
            let mut s = format!("Window: {}\n", w.title);
            if let Some(d) = doc.filter(|d| !d.trim().is_empty()) {
                s.push_str(&format!("Text: {}\n", d.chars().take(2000).collect::<String>()));
            }
            for (kind, name) in items {
                s.push_str(&format!("- {kind}: {name}\n"));
            }
            return Outcome::verified(s);
        }
        // Little accessible structure (games, canvases, some Electron apps): use OCR.
        ocr_of(&w)
    }

    pub fn ocr(window: &str) -> Outcome {
        match target(window) {
            Ok(w) => ocr_of(&w),
            Err(o) => o,
        }
    }

    fn ocr_of(w: &Win) -> Outcome {
        match super::ocr::read_window(w) {
            Ok(t) if !t.trim().is_empty() => Outcome::verified(format!("Window: {}\n{}", w.title, t.chars().take(3000).collect::<String>())),
            Ok(_) => Outcome::verified(format!("Window: {} (no readable text)", w.title)),
            Err(e) => Outcome::failed(format!("OCR failed: {e:#}"), true),
        }
    }

    pub fn focus(title: &str) -> Outcome {
        match win::find_window(title) {
            None => Outcome::failed(format!("no open window called '{title}'"), true),
            Some(w) if w.title.contains(LOKI_WINDOW) => Outcome::failed("that's my own window", false),
            Some(w) => {
                if win::focus(&w) {
                    Outcome::verified(format!("{} is in front", w.title))
                } else {
                    Outcome::failed(format!("Windows wouldn't let me bring '{}' to the front", w.title), true)
                }
            }
        }
    }

    pub fn close(title: &str) -> Outcome {
        let Some(w) = win::find_window(title) else {
            return Outcome::verified(format!("no window called '{title}' is open"));
        };
        if w.title.contains(LOKI_WINDOW) {
            return Outcome::failed("use Stop to close me", false);
        }
        if let Err(e) = win::close(&w) {
            return Outcome::failed(format!("{e:#}"), true);
        }
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            if !win::window_exists(w.hwnd) {
                return Outcome::verified(format!("closed {}", w.title));
            }
        }
        unverified(format!("asked {} to close; it may be showing a save dialog", w.title))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    fn no() -> Outcome {
        Outcome::failed("hands are Windows-only for now", false)
    }
    pub fn open(_: &str) -> Outcome { no() }
    pub fn type_text(_: &str, _: &str) -> Outcome { no() }
    pub fn typed_already(_: &str, _: &str) -> Reconciled { Reconciled::Unknown }
    pub fn press(_: &str, _: &str) -> Outcome { no() }
    pub fn click(_: &str, _: &str) -> Outcome { no() }
    pub fn read(_: &str) -> Outcome { no() }
    pub fn ocr(_: &str) -> Outcome { no() }
    pub fn focus(_: &str) -> Outcome { no() }
    pub fn close(_: &str) -> Outcome { no() }
}

// ------------------------------------------------------------- trait impls

#[async_trait]
impl Capability for AppOpen {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let app = arg(args, "app").to_string();
        blocking(move || imp::open(&app)).await
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone // opening again just focuses it
    }
}

#[async_trait]
impl Capability for WindowFocus {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let t = arg(args, "title").to_string();
        blocking(move || imp::focus(&t)).await
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

#[async_trait]
impl Capability for KeyboardType {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let (t, w) = (arg(args, "text").to_string(), arg(args, "window").to_string());
        blocking(move || imp::type_text(&t, &w)).await
    }
    async fn reconcile(&self, _ctx: &ExecCtx, args: &Value) -> Reconciled {
        let (t, w) = (arg(args, "text").to_string(), arg(args, "window").to_string());
        tokio::task::spawn_blocking(move || imp::typed_already(&t, &w)).await.unwrap_or(Reconciled::Unknown)
    }
}

#[async_trait]
impl Capability for KeyboardPress {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let (k, w) = (arg(args, "keys").to_string(), arg(args, "window").to_string());
        blocking(move || imp::press(&k, &w)).await
    }
}

#[async_trait]
impl Capability for UiClick {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let (n, w) = (arg(args, "name").to_string(), arg(args, "window").to_string());
        blocking(move || imp::click(&n, &w)).await
    }
}

#[async_trait]
impl Capability for ScreenRead {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let w = arg(args, "window").to_string();
        blocking(move || imp::read(&w)).await
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

#[async_trait]
impl Capability for ScreenOcr {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let w = arg(args, "window").to_string();
        blocking(move || imp::ocr(&w)).await
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

#[async_trait]
impl Capability for WindowClose {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let t = arg(args, "title").to_string();
        blocking(move || imp::close(&t)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_resolve_by_spoken_name() {
        assert_eq!(find_app("Notepad").unwrap().target, "notepad.exe");
        assert_eq!(find_app("the calculator app").unwrap().target, "calc.exe");
        assert_eq!(find_app("Google Chrome").unwrap().target, "chrome");
        assert!(find_app("format c").is_none(), "only apps from the table");
    }

    #[test]
    fn all_capabilities_register_with_fixed_risk() {
        let mut reg = Registry::new();
        register_all(&mut reg).unwrap();
        let risk = |n: &str| reg.get(n).unwrap().spec().risk;
        assert_eq!(risk("screen.read"), Risk::R0);
        assert_eq!(risk("app.open"), Risk::R1);
        assert_eq!(risk("keyboard.type"), Risk::R2);
        assert_eq!(risk("window.close"), Risk::R3);
        assert_eq!(reg.specs().len(), 8);
    }
}
