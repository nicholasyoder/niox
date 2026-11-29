//! Names for evdev key codes, for showing a hotkey.

use evdev::KeyCode;

/// A readable name for the key with evdev code `code`: `KEY_LEFTMETA` is
/// "Left Meta", `KEY_GRAVE` "Grave", and one evdev doesn't know is its
/// code.
pub fn name(code: u16) -> String {
    let raw = format!("{:?}", KeyCode(code));
    let Some(key) = raw
        .strip_prefix("KEY_")
        .or_else(|| raw.strip_prefix("BTN_"))
    else {
        return format!("key {code}");
    };
    let (side, key) = match (key.strip_prefix("LEFT"), key.strip_prefix("RIGHT")) {
        (Some(rest), _) if is_modifier(rest) => (Some("Left"), rest),
        (_, Some(rest)) if is_modifier(rest) => (Some("Right"), rest),
        _ => (None, key),
    };
    let key = match key {
        "CTRL" => "Ctrl".to_owned(),
        "META" => "Meta".to_owned(),
        "ESC" => "Esc".to_owned(),
        "PAGEUP" => "Page Up".to_owned(),
        "PAGEDOWN" => "Page Down".to_owned(),
        "CAPSLOCK" => "Caps Lock".to_owned(),
        "SCROLLLOCK" => "Scroll Lock".to_owned(),
        "NUMLOCK" => "Num Lock".to_owned(),
        "SYSRQ" => "SysRq".to_owned(),
        other => title_case(other),
    };
    match side {
        Some(side) => format!("{side} {key}"),
        None => key,
    }
}

/// The keys of `codes` joined for display, e.g. "Left Meta + Grave".
pub fn combination(codes: &[u16]) -> String {
    codes
        .iter()
        .map(|&c| name(c))
        .collect::<Vec<_>>()
        .join(" + ")
}

/// What follows `LEFT`/`RIGHT` in a modifier's name (and the brace and
/// arrow keys don't count).
fn is_modifier(rest: &str) -> bool {
    matches!(rest, "CTRL" | "SHIFT" | "ALT" | "META")
}

/// `KPENTER` → "Kpenter", `F12` → "F12".
fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_string() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name(KeyCode::KEY_LEFTMETA.code()), "Left Meta");
        assert_eq!(name(KeyCode::KEY_RIGHTCTRL.code()), "Right Ctrl");
        assert_eq!(name(KeyCode::KEY_GRAVE.code()), "Grave");
        assert_eq!(name(KeyCode::KEY_LEFT.code()), "Left");
        assert_eq!(name(KeyCode::KEY_LEFTBRACE.code()), "Leftbrace");
        assert_eq!(name(KeyCode::KEY_F12.code()), "F12");
        assert_eq!(name(KeyCode::KEY_SCROLLLOCK.code()), "Scroll Lock");
        assert_eq!(name(0x2ff), "key 767");
        assert_eq!(combination(&[125, 41]), "Left Meta + Grave");
    }
}
