//! Direct commands, understood without any LLM:
//!
//!   open notepad and type hello world
//!   open calculator, then press 5 + 3? (no: "press" takes key names)
//!   type "dear team" in notepad
//!   press ctrl+s · save it · click the file menu · close notepad
//!   switch to chrome · what's on my screen · read notepad
//!
//! Every clause must parse, or the whole sentence goes to the planner.

use loki_workflow::StepSpec;
use regex::Regex;
use serde_json::json;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Parsed {
    pub title: String,
    pub steps: Vec<StepSpec>,
}

const VERBS: &str = "open|launch|start|run|type|write|press|hit|click|tap|close|quit|exit|switch to|go to|focus|read|save|what's on|what is on|whats on";

fn splitter() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"(?i)(?:\s*,\s*|\s+)(?:and\s+then|and|then)\s+({VERBS})\b|\s*,\s*({VERBS})\b")).unwrap())
}

/// Strip "hey loki", "please", "can you" … but keep the user's casing.
pub fn strip_politeness(s: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:(?:hey|hi|okay|ok)\s+)?(?:loki[\s,.!]*)?(?:(?:please|can you|could you|would you|will you|kindly)\s+)*").unwrap()
    });
    let s = r.replace(s, "");
    let s = s.trim().trim_end_matches(['.', '!', '?']).trim();
    s.strip_suffix(" please").or_else(|| s.strip_suffix(", please")).unwrap_or(s).trim().to_string()
}

fn split_clauses(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut last = 0;
    for c in splitter().captures_iter(s) {
        let whole = c.get(0).unwrap();
        // The next clause starts at the verb (group 1 or 2), not the separator.
        let verb = c.get(1).or_else(|| c.get(2)).unwrap();
        out.push(s[last..whole.start()].trim().to_string());
        last = verb.start();
    }
    out.push(s[last..].trim().to_string());
    out.into_iter().filter(|c| !c.is_empty()).collect()
}

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

/// Typed text from speech arrives lowercase with no punctuation: give it a
/// capital letter. Text typed in the UI is kept exactly.
fn tidy_typed(text: &str) -> String {
    let t = text.trim().trim_matches(['"', '\'', '“', '”']);
    let t = t.replace(" new line ", "\n").replace(" newline ", "\n");
    let mut c = t.chars();
    match c.next() {
        Some(f) if t.chars().all(|ch| !ch.is_uppercase()) => f.to_uppercase().collect::<String>() + c.as_str(),
        Some(f) => f.to_string() + c.as_str(),
        None => String::new(),
    }
}

/// Window title to aim at for an app name ("notepad" → "Notepad").
fn window_for(app: &str) -> String {
    loki_hands_title(app).unwrap_or_else(|| app.trim().to_string())
}

fn loki_hands_title(app: &str) -> Option<String> {
    // Kept in sync with loki-hands' app table (titles used for focusing).
    let a = app.trim().to_lowercase();
    let a = a.trim_start_matches("the ").trim_end_matches(" app");
    let t = match a {
        "notepad" | "note pad" | "notes" => "Notepad",
        "calculator" | "calc" => "Calculator",
        "paint" | "ms paint" => "Paint",
        "settings" | "windows settings" => "Settings",
        "edge" | "microsoft edge" | "browser" => "Edge",
        "chrome" | "google chrome" => "Chrome",
        "vs code" | "vscode" | "visual studio code" | "code" => "Visual Studio Code",
        "word" | "microsoft word" => "Word",
        "excel" | "microsoft excel" => "Excel",
        "powerpoint" => "PowerPoint",
        "task manager" => "Task Manager",
        "spotify" => "Spotify",
        "whatsapp" | "whats app" => "WhatsApp",
        _ => return None,
    };
    Some(t.into())
}

pub fn parse(input: &str) -> Option<Parsed> {
    let cmd = strip_politeness(input);
    if cmd.is_empty() {
        return None;
    }
    let open = re(r"(?i)^(?:open|launch|start|run)\s+(?:up\s+)?(?:the\s+)?(.+?)(?:\s+app)?$");
    let type_in = re(r"(?i)^(?:type|write)\s+(.+?)\s+(?:in|into|on)\s+(?:the\s+)?([a-z ]+?)$");
    let typ = re(r"(?i)^type\s+(.+)$");
    // "write X" is only literal typing when quoted or aimed at a known window;
    // "write an email to my boss" is a request for the planner.
    let write_quoted = re(r#"(?i)^write\s+(["“].+["”])$"#);
    let write_plain = re(r"(?i)^write\s+(.+)$");
    let press = re(r"(?i)^(?:press|hit)\s+(.+)$");
    let click = re(r"(?i)^(?:click|tap)\s+(?:on\s+)?(?:the\s+)?(.+?)(?:\s+(?:button|link|menu|tab))?$");
    let close = re(r"(?i)^(?:close|quit|exit)\s+(?:the\s+)?(.+?)(?:\s+app|\s+window)?$");
    let focus = re(r"(?i)^(?:switch to|go to|focus(?: on)?)\s+(?:the\s+)?(.+?)(?:\s+window)?$");
    let read_screen = re(r"(?i)^(?:read|what's on|what is on|whats on)\s+(?:my|the)\s+screen$");
    let read_app = re(r"(?i)^(?:read|what's in|what is in|whats in)\s+(?:the\s+)?(.+?)(?:\s+window)?$");
    let save = re(r"(?i)^save(?:\s+(?:it|this|the file|that))?$");

    let mut steps: Vec<StepSpec> = Vec::new();
    let mut window = String::new(); // app the sentence is about, for later clauses
    for clause in split_clauses(&cmd) {
        let c = clause.trim();
        let deps = if steps.is_empty() { vec![] } else { vec![steps.len() - 1] };
        let step = if let Some(m) = open.captures(c) {
            let app = m[1].trim().to_string();
            window = window_for(&app);
            StepSpec::new("app.open", json!({ "app": app }))
        } else if let Some(m) = type_in.captures(c).filter(|m| loki_hands_title(&m[2]).is_some()) {
            window = window_for(&m[2]);
            StepSpec::new("keyboard.type", json!({ "text": tidy_typed(&m[1]), "window": window }))
        } else if let Some(m) = typ.captures(c).or_else(|| write_quoted.captures(c)).or_else(|| write_plain.captures(c).filter(|_| !window.is_empty())) {
            let mut a = json!({ "text": tidy_typed(&m[1]) });
            if !window.is_empty() {
                a["window"] = json!(window);
            }
            StepSpec::new("keyboard.type", a)
        } else if save.is_match(c) {
            let mut a = json!({ "keys": "ctrl+s" });
            if !window.is_empty() {
                a["window"] = json!(window);
            }
            StepSpec::new("keyboard.press", a)
        } else if let Some(m) = press.captures(c) {
            let mut a = json!({ "keys": m[1].trim() });
            if !window.is_empty() {
                a["window"] = json!(window);
            }
            StepSpec::new("keyboard.press", a)
        } else if let Some(m) = click.captures(c) {
            let mut a = json!({ "name": m[1].trim() });
            if !window.is_empty() {
                a["window"] = json!(window);
            }
            StepSpec::new("ui.click", a)
        } else if let Some(m) = close.captures(c) {
            let t = if matches!(m[1].trim().to_lowercase().as_str(), "it" | "this" | "that") { window.clone() } else { window_for(&m[1]) };
            if t.is_empty() {
                return None;
            }
            StepSpec::new("window.close", json!({ "title": t }))
        } else if let Some(m) = focus.captures(c) {
            window = window_for(&m[1]);
            StepSpec::new("window.focus", json!({ "title": window }))
        } else if read_screen.is_match(c) {
            StepSpec::new("screen.read", json!({}))
        } else if let Some(m) = read_app.captures(c).filter(|m| loki_hands_title(&m[1]).is_some()) {
            StepSpec::new("screen.read", json!({ "window": window_for(&m[1]) }))
        } else {
            return None;
        };
        steps.push(step.after(&deps));
    }
    (!steps.is_empty()).then(|| Parsed { title: cmd, steps })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(p: &Parsed) -> Vec<(String, serde_json::Value)> {
        p.steps.iter().map(|s| (s.capability.clone(), s.args.clone())).collect()
    }

    #[test]
    fn open_and_type_from_voice() {
        let p = parse("hey loki open notepad and type hello world").unwrap();
        assert_eq!(
            caps(&p),
            vec![
                ("app.open".into(), json!({ "app": "notepad" })),
                ("keyboard.type".into(), json!({ "text": "Hello world", "window": "Notepad" })),
            ]
        );
        assert_eq!(p.steps[1].depends_on, vec![0]);
    }

    #[test]
    fn typed_text_keeps_its_casing_and_commas_inside_stay() {
        let p = parse("Open Notepad, then type \"Dear Ravi, see you at 5.\"").unwrap();
        assert_eq!(p.steps[1].args["text"], "Dear Ravi, see you at 5.");
    }

    #[test]
    fn multi_step_with_save_and_close() {
        let p = parse("please open notepad and type buy milk and save it then close notepad").unwrap();
        let c: Vec<_> = p.steps.iter().map(|s| s.capability.as_str()).collect();
        assert_eq!(c, ["app.open", "keyboard.type", "keyboard.press", "window.close"]);
        assert_eq!(p.steps[1].args["text"], "Buy milk");
        assert_eq!(p.steps[2].args, json!({ "keys": "ctrl+s", "window": "Notepad" }));
        assert_eq!(p.steps[3].args, json!({ "title": "Notepad" }));
    }

    #[test]
    fn single_commands() {
        assert_eq!(caps(&parse("press control s").unwrap())[0], ("keyboard.press".into(), json!({ "keys": "control s" })));
        assert_eq!(caps(&parse("click the file menu").unwrap())[0], ("ui.click".into(), json!({ "name": "file" })));
        assert_eq!(caps(&parse("what's on my screen?").unwrap())[0], ("screen.read".into(), json!({})));
        assert_eq!(caps(&parse("read notepad").unwrap())[0], ("screen.read".into(), json!({ "window": "Notepad" })));
        assert_eq!(caps(&parse("switch to chrome").unwrap())[0], ("window.focus".into(), json!({ "title": "Chrome" })));
        let p = parse("open notepad and then switch to chrome").unwrap();
        assert_eq!(caps(&p)[1], ("window.focus".into(), json!({ "title": "Chrome" })));
        assert_eq!(caps(&parse("type hi in notepad").unwrap())[0], ("keyboard.type".into(), json!({ "text": "Hi", "window": "Notepad" })));
    }

    #[test]
    fn open_ended_requests_go_to_the_planner() {
        assert!(parse("write an email to my boss about the delay").is_none(), "composition goes to the planner");
        assert_eq!(parse("open notepad and write a shopping list").unwrap().steps[1].capability, "keyboard.type");
        assert!(parse("what's the weather in delhi").is_none());
        assert!(parse("summarize this page and email it to ravi").is_none());
        assert!(parse("close it").is_none(), "no window known");
        assert!(parse("").is_none());
    }
}
