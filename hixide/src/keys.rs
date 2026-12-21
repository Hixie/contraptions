/// Primary mouse button press or release at a 0-based terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseButton {
    pub down: bool,
    pub x: usize,
    pub y: usize,
}

/// 0-based terminal cell position for mouse drag and wheel events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MousePos {
    pub x: usize,
    pub y: usize,
}

/// Normalized terminal input event decoded from raw TTY bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Key {
    pub name: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub ch: Option<String>,
    pub mouse: Option<MouseButton>,
    pub at: Option<MousePos>,
    pub text: Option<String>,
}

impl Key {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn typed(text: &str) -> Self {
        if text == " " {
            Self {
                name: "space".to_owned(),
                ch: Some(" ".to_owned()),
                ..Self::default()
            }
        } else {
            Self {
                name: text.to_owned(),
                ch: Some(text.to_owned()),
                ..Self::default()
            }
        }
    }

    fn with_mods(name: impl Into<String>, mods: Modifiers) -> Self {
        Self {
            name: name.into(),
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
            ..Self::default()
        }
    }
}

/// Decoded keys and any trailing incomplete escape or UTF-8 bytes for the next read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeResult {
    pub keys: Vec<Key>,
    pub rest: Vec<u8>,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
pub(crate) const MAX_PENDING_PASTE_BYTES: usize = 64 * 1024;

/// Incrementally decode raw terminal bytes into normalized `Key` events.
pub fn decode_keys(buf: &[u8]) -> DecodeResult {
    let mut keys = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        let b = buf[i];
        if b == 0x1b {
            if i + 1 >= buf.len() {
                keys.push(Key::named("escape"));
                i += 1;
                continue;
            }
            let n = buf[i + 1];
            if n == 0x4f {
                if i + 2 >= buf.len() {
                    break;
                }
                keys.push(ss3_to_key(buf[i + 2]));
                i += 3;
                continue;
            }
            if n == 0x5b {
                if i + 2 < buf.len() && buf[i + 2] == 0x4d {
                    if i + 5 >= buf.len() {
                        break;
                    }
                    let button = i32::from(buf[i + 3]) - 32;
                    let x = usize::from(buf[i + 4]).saturating_sub(33);
                    let y = usize::from(buf[i + 5]).saturating_sub(33);
                    keys.push(mouse_to_key(button, x, y, false));
                    i += 6;
                    continue;
                }
                let mut j = i + 2;
                while j < buf.len() && (0x30..=0x3f).contains(&buf[j]) {
                    j += 1;
                }
                if j >= buf.len() {
                    break;
                }
                let params = std::str::from_utf8(&buf[i + 2..j]).unwrap_or("");
                if params == "200" && buf[j] == 0x7e {
                    let payload_start = j + 1;
                    if let Some(end) = find_subslice(buf, PASTE_END, payload_start) {
                        if end > payload_start {
                            let text =
                                String::from_utf8_lossy(&buf[payload_start..end]).into_owned();
                            keys.push(Key {
                                name: "paste".to_owned(),
                                text: Some(text),
                                ..Key::default()
                            });
                        }
                        i = end + PASTE_END.len();
                        continue;
                    }
                    if buf.len() - i <= MAX_PENDING_PASTE_BYTES {
                        break;
                    }
                    let mut flush_end = buf.len();
                    for tail_len in (1..PASTE_END.len()).rev() {
                        if flush_end >= payload_start + tail_len
                            && buf[flush_end - tail_len..] == PASTE_END[..tail_len]
                        {
                            flush_end -= tail_len;
                            break;
                        }
                    }
                    if flush_end == buf.len() && flush_end > payload_start {
                        let mut tail_start = flush_end.saturating_sub(3).max(payload_start);
                        while tail_start > payload_start && (buf[tail_start] & 0xc0) == 0x80 {
                            tail_start -= 1;
                        }
                        if let Err(err) = std::str::from_utf8(&buf[tail_start..flush_end])
                            && err.error_len().is_none()
                        {
                            flush_end = tail_start + err.valid_up_to();
                        }
                    }
                    if flush_end > payload_start && buf[flush_end - 1] == b'\r' {
                        flush_end -= 1;
                    }
                    if flush_end > payload_start {
                        let text =
                            String::from_utf8_lossy(&buf[payload_start..flush_end]).into_owned();
                        keys.push(Key {
                            name: "paste".to_owned(),
                            text: Some(text),
                            ..Key::default()
                        });
                    }
                    let mut rest = Vec::with_capacity(PASTE_START.len() + (buf.len() - flush_end));
                    rest.extend_from_slice(PASTE_START);
                    rest.extend_from_slice(&buf[flush_end..]);
                    return DecodeResult { keys, rest };
                }
                if params == "201" && buf[j] == 0x7e {
                    i = j + 1;
                    continue;
                }
                if buf[j] == 0x75 {
                    if let Some(k) = reported_key(params) {
                        keys.push(k);
                    }
                } else {
                    keys.push(csi_to_key(buf[j], params));
                }
                i = j + 1;
                continue;
            }
            if n == 0x1b {
                keys.push(Key::named("escape"));
                i += 1;
                continue;
            }
            if n < 0x20 || n == 0x7f {
                let mut k = byte_key(n);
                k.alt = true;
                keys.push(k);
                i += 2;
                continue;
            }
            if n < 0x80 {
                keys.push(Key {
                    name: char::from(n).to_string(),
                    alt: true,
                    ..Key::default()
                });
                i += 2;
                continue;
            }
            keys.push(Key::named("escape"));
            i += 1;
            continue;
        }

        if b < 0x80 {
            keys.push(byte_key(b));
            i += 1;
        } else {
            let expected = if b >= 0xf8 {
                1
            } else if b >= 0xf0 {
                4
            } else if b >= 0xe0 {
                3
            } else if b >= 0xc0 {
                2
            } else {
                1
            };
            let mut j = i + 1;
            while j < buf.len() && j - i < expected && (buf[j] & 0xc0) == 0x80 {
                j += 1;
            }
            if expected > 1 && j - i < expected && j == buf.len() {
                break;
            }
            let ch = String::from_utf8_lossy(&buf[i..j]).into_owned();
            keys.push(Key {
                name: ch.clone(),
                ch: Some(ch),
                ..Key::default()
            });
            i = j;
        }
    }
    DecodeResult {
        keys,
        rest: buf[i..].to_vec(),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

#[derive(Debug, Clone, Copy, Default)]
struct Modifiers {
    shift: bool,
    alt: bool,
    ctrl: bool,
}

fn modifier_bits(field: Option<&str>) -> u32 {
    let head = field.unwrap_or("").split(':').next().unwrap_or("");
    let digits_end = head.bytes().take_while(|b| b.is_ascii_digit()).count();
    let m = if digits_end == 0 {
        1
    } else {
        head[..digits_end].parse::<u32>().unwrap_or(1)
    };
    m.max(1) - 1
}

fn modifiers(bits: u32) -> Modifiers {
    Modifiers {
        shift: (bits & 1) != 0,
        alt: (bits & 2) != 0,
        ctrl: (bits & 4) != 0,
    }
}

fn csi_to_key(final_byte: u8, params: &str) -> Key {
    let mods = modifiers(modifier_bits(params.split(';').nth(1)));
    match final_byte {
        0x41 => Key::with_mods("up", mods),
        0x42 => Key::with_mods("down", mods),
        0x43 => Key::with_mods("right", mods),
        0x44 => Key::with_mods("left", mods),
        0x48 => Key::with_mods("home", mods),
        0x46 => Key::with_mods("end", mods),
        0x5a => Key::named("shift-tab"),
        0x50 => Key::named("f1"),
        0x51 => Key::named("f2"),
        0x52 => Key::named("f3"),
        0x53 => Key::named("f4"),
        0x4d | 0x6d => match params.strip_prefix('<') {
            Some(rest) => sgr_mouse_to_key(rest, final_byte == 0x6d),
            None => Key::named("unknown"),
        },
        0x7e => tilde_key(params, mods),
        _ => Key::named("unknown"),
    }
}

const COMMAND_BITS: u32 = 8 | 16 | 32;
const CAPS_LOCK_BIT: u32 = 64;
const FUNCTIONAL_FROM: u32 = 0xe000;
const FUNCTIONAL_TO: u32 = 0xf8ff;
const KEYPAD_TEXT_FROM: u32 = 57399;
const KEYPAD_TEXT_BYTES: &[u8] = b"0123456789./*-+\r=,";
const KEYPAD_MOVES_FROM: u32 = 57417;
const KEYPAD_MOVES_NAMES: &[&str] = &[
    "left", "right", "up", "down", "pageup", "pagedown", "home", "end", "unknown", "delete",
];

fn is_modifier_key(code: u32) -> bool {
    (57358..=57360).contains(&code) || (57441..=57454).contains(&code)
}

fn parse_code_point(field: &str) -> Option<u32> {
    if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let point = field.parse::<u32>().ok()?;
    char::from_u32(point).map(|_| point)
}

fn reported_key(params: &str) -> Option<Key> {
    let mut fields = params.split(';');
    let key_field = fields.next().unwrap_or("");
    let mod_field = fields.next();
    let text_field = fields.next().unwrap_or("");

    let mut key_parts = key_field.split(':');
    let key = key_parts.next().and_then(parse_code_point);
    let shifted = key_parts.next().and_then(parse_code_point);
    let base = key_parts.next().and_then(parse_code_point);

    let bits = modifier_bits(mod_field);
    let text: String = text_field
        .split(':')
        .filter_map(parse_code_point)
        .filter(|&cp| cp >= 0x20 && cp != 0x7f)
        .filter_map(char::from_u32)
        .collect();

    if key == Some(0) && !text.is_empty() {
        return Some(Key::typed(&text));
    }
    let Some(key_cp) = key.filter(|&k| k != 0) else {
        return Some(Key::named("unknown"));
    };
    if (bits & COMMAND_BITS) != 0 || is_modifier_key(key_cp) {
        return None;
    }

    let mods = modifiers(bits);
    if let Some(move_idx) = key_cp.checked_sub(KEYPAD_MOVES_FROM)
        && let Some(&move_name) = KEYPAD_MOVES_NAMES.get(move_idx as usize)
    {
        return Some(Key::with_mods(move_name, mods));
    }

    let keypad_byte = key_cp
        .checked_sub(KEYPAD_TEXT_FROM)
        .and_then(|idx| KEYPAD_TEXT_BYTES.get(idx as usize).copied());
    let by_base = (mods.alt || mods.ctrl) && base.is_some() && key_cp >= 0x80;
    let c: u32 = match keypad_byte {
        Some(b) => u32::from(b),
        None if by_base => base.unwrap_or(key_cp),
        None => key_cp,
    };

    if (FUNCTIONAL_FROM..=FUNCTIONAL_TO).contains(&c) {
        return Some(Key::named("unknown"));
    }
    if c == 0x09 && mods.shift {
        return Some(Key::named("shift-tab"));
    }

    let typed_cp = match shifted {
        Some(sh) if mods.shift && !by_base => sh,
        _ => c,
    };
    let ctrl_byte: Option<u8> = if c < 0x20 || c == 0x7f {
        Some(c as u8)
    } else if !mods.ctrl {
        None
    } else if typed_cp == 0x3f {
        Some(0x7f)
    } else if typed_cp == 0x20 || (0x40..0x7f).contains(&typed_cp) {
        Some((typed_cp & 0x1f) as u8)
    } else {
        None
    };

    if let Some(b) = ctrl_byte {
        let mut k = byte_key(b);
        if mods.alt {
            k.alt = true;
        }
        return Some(k);
    }

    let letter = char::from_u32(c).unwrap_or('\u{fffd}');
    let name = if !mods.shift {
        letter.to_string()
    } else if let Some(sh_ch) = shifted.filter(|_| !by_base).and_then(char::from_u32) {
        sh_ch.to_string()
    } else {
        letter.to_uppercase().to_string()
    };

    if mods.alt || mods.ctrl {
        return Some(Key {
            name,
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
            ch: if text.is_empty() { None } else { Some(text) },
            ..Key::default()
        });
    }

    let chosen = if !text.is_empty() {
        text
    } else if !mods.shift && (bits & CAPS_LOCK_BIT) != 0 {
        letter.to_uppercase().to_string()
    } else {
        name
    };
    Some(Key::typed(&chosen))
}

fn byte_key(b: u8) -> Key {
    match b {
        0x1b => Key::named("escape"),
        0x0d | 0x0a => Key::named("enter"),
        0x09 => Key::named("tab"),
        0x7f | 0x08 => Key::named("backspace"),
        0x00..=0x1f => Key {
            name: format!("ctrl-{}", char::from(b + 96)),
            ctrl: true,
            ..Key::default()
        },
        _ => Key::typed(&char::from(b).to_string()),
    }
}

fn tilde_key(params: &str, mods: Modifiers) -> Key {
    let first = params.split(';').next().unwrap_or("0");
    let digits_end = first.bytes().take_while(|b| b.is_ascii_digit()).count();
    let code = if digits_end == 0 {
        0
    } else {
        first[..digits_end].parse::<u32>().unwrap_or(0)
    };
    match code {
        1 | 7 => Key::with_mods("home", mods),
        4 | 8 => Key::with_mods("end", mods),
        3 => Key::with_mods("delete", mods),
        5 => Key::with_mods("pageup", mods),
        6 => Key::with_mods("pagedown", mods),
        11 => Key::named("f1"),
        12 => Key::named("f2"),
        13 => Key::named("f3"),
        14 => Key::named("f4"),
        15 => Key::named("f5"),
        17 => Key::named("f6"),
        18 => Key::named("f7"),
        19 => Key::named("f8"),
        20 => Key::named("f9"),
        21 => Key::named("f10"),
        23 => Key::named("f11"),
        24 => Key::named("f12"),
        _ => Key::named("unknown"),
    }
}

fn sgr_mouse_to_key(params: &str, release: bool) -> Key {
    let mut parts = params.split(';');
    let (Some(b_str), Some(c_str), Some(r_str), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Key::named("unknown");
    };
    if b_str.is_empty()
        || c_str.is_empty()
        || r_str.is_empty()
        || !b_str.bytes().all(|b| b.is_ascii_digit())
        || !c_str.bytes().all(|b| b.is_ascii_digit())
        || !r_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Key::named("unknown");
    }
    let (Ok(button), Ok(column), Ok(row)) = (
        b_str.parse::<i32>(),
        c_str.parse::<usize>(),
        r_str.parse::<usize>(),
    ) else {
        return Key::named("unknown");
    };
    mouse_to_key(
        button,
        column.saturating_sub(1),
        row.saturating_sub(1),
        release,
    )
}

fn mouse_to_key(button: i32, x: usize, y: usize, release: bool) -> Key {
    let base_button = button & !(4 | 8 | 16);
    if base_button == 0 {
        return Key {
            name: "mouse".to_owned(),
            mouse: Some(MouseButton {
                down: !release,
                x,
                y,
            }),
            ..Key::default()
        };
    }
    if release {
        return Key::named("unknown");
    }
    match base_button {
        3 => Key {
            name: "mouse".to_owned(),
            mouse: Some(MouseButton { down: false, x, y }),
            ..Key::default()
        },
        32 => Key {
            name: "drag".to_owned(),
            at: Some(MousePos { x, y }),
            ..Key::default()
        },
        64 => Key {
            name: "wheel-up".to_owned(),
            at: Some(MousePos { x, y }),
            ..Key::default()
        },
        65 => Key {
            name: "wheel-down".to_owned(),
            at: Some(MousePos { x, y }),
            ..Key::default()
        },
        _ => Key::named("unknown"),
    }
}

fn ss3_to_key(final_byte: u8) -> Key {
    match final_byte {
        0x41 => Key::named("up"),
        0x42 => Key::named("down"),
        0x43 => Key::named("right"),
        0x44 => Key::named("left"),
        0x48 => Key::named("home"),
        0x46 => Key::named("end"),
        0x50 => Key::named("f1"),
        0x51 => Key::named("f2"),
        0x52 => Key::named("f3"),
        0x53 => Key::named("f4"),
        _ => Key::named("unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(input: &[u8]) -> Vec<String> {
        decode_keys(input)
            .keys
            .into_iter()
            .map(|k| k.name)
            .collect()
    }

    fn decoded(text: &str) -> Vec<Key> {
        decode_keys(text.as_bytes()).keys
    }

    #[test]
    fn printable_controls_arrows_ss3_and_tilde() {
        let r = decode_keys(b"a/?\\ ");
        assert_eq!(
            r.keys.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "/", "?", "\\", "space"]
        );
        assert_eq!(r.keys[0].ch.as_deref(), Some("a"));
        assert_eq!(r.keys[4].ch.as_deref(), Some(" "));

        assert_eq!(names(&[0x0d, 0x0a, 0x09, 0x7f, 0x08]), vec!["enter", "enter", "tab", "backspace", "backspace"]);
        assert_eq!(names(&[0x03, 0x04, 0x06, 0x02]), vec!["ctrl-c", "ctrl-d", "ctrl-f", "ctrl-b"]);
        assert_eq!(
            names(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[Z"),
            vec!["up", "down", "right", "left", "home", "end", "shift-tab"]
        );
        assert_eq!(
            names(b"\x1bOA\x1bOB\x1bOC\x1bOD\x1bOH\x1bOF\x1bOP\x1bOQ\x1bOR\x1bOS\x1bOX"),
            vec!["up", "down", "right", "left", "home", "end", "f1", "f2", "f3", "f4", "unknown"]
        );
        assert_eq!(
            names(b"\x1b[1~\x1b[7~\x1b[4~\x1b[8~\x1b[3~\x1b[5~\x1b[6~"),
            vec!["home", "home", "end", "end", "delete", "pageup", "pagedown"]
        );
        assert_eq!(
            names(b"\x1b[11~\x1b[12~\x1b[13~\x1b[14~\x1b[15~\x1b[17~\x1b[18~\x1b[19~\x1b[20~\x1b[21~\x1b[23~\x1b[24~\x1b[99~"),
            vec!["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "unknown"]
        );
    }

    #[test]
    fn mouse_sgr_x10_and_bracketed_paste() {
        assert_eq!(
            decoded("\x1b[<64;12;7M"),
            vec![Key {
                name: "wheel-up".to_owned(),
                at: Some(MousePos { x: 11, y: 6 }),
                ..Key::default()
            }]
        );
        assert_eq!(
            decoded("\x1b[<0;12;7M\x1b[<0;13;7m\x1b[<32;12;7M"),
            vec![
                Key {
                    name: "mouse".to_owned(),
                    mouse: Some(MouseButton {
                        down: true,
                        x: 11,
                        y: 6
                    }),
                    ..Key::default()
                },
                Key {
                    name: "mouse".to_owned(),
                    mouse: Some(MouseButton {
                        down: false,
                        x: 12,
                        y: 6
                    }),
                    ..Key::default()
                },
                Key {
                    name: "drag".to_owned(),
                    at: Some(MousePos { x: 11, y: 6 }),
                    ..Key::default()
                },
            ]
        );
        for bad in ["<M", "<0M", "<0;5M", "<;;M", "<0;5;M", "<0;5;7;1M", "<65;12;7m"] {
            assert_eq!(names(format!("\x1b[{bad}").as_bytes()), vec!["unknown"]);
        }

        let x10 = decode_keys(&[0x1b, 0x5b, 0x4d, 32, 44, 39, 0x1b, 0x5b, 0x4d, 35, 33, 33]);
        assert_eq!(
            x10.keys,
            vec![
                Key {
                    name: "mouse".to_owned(),
                    mouse: Some(MouseButton {
                        down: true,
                        x: 11,
                        y: 6
                    }),
                    ..Key::default()
                },
                Key {
                    name: "mouse".to_owned(),
                    mouse: Some(MouseButton {
                        down: false,
                        x: 0,
                        y: 0
                    }),
                    ..Key::default()
                },
            ]
        );

        let partial_x10 = decode_keys(&[0x1b, 0x5b, 0x4d, 96, 33]);
        assert!(partial_x10.keys.is_empty());
        assert_eq!(partial_x10.rest, vec![0x1b, 0x5b, 0x4d, 96, 33]);

        assert_eq!(
            decoded("\x1b[200~line one\nline\x1b[A two\x1b[201~x"),
            vec![
                Key {
                    name: "paste".to_owned(),
                    text: Some("line one\nline\x1b[A two".to_owned()),
                    ..Key::default()
                },
                Key::typed("x"),
            ]
        );
        let split_paste = decode_keys(b"\x1b[200~ab\x1b[20");
        assert!(split_paste.keys.is_empty());
        let mut combined = split_paste.rest;
        combined.extend_from_slice(b"1~");
        assert_eq!(
            decode_keys(&combined).keys,
            vec![Key {
                name: "paste".to_owned(),
                text: Some("ab".to_owned()),
                ..Key::default()
            }]
        );
    }

    #[test]
    fn streaming_incomplete_utf8_csi_ss3_and_alt_prefixes() {
        let ss3_part = decode_keys(&[0x1b, 0x4f]);
        assert!(ss3_part.keys.is_empty());
        assert_eq!(ss3_part.rest, vec![0x1b, 0x4f]);

        let csi_part = decode_keys(&[0x1b, 0x5b]);
        assert!(csi_part.keys.is_empty());
        assert_eq!(csi_part.rest, vec![0x1b, 0x5b]);

        let emoji = "😀".as_bytes();
        let part1 = decode_keys(&emoji[..2]);
        assert!(part1.keys.is_empty());
        assert_eq!(part1.rest, emoji[..2]);
        let mut rest = part1.rest;
        rest.extend_from_slice(&emoji[2..]);
        let part2 = decode_keys(&rest);
        assert_eq!(part2.keys, vec![Key::typed("😀")]);
        assert!(part2.rest.is_empty());

        for stray in [0x80u8, 0xffu8] {
            let bad = decode_keys(&[stray]);
            assert_eq!(bad.keys.len(), 1);
            assert!(bad.rest.is_empty());
        }

        assert_eq!(names(&[0x1b]), vec!["escape"]);
        assert_eq!(names(&[0x1b, 0x1b]), vec!["escape", "escape"]);
        let esc_utf8 = decode_keys(&[0x1b, 0xc3, 0xa9]);
        assert_eq!(
            esc_utf8.keys,
            vec![Key::named("escape"), Key::typed("é")]
        );
        let alt_ctrl = decode_keys(&[0x1b, 0x01]).keys;
        assert_eq!(
            alt_ctrl,
            vec![Key {
                name: "ctrl-a".to_owned(),
                ctrl: true,
                alt: true,
                ..Key::default()
            }]
        );
    }

    #[test]
    fn kitty_keyboard_protocol_reported_keys() {
        assert_eq!(
            decoded("\x1b[97;;97u\x1b[97;2;65u\x1b[32;;32u"),
            vec![Key::typed("a"), Key::typed("A"), Key::typed(" ")]
        );
        assert_eq!(
            decoded("\x1b[97u\x1b[97;2u\x1b[49:33;2u\x1b[97;65u\x1b[1089::99u\x1b[1089:1057:99;2u"),
            vec![
                Key::typed("a"),
                Key::typed("A"),
                Key::typed("!"),
                Key::typed("A"),
                Key::typed("с"),
                Key::typed("С"),
            ]
        );
        assert_eq!(decoded("\x1b[97;;27:97u"), vec![Key::typed("a")]);
        assert_eq!(
            decoded("\x1b[0;;229u\x1b[0u"),
            vec![Key::typed("å"), Key::named("unknown")]
        );
        assert_eq!(
            decoded("\x1b[115;3u\x1b[115;3;223u\x1b[113:81;4u"),
            vec![
                Key {
                    name: "s".to_owned(),
                    alt: true,
                    ..Key::default()
                },
                Key {
                    name: "s".to_owned(),
                    alt: true,
                    ch: Some("ß".to_owned()),
                    ..Key::default()
                },
                Key {
                    name: "Q".to_owned(),
                    alt: true,
                    shift: true,
                    ..Key::default()
                },
            ]
        );
        assert_eq!(
            decoded("\x1b[99;5u\x1b[100;7u\x1b[104;5u\x1b[109;5u\x1b[106;5u\x1b[105;5u\x1b[91;5u\x1b[32;5u"),
            vec![
                Key {
                    name: "ctrl-c".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
                Key {
                    name: "ctrl-d".to_owned(),
                    ctrl: true,
                    alt: true,
                    ..Key::default()
                },
                Key::named("backspace"),
                Key::named("enter"),
                Key::named("enter"),
                Key::named("tab"),
                Key::named("escape"),
                Key {
                    name: "ctrl-`".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
            ]
        );
        assert_eq!(
            decoded("\x1b[47:63;6u\x1b[99:67;6u\x1b[50:64;6u"),
            vec![
                Key::named("backspace"),
                Key {
                    name: "ctrl-c".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
                Key {
                    name: "ctrl-`".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
            ]
        );
        assert_eq!(
            decoded("\x1b[1089::99;5u\x1b[1089::99;3;1089u\x1b[1089:1057:99;4u"),
            vec![
                Key {
                    name: "ctrl-c".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
                Key {
                    name: "c".to_owned(),
                    alt: true,
                    ch: Some("с".to_owned()),
                    ..Key::default()
                },
                Key {
                    name: "C".to_owned(),
                    alt: true,
                    shift: true,
                    ..Key::default()
                },
            ]
        );
        assert_eq!(
            decoded("\x1b[27u\x1b[13u\x1b[57414u\x1b[9u\x1b[9;2u\x1b[127;3u"),
            vec![
                Key::named("escape"),
                Key::named("enter"),
                Key::named("enter"),
                Key::named("tab"),
                Key::named("shift-tab"),
                Key {
                    name: "backspace".to_owned(),
                    alt: true,
                    ..Key::default()
                },
            ]
        );
        assert_eq!(
            decoded("\x1b[57400;129;49u\x1b[57400;3u\x1b[57417u\x1b[57423;5u\x1b[57426u"),
            vec![
                Key::typed("1"),
                Key {
                    name: "1".to_owned(),
                    alt: true,
                    ..Key::default()
                },
                Key::named("left"),
                Key {
                    name: "home".to_owned(),
                    ctrl: true,
                    ..Key::default()
                },
                Key::named("delete"),
            ]
        );
        assert_eq!(
            decoded("\x1b[57376u\x1b[;3u\x1b[?29u\x1b[1114112u\x1b[55296u"),
            vec![
                Key::named("unknown"),
                Key::named("unknown"),
                Key::named("unknown"),
                Key::named("unknown"),
                Key::named("unknown"),
            ]
        );
        assert_eq!(
            decoded("\x1b[115;9;115u\x1b[57441;2u\x1b[57358;65ux"),
            vec![Key::typed("x")]
        );
    }

    #[test]
    fn streaming_large_bracketed_paste_flushes_utf8_chunks_without_splitting_end_marker() {
        let mut payload = String::with_capacity(140_000);
        while payload.len() < 65_534 {
            payload.push_str("line-alpha\n");
        }
        // Place multi-byte UTF-8 scalars and control-like text across the 64 KiB boundary.
        payload.push_str("中🦀é\nq\x1b[A");
        while payload.len() < 135_000 {
            payload.push_str("βγ🦀中-tail\n");
        }

        let mut wire = Vec::with_capacity(payload.len() + 16);
        wire.extend_from_slice(b"\x1b[200~");
        wire.extend_from_slice(payload.as_bytes());
        wire.extend_from_slice(b"\x1b[201~q");

        // Below or at 64 KiB without `\x1b[201~`, paste bytes stay buffered without premature flush.
        let under_limit = decode_keys(&wire[..6 + 1024]);
        assert!(under_limit.keys.is_empty());
        assert_eq!(under_limit.rest.len(), 6 + 1024);

        // Choose split points that slice inside a multi-byte UTF-8 char (>64 KiB) and inside `\x1b[201~` (both `\x1b` and `\x1b[20`).
        let split_utf8 = {
            let mut pos = 6 + 65_540;
            while (wire[pos] & 0xc0) != 0x80 {
                pos += 1;
            }
            pos
        };
        let paste_end_pos = wire.len() - b"\x1b[201~q".len();
        let splits = [
            0,
            split_utf8,
            paste_end_pos + 1, // ends right after `\x1b` of `\x1b[201~`
            paste_end_pos + 4, // ends right after `\x1b[20` of `\x1b[201~`
            wire.len(),
        ];

        let mut leftover: Vec<u8> = Vec::new();
        let mut pasted = String::new();
        let mut non_paste: Vec<Key> = Vec::new();
        let mut paste_chunks = 0usize;

        for pair in splits.windows(2) {
            let mut input = std::mem::take(&mut leftover);
            input.extend_from_slice(&wire[pair[0]..pair[1]]);
            let res = decode_keys(&input);
            assert!(
                res.rest.len() <= MAX_PENDING_PASTE_BYTES,
                "rest exceeded 64 KiB: {}",
                res.rest.len()
            );
            leftover = res.rest;
            for k in res.keys {
                if k.name == "paste" {
                    let chunk_text = k.text.expect("paste text");
                    assert!(!chunk_text.is_empty());
                    assert!(
                        !chunk_text.contains('\u{fffd}'),
                        "corrupted multi-byte UTF-8 boundary"
                    );
                    pasted.push_str(&chunk_text);
                    paste_chunks += 1;
                } else {
                    non_paste.push(k);
                }
            }
        }

        assert!(paste_chunks >= 2);
        assert!(leftover.is_empty());
        assert_eq!(pasted, payload);
        assert_eq!(non_paste, vec![Key::typed("q")]);
    }

    #[test]
    fn standalone_paste_end_outside_paste_mode_emits_no_spurious_keys() {
        let lone = decode_keys(b"\x1b[201~");
        assert!(lone.keys.is_empty());
        assert!(lone.rest.is_empty());

        let followed = decode_keys(b"\x1b[201~j\x1b[B");
        assert_eq!(followed.keys, vec![Key::typed("j"), Key::named("down")]);
        assert!(followed.rest.is_empty());

        // An unrecognized CSI tilde code produces an `unknown` key.
        let unknown_tilde = decode_keys(b"\x1b[99~j");
        assert_eq!(
            unknown_tilde.keys,
            vec![Key::named("unknown"), Key::typed("j")]
        );
    }

    #[test]
    fn bracketed_paste_64kib_exact_boundaries_and_crlf_split_across_flush() {
        for payload_len in 65_530..=65_542 {
            let mut first_chunk = Vec::with_capacity(PASTE_START.len() + payload_len);
            first_chunk.extend_from_slice(PASTE_START);
            first_chunk.resize(PASTE_START.len() + payload_len, b'a');

            let first = decode_keys(&first_chunk);
            assert!(
                first.rest.len() <= MAX_PENDING_PASTE_BYTES,
                "payload_len={payload_len} produced rest.len()={}",
                first.rest.len()
            );
            if PASTE_START.len() + payload_len <= MAX_PENDING_PASTE_BYTES {
                assert!(first.keys.is_empty());
                assert_eq!(first.rest.len(), PASTE_START.len() + payload_len);
            } else {
                assert_eq!(first.keys.len(), 1);
                assert_eq!(first.rest, PASTE_START);
            }

            let mut second_chunk = first.rest;
            second_chunk.extend_from_slice(b"q\x1b[201~");
            let second = decode_keys(&second_chunk);
            assert!(second.rest.is_empty());

            let mut pasted = String::new();
            let mut non_paste = Vec::new();
            for k in first.keys.into_iter().chain(second.keys) {
                if k.name == "paste" {
                    pasted.push_str(k.text.as_deref().unwrap_or(""));
                } else {
                    non_paste.push(k);
                }
            }
            assert!(
                non_paste.is_empty(),
                "payload_len={payload_len} leaked non-paste keys: {non_paste:?}"
            );
            assert_eq!(pasted.len(), payload_len + 1);
            assert!(pasted.ends_with('q'));
        }

        // A `q` byte arriving after `\x1b[201~` decodes as a typed `q`.
        let after_end = decode_keys(b"\x1b[200~abc\x1b[201~q");
        assert_eq!(
            after_end.keys,
            vec![
                Key {
                    name: "paste".to_owned(),
                    text: Some("abc".to_owned()),
                    ..Key::default()
                },
                Key::typed("q"),
            ]
        );

        // When `\r\n` straddles a sixty-four-kibibyte flush boundary, `\r` stays in `rest` and
        // normalizing each paste event produces one line break. Two carriage returns produce two
        // line breaks.
        let mut cr_chunk = Vec::with_capacity(PASTE_START.len() + 65_531);
        cr_chunk.extend_from_slice(PASTE_START);
        cr_chunk.resize(PASTE_START.len() + 65_530, b'x');
        cr_chunk.push(b'\r');

        let cr_first = decode_keys(&cr_chunk);
        assert_eq!(cr_first.rest, b"\x1b[200~\r");
        assert_eq!(cr_first.keys.len(), 1);
        assert_eq!(cr_first.keys[0].text.as_ref().map(String::len), Some(65_530));

        let normalize = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");

        let mut lf_second_buf = cr_first.rest.clone();
        lf_second_buf.extend_from_slice(b"\ny\x1b[201~");
        let lf_second = decode_keys(&lf_second_buf);
        assert!(lf_second.rest.is_empty());
        assert_eq!(lf_second.keys.len(), 1);
        assert_eq!(lf_second.keys[0].text.as_deref(), Some("\r\ny"));
        let crlf_normalized = format!(
            "{}{}",
            normalize(cr_first.keys[0].text.as_deref().unwrap()),
            normalize(lf_second.keys[0].text.as_deref().unwrap())
        );
        assert_eq!(crlf_normalized.matches('\n').count(), 1);
        assert!(crlf_normalized.ends_with("x\ny"));

        let mut cr_second_buf = cr_first.rest;
        cr_second_buf.extend_from_slice(b"\ry\x1b[201~");
        let cr_second = decode_keys(&cr_second_buf);
        let crcr_normalized = format!(
            "{}{}",
            normalize(cr_first.keys[0].text.as_deref().unwrap()),
            normalize(cr_second.keys[0].text.as_deref().unwrap())
        );
        assert_eq!(crcr_normalized.matches('\n').count(), 2);
    }
}
