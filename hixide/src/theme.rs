use crate::ansi::{Rgb, Style};
use crate::model::{LineBg, TokenClass};

pub mod palette {
    use crate::ansi::{Rgb, hex};

    pub const EDITOR_BG: Rgb = hex("#14161b");
    pub const SCHEMA_BG: Rgb = hex("#191c24");
    pub const CLOSURE_BG: Rgb = hex("#171a21");
    pub const SELECTION_BG: Rgb = hex("#2b313d");
    pub const PANEL: Rgb = hex("#24272f");
    pub const PANEL_HI: Rgb = hex("#343a45");
    pub const SHADOW: Rgb = hex("#0a0b0e");

    pub const FG: Rgb = hex("#abb2bf");
    pub const FG_BRIGHT: Rgb = hex("#e6e6e6");
    pub const FG_DIM: Rgb = hex("#5c6370");
    pub const INK: Rgb = hex("#1b1e24");

    pub const RED: Rgb = hex("#e06c75");
    pub const GREEN: Rgb = hex("#98c379");
    pub const YELLOW: Rgb = hex("#e5c07b");
    pub const ORANGE: Rgb = hex("#d19a66");
    pub const BLUE: Rgb = hex("#61afef");
    pub const PURPLE: Rgb = hex("#c678dd");
    pub const CYAN: Rgb = hex("#56b6c2");
    pub const WHITE: Rgb = hex("#ffffff");

    pub const ADD_BG: Rgb = hex("#172a18");
    pub const DEL_BG: Rgb = hex("#331c22");
    pub const BUTTON: Rgb = hex("#4b9e5f");

    pub const METAL: Rgb = hex("#9ba5b3");
    pub const CONTACTS: Rgb = hex("#4a5462");
    pub const LIGHT_ON: Rgb = hex("#59ff84");
}

use palette as C;

const fn fg_style(fg: Rgb) -> Style {
    Style {
        fg: Some(fg),
        bg: None,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        strikethrough: false,
    }
}

const fn fg_bold(fg: Rgb) -> Style {
    Style {
        fg: Some(fg),
        bg: None,
        bold: true,
        dim: false,
        italic: false,
        underline: false,
        strikethrough: false,
    }
}

const fn fg_bg(fg: Rgb, bg: Rgb) -> Style {
    Style {
        fg: Some(fg),
        bg: Some(bg),
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        strikethrough: false,
    }
}

const fn fg_bg_bold(fg: Rgb, bg: Rgb) -> Style {
    Style {
        fg: Some(fg),
        bg: Some(bg),
        bold: true,
        dim: false,
        italic: false,
        underline: false,
        strikethrough: false,
    }
}

pub fn style_for(cls: TokenClass) -> Style {
    match cls {
        TokenClass::Plain => fg_style(C::FG),
        TokenClass::Whitespace => Style::default(),
        TokenClass::Keyword | TokenClass::ControlKeyword | TokenClass::StorageKeyword => {
            fg_bold(C::PURPLE)
        }
        TokenClass::Operator => fg_style(C::CYAN),
        TokenClass::Punctuation => fg_style(C::FG_DIM),
        TokenClass::Bracket => fg_style(C::FG),
        TokenClass::String | TokenClass::Template => fg_style(C::GREEN),
        TokenClass::Number | TokenClass::Boolean => fg_style(C::ORANGE),
        TokenClass::Regex => fg_style(C::CYAN),
        TokenClass::Comment | TokenClass::DocComment => fg_style(C::WHITE),
        TokenClass::MarkdownQuote => fg_style(C::FG_DIM),
        TokenClass::SectionHeader => Style {
            fg: Some(C::FG_BRIGHT),
            bold: true,
            underline: true,
            ..Style::default()
        },
        TokenClass::TypeName | TokenClass::TypeKeyword => fg_style(C::YELLOW),
        TokenClass::InterfaceName => fg_bold(C::YELLOW),
        TokenClass::FunctionName => fg_bold(C::BLUE),
        TokenClass::CallName => fg_style(C::BLUE),
        TokenClass::Accent => fg_bold(C::PURPLE),
        TokenClass::SchemaKey | TokenClass::PropertyName => fg_style(C::RED),
        TokenClass::Parameter | TokenClass::Binding | TokenClass::Identifier => fg_style(C::FG),
        TokenClass::DiffAdd => fg_bold(C::GREEN),
        TokenClass::DiffDel => fg_bold(C::RED),
        TokenClass::DiffHunk => fg_bold(C::CYAN),
        TokenClass::DiffMeta => fg_style(C::FG_DIM),
    }
}

pub fn dialog_style_for(cls: TokenClass) -> Style {
    match cls {
        TokenClass::Comment | TokenClass::DocComment => fg_style(C::FG_DIM),
        TokenClass::Accent => fg_bold(C::RED),
        other => style_for(other),
    }
}

pub fn line_bg(bg: LineBg) -> Rgb {
    match bg {
        LineBg::Add => C::ADD_BG,
        LineBg::Del => C::DEL_BG,
    }
}

const BRACKET_COLORS: [Rgb; 6] = [
    C::YELLOW,
    C::CYAN,
    C::PURPLE,
    C::GREEN,
    C::BLUE,
    C::ORANGE,
];

pub fn bracket_style(depth: usize) -> Style {
    fg_bold(BRACKET_COLORS[depth % BRACKET_COLORS.len()])
}

pub fn is_token_class(name: &str) -> bool {
    TokenClass::from_name(name).is_some()
}

pub mod ui {
    use super::{C, Style, fg_bg, fg_bg_bold, fg_bold, fg_style};
    use crate::ansi::Rgb;

    pub const EDITOR_BG: Rgb = C::EDITOR_BG;
    pub const SCHEMA_REGION_BG: Rgb = C::SCHEMA_BG;
    pub const CLOSURE_REGION_BG: Rgb = C::CLOSURE_BG;
    pub const SELECTION_BG: Rgb = C::SELECTION_BG;

    pub const GUIDE: Style = fg_bg_bold(C::CYAN, C::EDITOR_BG);
    pub const WRAP_MARKER: Style = fg_bold(C::YELLOW);
    pub const END_MARK: Style = fg_style(C::FG_DIM);

    pub const STATUS_BAR: Style = fg_bg(C::FG, C::PANEL);
    pub const STATUS_KEY: Style = fg_bg_bold(C::RED, C::PANEL);
    pub const STATUS_FILE: Style = fg_bg_bold(C::FG_BRIGHT, C::PANEL);
    pub const STATUS_DIM: Style = fg_bg(C::FG_DIM, C::PANEL);
    pub const STATUS_BUSY: Style = fg_bg_bold(C::CYAN, C::PANEL);

    pub const NOTICE_BAR: Style = fg_bg(C::INK, C::CYAN);

    pub const LINE_NUMBER: Style = fg_bg(C::FG_DIM, C::EDITOR_BG);
    pub const LINE_NUMBER_CURRENT: Style = fg_bg(C::YELLOW, C::EDITOR_BG);
    pub const SEARCH_MATCH: Style = fg_bg(C::INK, C::CYAN);
    pub const SEARCH_CURRENT: Style = fg_bg_bold(C::INK, C::YELLOW);

    pub const OVERLAY_BG: Rgb = C::PANEL;
    pub const OVERLAY_BORDER: Style = fg_bold(C::WHITE);
    pub const OVERLAY_SOURCE_BORDER: Style = fg_bold(C::CYAN);
    pub const OVERLAY_HIGHLIGHT_BG: Rgb = C::PANEL_HI;
    pub const OVERLAY_SHADOW: Style = fg_bg(C::FG_DIM, C::SHADOW);
    pub const OVERLAY_TITLE: Style = fg_bold(C::FG_BRIGHT);

    pub const DIALOG_TEXT: Style = fg_style(C::FG);
    pub const DIALOG_EMPHASIS: Style = fg_bold(C::FG_BRIGHT);
    pub const DIALOG_NAME: Style = fg_bold(C::YELLOW);
    pub const DIALOG_BUSY: Style = fg_bold(C::CYAN);
    pub const DIALOG_DONE: Style = fg_bold(C::GREEN);
    pub const DIALOG_FAILED: Style = fg_bold(C::RED);

    pub const KEY_PLUG: Style = fg_bg(C::WHITE, C::METAL);
    pub const KEY_CONTACTS: Style = fg_bg(C::CONTACTS, C::METAL);
    pub const KEY_PAD: Style = fg_style(C::YELLOW);
    pub const KEY_LIGHT_ON: Style = fg_style(C::LIGHT_ON);
    pub const KEY_LIGHT_TOUCHED: Style = fg_style(C::BLUE);

    pub const BUTTON: Style = fg_bg(C::INK, C::BUTTON);
    pub const BUTTON_DEFAULT: Style = fg_bg_bold(C::WHITE, C::BUTTON);
    pub const BUTTON_KEY: Style = fg_bg_bold(C::YELLOW, C::BUTTON);
    pub const BUTTON_SHADOW: Style = fg_style(C::SHADOW);

    pub const FIELD_KEY: Style = fg_bold(C::RED);
    pub const FIELD_FOCUS: Style = fg_bg_bold(C::FG_BRIGHT, C::PANEL_HI);

    pub const INPUT_LINE: Style = fg_bg(C::FG_BRIGHT, C::EDITOR_BG);
    pub const INPUT_SELECTION: Style = fg_bg(C::INK, C::CYAN);
    pub const INPUT_ARROW: Style = fg_bg_bold(C::GREEN, C::EDITOR_BG);

    pub const SLIDER_TRACK: Style = fg_bg(C::FG_DIM, C::EDITOR_BG);
    pub const SLIDER_THUMB: Style = fg_bg_bold(C::CYAN, C::EDITOR_BG);

    pub const SCROLLBAR_TRACK: Style = fg_style(C::FG_DIM);
    pub const SCROLLBAR_THUMB: Style = fg_style(C::CYAN);
}
