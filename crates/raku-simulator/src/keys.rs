//! Turns Mac key presses and text into USB HID keyboard usages.

use gpui::Keystroke;

const LEFT_CONTROL: u32 = 0xe0;
const LEFT_SHIFT: u32 = 0xe1;
const LEFT_OPTION: u32 = 0xe2;
pub const LEFT_COMMAND: u32 = 0xe3;
pub const TAB: u32 = 0x2b;
pub const ESCAPE: u32 = 0x29;
pub const C: u32 = 0x06;
pub const K: u32 = 0x0e;
pub const V: u32 = 0x19;

/// One key with the modifiers held around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<u32>,
    pub usage: u32,
}

impl Chord {
    pub fn plain(usage: u32) -> Self {
        Self {
            modifiers: Vec::new(),
            usage,
        }
    }

    pub fn command(usage: u32) -> Self {
        Self {
            modifiers: vec![LEFT_COMMAND],
            usage,
        }
    }

    /// Presses and releases in the order a person would.
    pub fn strokes(&self) -> Vec<(u32, bool)> {
        let down = self.modifiers.iter().map(|usage| (*usage, true));
        let up = self.modifiers.iter().rev().map(|usage| (*usage, false));
        down.chain([(self.usage, true), (self.usage, false)])
            .chain(up)
            .collect()
    }
}

/// The key that types `character` on a US layout, and whether it needs Shift.
fn usage_for_char(character: char) -> Option<(u32, bool)> {
    const SHIFTED_DIGITS: &str = ")!@#$%^&*(";
    let plain = |usage| Some((usage, false));
    let shifted = |usage| Some((usage, true));
    match character {
        'a'..='z' => plain(0x04 + character as u32 - 'a' as u32),
        'A'..='Z' => shifted(0x04 + character as u32 - 'A' as u32),
        '1'..='9' => plain(0x1e + character as u32 - '1' as u32),
        '0' => plain(0x27),
        '\n' | '\r' => plain(0x28),
        '\t' => plain(TAB),
        ' ' => plain(0x2c),
        '-' => plain(0x2d),
        '_' => shifted(0x2d),
        '=' => plain(0x2e),
        '+' => shifted(0x2e),
        '[' => plain(0x2f),
        '{' => shifted(0x2f),
        ']' => plain(0x30),
        '}' => shifted(0x30),
        '\\' => plain(0x31),
        '|' => shifted(0x31),
        ';' => plain(0x33),
        ':' => shifted(0x33),
        '\'' => plain(0x34),
        '"' => shifted(0x34),
        '`' => plain(0x35),
        '~' => shifted(0x35),
        ',' => plain(0x36),
        '<' => shifted(0x36),
        '.' => plain(0x37),
        '>' => shifted(0x37),
        '/' => plain(0x38),
        '?' => shifted(0x38),
        _ => match SHIFTED_DIGITS.find(character)? {
            0 => shifted(0x27),
            digit => shifted(0x1e + digit as u32 - 1),
        },
    }
}

fn usage_for_name(name: &str) -> Option<u32> {
    Some(match name {
        "enter" => 0x28,
        "escape" => ESCAPE,
        "backspace" => 0x2a,
        "space" => 0x2c,
        "home" => 0x4a,
        "pageup" => 0x4b,
        "delete" => 0x4c,
        "end" => 0x4d,
        "pagedown" => 0x4e,
        "right" => 0x4f,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        _ => return None,
    })
}

/// The chord for text the simulator can type directly, or `None` when any
/// character is missing from a US keyboard.
pub fn chords_for_text(text: &str) -> Option<Vec<Chord>> {
    text.replace("\r\n", "\n")
        .chars()
        .map(|character| {
            usage_for_char(character).map(|(usage, shift)| Chord {
                modifiers: if shift { vec![LEFT_SHIFT] } else { Vec::new() },
                usage,
            })
        })
        .collect()
}

/// What a key press in the simulator tab sends to the device. `None` leaves
/// the press to Raku: ⌘ shortcuts, and Tab so focus can always move on.
pub fn chord_for_keystroke(keystroke: &Keystroke) -> Option<Chord> {
    let modifiers = &keystroke.modifiers;
    if modifiers.platform || modifiers.function || keystroke.key == "tab" {
        return None;
    }
    let mut held = Vec::new();
    if modifiers.control {
        held.push(LEFT_CONTROL);
    }
    if modifiers.alt {
        held.push(LEFT_OPTION);
    }
    if let Some(usage) = usage_for_name(&keystroke.key) {
        if modifiers.shift {
            held.push(LEFT_SHIFT);
        }
        return Some(Chord {
            modifiers: held,
            usage,
        });
    }
    // The typed character already reflects the Mac's own layout. With Control
    // or Option held it is something else, so use the key's name there.
    let typed = keystroke
        .key_char
        .as_deref()
        .filter(|_| held.is_empty())
        .unwrap_or(&keystroke.key);
    let mut characters = typed.chars();
    let (usage, shift) = usage_for_char(characters.next()?)?;
    if characters.next().is_some() {
        return None;
    }
    if shift || (modifiers.shift && !held.is_empty()) {
        held.push(LEFT_SHIFT);
    }
    Some(Chord {
        modifiers: held,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keystroke(source: &str, key_char: Option<&str>) -> Keystroke {
        let mut keystroke = Keystroke::parse(source).unwrap();
        keystroke.key_char = key_char.map(str::to_owned);
        keystroke
    }

    #[test]
    fn text_uses_shift_only_where_a_us_keyboard_does() {
        let chords = chords_for_text("aA1!\n").unwrap();
        let seen: Vec<_> = chords
            .iter()
            .map(|chord| (chord.usage, !chord.modifiers.is_empty()))
            .collect();
        assert_eq!(
            seen,
            [
                (0x04, false),
                (0x04, true),
                (0x1e, false),
                (0x1e, true),
                (0x28, false)
            ]
        );
        for character in ' '..='~' {
            assert!(
                usage_for_char(character).is_some(),
                "{character:?} has no key"
            );
        }
        assert_eq!(chords_for_text("你好"), None);
    }

    #[test]
    fn tab_and_command_shortcuts_stay_with_raku() {
        assert_eq!(chord_for_keystroke(&keystroke("tab", None)), None);
        assert_eq!(chord_for_keystroke(&keystroke("shift-tab", None)), None);
        assert_eq!(chord_for_keystroke(&keystroke("cmd-c", Some("c"))), None);
        assert_eq!(
            chord_for_keystroke(&keystroke("escape", None)),
            Some(Chord::plain(ESCAPE))
        );
    }

    #[test]
    fn typed_characters_and_modified_keys_map_to_chords() {
        assert_eq!(
            chord_for_keystroke(&keystroke("shift-a", Some("A"))),
            Some(Chord {
                modifiers: vec![LEFT_SHIFT],
                usage: 0x04
            })
        );
        assert_eq!(
            chord_for_keystroke(&keystroke("ctrl-a", None)),
            Some(Chord {
                modifiers: vec![LEFT_CONTROL],
                usage: 0x04
            })
        );
        assert_eq!(
            chord_for_keystroke(&keystroke("shift-left", None)),
            Some(Chord {
                modifiers: vec![LEFT_SHIFT],
                usage: 0x50
            })
        );
    }

    #[test]
    fn modifiers_wrap_the_key() {
        assert_eq!(
            Chord::command(V).strokes(),
            [
                (LEFT_COMMAND, true),
                (V, true),
                (V, false),
                (LEFT_COMMAND, false)
            ]
        );
    }
}
