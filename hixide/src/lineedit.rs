use crate::display::{drawn_characters, shown_cells};
use crate::keys::Key;

/// First character index shown in a horizontal input field `width` columns wide,
/// scrolling minimally from `scroll` to keep `cursor` visible without leaving
/// trailing empty columns past the end of `chars`.
pub fn first_shown<S: AsRef<str>>(
    scroll: usize,
    cursor: usize,
    width: usize,
    chars: &[S],
) -> usize {
    let columns = width.max(1);
    let width_of = |i: usize| shown_cells(chars[i].as_ref()).len();
    let mut earliest = cursor;
    let mut used = if cursor < chars.len() {
        width_of(cursor)
    } else {
        1
    };
    while earliest > 0 && used + width_of(earliest - 1) <= columns {
        earliest -= 1;
        used += width_of(earliest);
    }
    let mut latest = chars.len();
    let mut tail = 1usize;
    while latest > 0 && tail + width_of(latest - 1) <= columns {
        latest -= 1;
        tail += width_of(latest);
    }
    earliest.max(scroll.min(latest).min(cursor))
}

fn is_word_cluster(cluster: &str) -> bool {
    cluster
        .bytes()
        .any(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Single-line dialog and search input editor with selection and horizontal scroll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineEdit {
    chars: Vec<String>,
    cursor: usize,
    scroll: usize,
    selected: bool,
}

impl LineEdit {
    pub fn new(value: &str) -> Self {
        let chars = drawn_characters(value);
        let cursor = chars.len();
        Self {
            chars,
            cursor,
            scroll: 0,
            selected: false,
        }
    }

    pub fn value(&self) -> String {
        self.chars.concat()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn scroll(&self) -> usize {
        self.scroll
    }

    pub fn selected(&self) -> bool {
        self.selected
    }

    pub fn select_all(&mut self, width: usize) {
        self.selected = true;
        self.set_cursor(self.chars.len(), width);
    }

    pub fn deselect(&mut self) {
        self.selected = false;
    }

    pub fn move_to(&mut self, index: usize, width: usize) {
        self.selected = false;
        let clamped = index.min(self.chars.len());
        self.set_cursor(clamped, width);
    }

    pub fn handle_key(&mut self, key: &Key, width: usize) -> bool {
        let text: Option<String> = if key.name == "paste" {
            key.text
                .as_deref()
                .map(|t| t.chars().filter(|&c| c != '\r' && c != '\n').collect())
        } else if !key.ctrl
            && let Some(ref ch) = key.ch
            && ch.chars().next().is_some_and(|c| c >= ' ')
        {
            Some(ch.clone())
        } else {
            None
        };

        let deletes = matches!(key.name.as_str(), "backspace" | "delete" | "ctrl-d");
        if self.selected && (text.is_some() || deletes) {
            self.chars.clear();
            self.cursor = 0;
            self.selected = false;
            if text.is_none() {
                self.set_cursor(0, width);
                return true;
            }
        }

        let at = self.cursor;
        let to = if let Some(ref t) = text {
            self.replace(at, at, t)
        } else if key.name == "backspace" && key.alt {
            let mut from = at;
            while from > 0 && !is_word_cluster(&self.chars[from - 1]) {
                from -= 1;
            }
            while from > 0 && is_word_cluster(&self.chars[from - 1]) {
                from -= 1;
            }
            self.replace(from, at, "")
        } else if key.name == "backspace" {
            if at > 0 {
                self.replace(at - 1, at, "")
            } else {
                0
            }
        } else if deletes {
            self.replace(at, (at + 1).min(self.chars.len()), "")
        } else if matches!(key.name.as_str(), "left" | "ctrl-b") {
            at.saturating_sub(1)
        } else if matches!(key.name.as_str(), "right" | "ctrl-f") {
            (at + 1).min(self.chars.len())
        } else if matches!(key.name.as_str(), "home" | "ctrl-a") {
            0
        } else if matches!(key.name.as_str(), "end" | "ctrl-e") {
            self.chars.len()
        } else {
            return false;
        };

        self.move_to(to, width);
        true
    }

    fn replace(&mut self, from: usize, to: usize, text: &str) -> usize {
        let mut before = self.chars[..from].concat();
        before.push_str(text);
        let mut whole = before.clone();
        whole.push_str(&self.chars[to..].concat());
        self.chars = drawn_characters(&whole);
        drawn_characters(&before).len()
    }

    fn set_cursor(&mut self, index: usize, width: usize) {
        self.cursor = index;
        self.scroll = first_shown(self.scroll, index, width, &self.chars);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(value: &str, keys: &[Key], width: usize) -> LineEdit {
        let mut line = LineEdit::new(value);
        for key in keys {
            line.handle_key(key, width);
        }
        line
    }

    #[test]
    fn insertion_paste_deletion_alt_backspace_and_selection() {
        let line = LineEdit::new("relay:8081");
        assert_eq!((line.value().as_str(), line.cursor(), line.scroll()), ("relay:8081", 10, 0));

        let ins = edited("ac", &[Key::named("left"), Key::typed("b"), Key::typed(" ")], 10);
        assert_eq!((ins.value().as_str(), ins.cursor()), ("ab c", 3));

        let pasted = edited(
            "",
            &[Key {
                name: "paste".into(),
                text: Some("relay\r\n:8081\n".into()),
                ..Key::default()
            }],
            10,
        );
        assert_eq!((pasted.value().as_str(), pasted.cursor()), ("relay:8081", 10));

        let alt_bs = Key {
            name: "backspace".into(),
            alt: true,
            ..Key::default()
        };
        assert_eq!(edited("relay.example:8081", std::slice::from_ref(&alt_bs), 10).value(), "relay.example:");
        assert_eq!(edited("relay.example: ", &[alt_bs], 10).value(), "relay.");

        let mut sel = LineEdit::new("old:1");
        sel.select_all(10);
        assert!(sel.selected());
        sel.handle_key(&Key::typed("n"), 10);
        assert_eq!((sel.value().as_str(), sel.cursor(), sel.selected()), ("n", 1, false));

        for name in ["backspace", "delete", "ctrl-d"] {
            let mut s2 = LineEdit::new("old:1");
            s2.select_all(10);
            s2.handle_key(&Key::named(name), 10);
            assert_eq!((s2.value().as_str(), s2.cursor(), s2.selected()), ("", 0, false));
        }

        let mut unhandled = LineEdit::new("abc");
        for k in [
            Key::named("tab"),
            Key::named("enter"),
            Key {
                name: "o".into(),
                alt: true,
                ..Key::default()
            },
            Key {
                name: "ctrl-x".into(),
                ch: Some("x".into()),
                ctrl: true,
                ..Key::default()
            },
        ] {
            assert!(!unhandled.handle_key(&k, 10));
        }
    }

    #[test]
    fn grapheme_clusters_wide_characters_and_first_shown() {
        let mut line = LineEdit::new("e\u{0301}👍🏽漢");
        assert_eq!(line.cursor(), 3);
        line.handle_key(&Key::named("left"), 10);
        line.handle_key(&Key::named("backspace"), 10);
        assert_eq!((line.value().as_str(), line.cursor()), ("e\u{0301}漢", 1));
        line.handle_key(&Key::named("home"), 10);
        line.handle_key(&Key::named("delete"), 10);
        assert_eq!((line.value().as_str(), line.cursor()), ("漢", 0));
        line.handle_key(&Key::named("end"), 2);
        assert_eq!((line.cursor(), line.scroll()), (1, 1));

        let ctrl_mark = edited("\x01\u{0301}z", &[Key::named("home"), Key::named("right")], 10);
        assert_eq!(ctrl_mark.cursor(), 1);
        assert_eq!(ctrl_mark.value(), "\x01\u{0301}z");

        let combining = edited("e", &[Key::typed("\u{0301}"), Key::typed("x")], 10);
        assert_eq!((combining.value().as_str(), combining.cursor()), ("e\u{0301}x", 2));

        let narrow = ["a"; 9];
        assert_eq!(first_shown(0, 3, 4, &narrow), 0);
        assert_eq!(first_shown(0, 9, 4, &narrow), 6);
        assert_eq!(first_shown(5, 7, 4, &narrow), 5);
        assert_eq!(first_shown(5, 2, 4, &narrow), 2);
        assert_eq!(first_shown(6, 5, 4, &["a"; 5]), 2);

        let wide = ["漢"; 4];
        assert_eq!(first_shown(0, 1, 5, &wide), 0);
        assert_eq!(first_shown(0, 2, 5, &wide), 1);
        assert_eq!(first_shown(0, 4, 5, &wide), 2);
    }
}
