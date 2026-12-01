//! The TUI's colours: Tokyo Night Moon. Every screen takes its colours from
//! here, so this is the one place to change them. They are 24-bit, so the
//! terminal has to support true colour.

use std::borrow::Cow;

use ratatui::{
    style::{Color, Modifier, Style},
    text::Line,
    widgets::Block,
};

const BACKGROUND: Color = Color::Rgb(0x22, 0x24, 0x36);
const TEXT: Color = Color::Rgb(0xc8, 0xd3, 0xf5);
const BORDER: Color = Color::Rgb(0x3b, 0x42, 0x61);
const TITLE: Color = Color::Rgb(0x82, 0xaa, 0xff);
const HEADER: Color = Color::Rgb(0xc0, 0x99, 0xff);
const DIM: Color = Color::Rgb(0x63, 0x6d, 0xa6);
const KEYS: Color = Color::Rgb(0x82, 0x8b, 0xb8);
const SELECTED_BACKGROUND: Color = Color::Rgb(0x2f, 0x33, 0x4d);
const SELECTED_TEXT: Color = Color::Rgb(0x86, 0xe1, 0xfc);
const RUNNING: Color = Color::Rgb(0xc3, 0xe8, 0x8d);
const CHANGING: Color = Color::Rgb(0xff, 0xc7, 0x77);
const WARNING: Color = Color::Rgb(0xff, 0x96, 0x6c);
const URL: Color = Color::Rgb(0x65, 0xbc, 0xff);
const ERROR: Color = Color::Rgb(0xff, 0x75, 0x7f);

/// Ordinary text on the screen's background.
pub(super) fn base() -> Style {
    Style::new().fg(TEXT).bg(BACKGROUND)
}

/// A bordered box, filled with the background. Its titles take the title
/// colour unless they bring their own, as [`keys`] does.
pub(super) fn block() -> Block<'static> {
    Block::bordered()
        .style(base())
        .border_style(Style::new().fg(BORDER))
        .title_style(Style::new().fg(TITLE))
}

/// The list of keys along the bottom edge of a box.
pub(super) fn keys<'a>(text: impl Into<Cow<'a, str>>) -> Line<'a> {
    Line::styled(text, Style::new().fg(KEYS))
}

/// The selected row of a list or table.
pub(super) fn selected() -> Style {
    Style::new().fg(SELECTED_TEXT).bg(SELECTED_BACKGROUND)
}

/// The header row of a table.
pub(super) fn header() -> Style {
    Style::new().fg(HEADER).add_modifier(Modifier::BOLD)
}

/// Text that matters less: labels, hints, and things that are stopped.
pub(super) fn dim() -> Style {
    Style::new().fg(DIM)
}

pub(super) fn running() -> Style {
    Style::new().fg(RUNNING)
}

/// Something being started, stopped or restarted.
pub(super) fn changing() -> Style {
    Style::new().fg(CHANGING)
}

/// Something in a state it shouldn't be left in.
pub(super) fn warning() -> Style {
    Style::new().fg(WARNING)
}

pub(super) fn url() -> Style {
    Style::new().fg(URL)
}

pub(super) fn error() -> Style {
    Style::new().fg(ERROR)
}
