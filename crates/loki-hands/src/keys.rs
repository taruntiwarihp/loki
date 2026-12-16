//! "ctrl+s", "control shift t", "alt f4", "enter" → virtual-key codes.

const CTRL: u16 = 0x11;
const ALT: u16 = 0x12;
const SHIFT: u16 = 0x10;
const WIN: u16 = 0x5B;

fn code(word: &str) -> Option<u16> {
    Some(match word {
        "ctrl" | "control" | "ctl" => CTRL,
        "alt" | "option" => ALT,
        "shift" => SHIFT,
        "win" | "windows" | "super" | "start" => WIN,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "space" | "spacebar" => 0x20,
        "backspace" | "back" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "printscreen" | "prtsc" => 0x2C,
        w if w.len() == 1 && w.as_bytes()[0].is_ascii_alphanumeric() => w.to_ascii_uppercase().as_bytes()[0] as u16,
        w if w.starts_with('f') && w.len() <= 3 => {
            let n: u16 = w[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                0x6F + n
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

/// Modifiers first, then one main key. At most 4 keys.
pub fn parse(spec: &str) -> Result<Vec<u16>, String> {
    let s = spec.to_lowercase().replace("page up", "pageup").replace("page down", "pagedown").replace("print screen", "printscreen");
    let words: Vec<&str> = s.split(|c: char| c == '+' || c == '-' || c.is_whitespace()).filter(|w| !w.is_empty() && *w != "and" && *w != "plus").collect();
    if words.is_empty() || words.len() > 4 {
        return Err(format!("'{spec}' isn't a key combination I understand"));
    }
    let mut codes = Vec::new();
    for w in &words {
        codes.push(code(w).ok_or_else(|| format!("unknown key '{w}'"))?);
    }
    let is_mod = |c: &u16| matches!(*c, CTRL | ALT | SHIFT | WIN);
    let (mut mods, mut main): (Vec<u16>, Vec<u16>) = codes.into_iter().partition(is_mod);
    mods.dedup();
    if main.len() > 1 {
        return Err(format!("'{spec}' has more than one main key"));
    }
    if main.is_empty() {
        // A lone modifier, e.g. "windows".
        main.push(mods.pop().unwrap());
    }
    if mods.contains(&CTRL) && mods.contains(&ALT) && main == [0x2E] {
        return Err("Ctrl+Alt+Delete can't be sent by apps".into());
    }
    mods.extend(main);
    Ok(mods)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_shortcuts() {
        assert_eq!(parse("ctrl+s").unwrap(), vec![CTRL, b'S' as u16]);
        assert_eq!(parse("Control Shift T").unwrap(), vec![CTRL, SHIFT, b'T' as u16]);
        assert_eq!(parse("alt f4").unwrap(), vec![ALT, 0x73]);
        assert_eq!(parse("enter").unwrap(), vec![0x0D]);
        assert_eq!(parse("windows").unwrap(), vec![WIN]);
        assert_eq!(parse("page down").unwrap(), vec![0x22]);
    }

    #[test]
    fn rejects_nonsense() {
        assert!(parse("").is_err());
        assert!(parse("ctrl banana").is_err());
        assert!(parse("a b").is_err());
        assert!(parse("ctrl alt delete").is_err());
    }
}
