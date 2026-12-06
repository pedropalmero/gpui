use gpui::{Keystroke, Modifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPhase {
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MousePhase {
    Press,
    Release,
    Move,
}

/// Something the terminal sent.
#[derive(Clone, Debug, PartialEq)]
pub enum TerminalInput {
    Key {
        keystroke: Keystroke,
        phase: KeyPhase,
        /// The modifiers the terminal reported, before any was used up to make the keystroke.
        modifiers: Modifiers,
    },
    ModifiersChanged(Modifiers),
    /// Text from an input method, which no single key typed.
    Text(String),
    Paste(String),
    Mouse {
        /// The SGR button code, without the modifier and motion bits.
        button: u32,
        phase: MousePhase,
        x: f32,
        y: f32,
        modifiers: Modifiers,
    },
    /// The wheel or trackpad moved, in cells. Positive is right and down.
    Scroll {
        columns: i32,
        rows: i32,
        x: f32,
        y: f32,
        modifiers: Modifiers,
    },
    Focus(bool),
    GraphicsReply {
        ok: bool,
        message: String,
    },
}

impl TerminalInput {
    /// Combines this with the input after it, if the two can be handled as one. Otherwise returns
    /// the other one.
    pub fn merge(&mut self, next: TerminalInput) -> Option<TerminalInput> {
        match (self, next) {
            (
                TerminalInput::Scroll {
                    columns,
                    rows,
                    x,
                    y,
                    modifiers,
                },
                TerminalInput::Scroll {
                    columns: next_columns,
                    rows: next_rows,
                    x: next_x,
                    y: next_y,
                    modifiers: next_modifiers,
                },
            ) if *modifiers == next_modifiers => {
                *columns += next_columns;
                *rows += next_rows;
                (*x, *y) = (next_x, next_y);
                None
            }
            (
                last @ TerminalInput::Mouse {
                    phase: MousePhase::Move,
                    ..
                },
                next @ TerminalInput::Mouse {
                    phase: MousePhase::Move,
                    ..
                },
            ) => {
                *last = next;
                None
            }
            (_, next) => Some(next),
        }
    }
}

#[derive(Default)]
pub struct InputParser {
    buffer: Vec<u8>,
}

enum Step {
    /// The sequence at the start of the buffer isn't complete.
    Incomplete,
    /// The first bytes of the buffer are done with, and may have meant something.
    Consumed(usize, Option<TerminalInput>),
}

impl InputParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<TerminalInput> {
        self.buffer.extend_from_slice(bytes);
        let mut inputs = Vec::new();
        let mut start = 0;
        while let Some(rest) = self.buffer.get(start..)
            && !rest.is_empty()
        {
            match step(rest) {
                Step::Incomplete => break,
                Step::Consumed(count, input) => {
                    start += count;
                    inputs.extend(input);
                }
            }
        }
        self.buffer.drain(..start.min(self.buffer.len()));
        inputs
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn step(bytes: &[u8]) -> Step {
    match bytes {
        [0x1b] => Step::Incomplete,
        [0x1b, b'[', ..] => control_sequence(bytes),
        [0x1b, kind @ (b'_' | b'P' | b']' | b'^'), body @ ..] => {
            let Some(end) = find(body, b"\x1b\\") else {
                return Step::Incomplete;
            };
            let body = String::from_utf8_lossy(&body[..end]);
            let input = (*kind == b'_')
                .then(|| body.strip_prefix('G'))
                .flatten()
                .and_then(|reply| reply.split_once(';'))
                .map(|(_, message)| TerminalInput::GraphicsReply {
                    ok: message == "OK",
                    message: message.to_string(),
                });
            Step::Consumed(end + 4, input)
        }
        [0x1b, b'O'] => Step::Incomplete,
        [0x1b, b'O', _, ..] => Step::Consumed(3, None),
        [0x1b, ..] => Step::Consumed(2, None),
        [byte, ..] if *byte < 0x20 || *byte == 0x7f => Step::Consumed(1, None),
        [byte, ..] => {
            let length = match byte {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Step::Consumed(1, None),
            };
            match bytes.get(..length) {
                None => Step::Incomplete,
                Some(character) => Step::Consumed(
                    length,
                    std::str::from_utf8(character)
                        .ok()
                        .map(|text| TerminalInput::Text(text.to_string())),
                ),
            }
        }
        [] => Step::Incomplete,
    }
}

fn control_sequence(bytes: &[u8]) -> Step {
    let body = &bytes[2..];
    let Some(end) = body.iter().position(|byte| (0x40..=0x7e).contains(byte)) else {
        return Step::Incomplete;
    };
    let length = end + 3;
    let parameters = String::from_utf8_lossy(&body[..end]);
    let input = match body[end] {
        b'~' if parameters == "200" => {
            let rest = &bytes[length..];
            let Some(paste_end) = find(rest, b"\x1b[201~") else {
                return Step::Incomplete;
            };
            let text = String::from_utf8_lossy(&rest[..paste_end]).replace('\r', "\n");
            return Step::Consumed(length + paste_end + 6, Some(TerminalInput::Paste(text)));
        }
        b'I' if parameters.is_empty() => Some(TerminalInput::Focus(true)),
        b'O' if parameters.is_empty() => Some(TerminalInput::Focus(false)),
        kind @ (b'M' | b'm') => parameters
            .strip_prefix('<')
            .and_then(|parameters| mouse(parameters, kind == b'M')),
        kind => key(&parameters, kind),
    };
    Step::Consumed(length, input)
}

fn mouse(parameters: &str, pressed: bool) -> Option<TerminalInput> {
    let mut numbers = parameters.split(';');
    let code = numbers.next()?.parse::<u32>().ok()?;
    let x = numbers.next()?.parse::<f32>().ok()?;
    let y = numbers.next()?.parse::<f32>().ok()?;
    let button = code & !(4 | 8 | 16 | 32);
    let modifiers = Modifiers {
        shift: code & 4 != 0,
        alt: code & 8 != 0,
        control: code & 16 != 0,
        ..Default::default()
    };
    let wheel = match button {
        64 => Some((0, -1)),
        65 => Some((0, 1)),
        66 => Some((-1, 0)),
        67 => Some((1, 0)),
        _ => None,
    };
    if let Some((columns, rows)) = wheel {
        return Some(TerminalInput::Scroll {
            columns,
            rows,
            x,
            y,
            modifiers,
        });
    }
    Some(TerminalInput::Mouse {
        button,
        phase: if code & 32 != 0 {
            MousePhase::Move
        } else if pressed {
            MousePhase::Press
        } else {
            MousePhase::Release
        },
        x,
        y,
        modifiers,
    })
}

fn key(parameters: &str, kind: u8) -> Option<TerminalInput> {
    let mut fields = parameters.split(';');
    let mut codes = fields
        .next()
        .unwrap_or("")
        .split(':')
        .map(|code| code.parse::<u32>().ok());
    let code = codes.next().flatten();
    let shifted = codes.next().flatten().and_then(char::from_u32);
    let mut state = fields.next().unwrap_or("").split(':');
    let bits = state
        .next()
        .and_then(|bits| bits.parse::<u32>().ok())
        .unwrap_or(1)
        .saturating_sub(1);
    let phase = match state.next() {
        Some("2") => KeyPhase::Repeat,
        Some("3") => KeyPhase::Release,
        _ => KeyPhase::Press,
    };
    let text = fields
        .next()
        .map(|text| {
            text.split(':')
                .filter_map(|code| code.parse().ok().and_then(char::from_u32))
                .collect::<String>()
        })
        .filter(|text| !text.is_empty());
    let modifiers = Modifiers {
        shift: bits & 1 != 0,
        alt: bits & 2 != 0,
        control: bits & 4 != 0,
        platform: bits & 8 != 0,
        function: false,
    };

    if kind == b'u' && matches!(code, Some(57441..=57454 | 57358..=57360)) {
        return Some(TerminalInput::ModifiersChanged(modifiers));
    }
    if kind == b'u' && code == Some(0) {
        return text.map(TerminalInput::Text);
    }

    let named = |key: &str, key_char: Option<&str>| Keystroke {
        modifiers,
        key: key.to_string(),
        key_char: key_char.map(str::to_string),
    };
    let keystroke = match (kind, code) {
        (b'A', _) | (b'u', Some(57419)) => named("up", None),
        (b'B', _) | (b'u', Some(57420)) => named("down", None),
        (b'C', _) | (b'u', Some(57418)) => named("right", None),
        (b'D', _) | (b'u', Some(57417)) => named("left", None),
        (b'H', _) | (b'~', Some(1 | 7)) | (b'u', Some(57423)) => named("home", None),
        (b'F', _) | (b'~', Some(4 | 8)) | (b'u', Some(57424)) => named("end", None),
        (b'P', _) => named("f1", None),
        (b'Q', _) => named("f2", None),
        (b'S', _) => named("f4", None),
        (b'~', Some(2)) | (b'u', Some(57425)) => named("insert", None),
        (b'~', Some(3)) | (b'u', Some(57426)) => named("delete", None),
        (b'~', Some(5)) | (b'u', Some(57421)) => named("pageup", None),
        (b'~', Some(6)) | (b'u', Some(57422)) => named("pagedown", None),
        (b'~', Some(number @ 11..=15)) => named(&format!("f{}", number - 10), None),
        (b'~', Some(number @ 17..=21)) => named(&format!("f{}", number - 11), None),
        (b'~', Some(number @ 23..=24)) => named(&format!("f{}", number - 12), None),
        (b'u', Some(number @ 57376..=57398)) => named(&format!("f{}", number - 57363), None),
        (b'u', Some(27)) => named("escape", None),
        (b'u', Some(13 | 57414)) => named("enter", Some("\n")),
        (b'u', Some(9)) => named("tab", Some("\t")),
        (b'u', Some(127)) => named("backspace", None),
        (b'u', Some(32)) => named("space", Some(" ")),
        (b'u', Some(number @ 57399..=57408)) => {
            let digit = char::from_digit(number - 57399, 10)?;
            character(digit, None, text, modifiers)
        }
        (b'u', Some(number @ 57409..=57415)) => {
            let symbol = *['.', '/', '*', '-', '+', '\n', '='].get(number as usize - 57409)?;
            character(symbol, None, text, modifiers)
        }
        (b'u', Some(number)) if !(57344..=63743).contains(&number) => {
            character(char::from_u32(number)?, shifted, text, modifiers)
        }
        _ => return None,
    };
    Some(TerminalInput::Key {
        keystroke,
        phase,
        modifiers,
    })
}

/// Names a key that types a character the way `gpui_platform_macos` does: shift stays a modifier for
/// letters, and is used up by any other key.
fn character(
    unshifted: char,
    shifted: Option<char>,
    text: Option<String>,
    mut modifiers: Modifiers,
) -> Keystroke {
    let types_text = !modifiers.control && !modifiers.platform;
    let shifted = shifted.or_else(|| {
        let mut characters = text.as_ref()?.chars();
        let first = characters.next()?;
        (modifiers.shift && characters.next().is_none()).then_some(first)
    });
    // The terminal reports the text of every key that types any, so a key without text, such as
    // a dead key, types nothing.
    let key_char = text.filter(|_| types_text);
    let key = match shifted {
        Some(shifted) if modifiers.shift && !unshifted.is_ascii_lowercase() => {
            modifiers.shift = false;
            shifted
        }
        _ => unshifted,
    };
    Keystroke {
        modifiers,
        key: key.to_string(),
        key_char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Vec<TerminalInput> {
        InputParser::default().push(bytes)
    }

    #[track_caller]
    fn keystroke(bytes: &[u8]) -> Keystroke {
        match parse(bytes).as_slice() {
            [TerminalInput::Key { keystroke, .. }] => keystroke.clone(),
            other => panic!("expected one key, got {other:?}"),
        }
    }

    #[track_caller]
    fn assert_key(bytes: &[u8], key: &str, modifiers: Modifiers, key_char: Option<&str>) {
        let keystroke = keystroke(bytes);
        assert_eq!(keystroke.key, key);
        assert_eq!(keystroke.modifiers, modifiers);
        assert_eq!(keystroke.key_char.as_deref(), key_char);
    }

    #[test]
    fn names_keys_like_the_mac_platform() {
        let none = Modifiers::default();
        assert_key(b"\x1b[97;;97u", "a", none, Some("a"));
        assert_key(b"\x1b[97:65;2;65u", "a", Modifiers::shift(), Some("A"));
        assert_key(b"\x1b[47:63;2;63u", "?", none, Some("?"));
        assert_key(b"\x1b[112;9u", "p", Modifiers::command(), None);
        assert_key(b"\x1b[50;3;64u", "2", Modifiers::alt(), Some("@"));
        assert_key(b"\x1b[27u", "escape", none, None);
        assert_key(b"\x1b[1;2A", "up", Modifiers::shift(), None);
        assert_key(b"\x1b[3~", "delete", none, None);
        assert_key(b"\x1b[24~", "f12", none, None);
        assert_key(b"\x1b[97;;225u", "a", none, Some("á"));
        assert_key(b"\x1b[180::39u", "´", none, None);
    }

    #[test]
    fn reports_key_phases() {
        for (bytes, expected) in [
            (b"\x1b[97;1:1u".as_slice(), KeyPhase::Press),
            (b"\x1b[97;1:2u", KeyPhase::Repeat),
            (b"\x1b[97;1:3u", KeyPhase::Release),
        ] {
            match parse(bytes).as_slice() {
                [TerminalInput::Key { phase, .. }] => assert_eq!(*phase, expected),
                other => panic!("expected one key, got {other:?}"),
            }
        }
    }

    #[test]
    fn waits_for_the_rest_of_a_sequence() {
        let mut parser = InputParser::default();
        assert_eq!(parser.push(b"\x1b"), vec![]);
        assert_eq!(parser.push(b"[<0;10"), vec![]);
        assert_eq!(
            parser.push(b";20M\xc3"),
            vec![TerminalInput::Mouse {
                button: 0,
                phase: MousePhase::Press,
                x: 10.,
                y: 20.,
                modifiers: Modifiers::default(),
            }]
        );
        assert_eq!(
            parser.push(b"\xa1"),
            vec![TerminalInput::Text("á".to_string())]
        );
    }

    #[test]
    fn merges_scrolling_and_movement() {
        let mut inputs = parse(b"\x1b[<65;1;1M\x1b[<65;1;1M\x1b[<64;5;6M").into_iter();
        let mut merged = inputs.next().expect("no input");
        for input in inputs {
            assert_eq!(merged.merge(input), None);
        }
        assert_eq!(
            merged,
            TerminalInput::Scroll {
                columns: 0,
                rows: 1,
                x: 5.,
                y: 6.,
                modifiers: Modifiers::default(),
            }
        );
        let click = parse(b"\x1b[<0;1;1M").remove(0);
        assert_eq!(merged.merge(click.clone()), Some(click));
    }

    #[test]
    fn reads_pastes_replies_and_focus() {
        assert_eq!(
            parse(b"\x1b[200~a\x1b[Ab\r\x1b[201~\x1b_Gi=7,p=1;OK\x1b\\\x1b[O"),
            vec![
                TerminalInput::Paste("a\x1b[Ab\n".to_string()),
                TerminalInput::GraphicsReply {
                    ok: true,
                    message: "OK".to_string()
                },
                TerminalInput::Focus(false),
            ]
        );
    }
}
