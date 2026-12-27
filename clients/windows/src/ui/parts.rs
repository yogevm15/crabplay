//! What the views are made of: Windows' type ramp, icons, cards.

use windows_reactor::*;

use super::Links;
use crate::model::{self, Look, State};

// Glyphs of Segoe Fluent Icons, which Windows 10 has as Segoe MDL2 Assets.
pub const SCREEN: &str = "\u{E7F4}";
pub const VIDEO: &str = "\u{E714}";
pub const SPEAKER: &str = "\u{E7F5}";
pub const MUSIC: &str = "\u{E8D6}";
pub const SETTINGS: &str = "\u{E713}";
pub const STOP: &str = "\u{EE95}";
pub const PLAY: &str = "\u{E768}";
pub const PAUSE: &str = "\u{E769}";
pub const MORE: &str = "\u{E712}";
pub const NEARBY: &str = "\u{EC15}";
pub const LEAVE: &str = "\u{E8A7}";
pub const CLOSE: &str = "\u{E711}";
pub const ERROR: &str = "\u{E783}";
pub const WARNING: &str = "\u{E7BA}";
pub const INFO: &str = "\u{E946}";
pub const WINDOW: &str = "\u{E737}";
pub const DONE: &str = "\u{E930}";

/// The widest a column of text and controls gets.
pub const COLUMN: f64 = 560.0;
/// Around the content of a page.
pub const MARGIN: f64 = 24.0;

/// Around each item of a grid view, to the right and below.
const GAP: f64 = 4.0;
/// Lets the last gap hang over the edge of the column.
pub const OVERHANG: Thickness = Thickness {
    left: 0.0,
    top: 0.0,
    right: -GAP,
    bottom: 0.0,
};

/// How wide the items of a grid view are that fill the column, each at least
/// `min` wide unless there is only one in a row.
pub fn item_width(state: &State, min: f64) -> f64 {
    let column = state.size.0.clamp(super::SMALLEST.0, COLUMN);
    model::item_width(column - 2.0 * MARGIN, min, GAP)
}

pub fn text(text: impl AsRef<str>, size: f64) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_size(size)
        .text_wrapping(TextWrapping::Wrap)
}

pub fn body(s: impl AsRef<str>) -> TextBlock {
    text(s, 14.0)
}

pub fn strong(s: impl AsRef<str>) -> TextBlock {
    text(s, 14.0).font_weight(FontWeight::SEMI_BOLD)
}

/// Text of less importance; as clear as the rest in a contrast theme.
pub fn quiet(s: impl AsRef<str>, size: f64, look: Look) -> TextBlock {
    text(s, size).opacity(if look.high_contrast { 1.0 } else { 0.7 })
}

/// In one line, with the whole text in a tooltip.
pub fn line(t: TextBlock) -> TextBlock {
    t.text_wrapping(TextWrapping::NoWrap)
        .text_trimming(TextTrimming::CharacterEllipsis)
        .vertical_alignment(VerticalAlignment::Center)
}

pub fn heading(s: impl AsRef<str>, size: f64) -> TextBlock {
    text(s, size)
        .font_weight(FontWeight::SEMI_BOLD)
        .automation_heading_level(AutomationHeadingLevel::Level1)
}

/// How far down an icon of 16 pixels has to be to stand beside a line of
/// text.
pub fn beside(look: Look) -> f64 {
    ((look.line(14.0) - 16.0) / 2.0).round()
}

/// A margin above only.
pub fn above(space: f64) -> Thickness {
    Thickness::new(0.0, space, 0.0, 0.0)
}

pub fn glyph(code: &str, size: f64) -> FontIcon {
    FontIcon::new().glyph(code).font_size(size)
}

pub fn column(spacing: f64, children: impl IntoViews) -> StackPanel {
    StackPanel::new().spacing(spacing).children(children)
}

pub fn row(spacing: f64, children: impl IntoViews) -> StackPanel {
    column(spacing, children).orientation(Orientation::Horizontal)
}

/// An arrow above a 10, in the style of the font: that has an icon for 10
/// seconds back, but forward only one for 30.
pub fn ten_seconds(forward: bool) -> PathIcon {
    const SIZE: f64 = 20.0;
    const BACK: &str = "M3 3 A0.5 0.5 0 0 1 4 3 V7 A0.5 0.5 0 0 1 3 7 Z \
        M3.5 6.5 H7.5 A0.5 0.5 0 0 1 7.5 7.5 H3.5 A0.5 0.5 0 0 1 3.5 6.5 Z \
        M3.09 6.72 A8.4 8.4 0 0 1 16.91 6.72 A0.5 0.5 0 0 1 16.09 7.28 \
        A7.4 7.4 0 0 0 3.91 7.28 Z";
    const FORWARD: &str = "M16 3 A0.5 0.5 0 0 1 17 3 V7 A0.5 0.5 0 0 1 16 7 Z \
        M12.5 6.5 H16.5 A0.5 0.5 0 0 1 16.5 7.5 H12.5 A0.5 0.5 0 0 1 12.5 6.5 Z \
        M3.91 7.28 A0.5 0.5 0 0 1 3.09 6.72 A8.4 8.4 0 0 1 16.91 6.72 L16.09 7.28 \
        A7.4 7.4 0 0 0 3.91 7.28 Z";
    const TEN: &str = "M7.4 10.1 A0.5 0.5 0 0 1 8 10.9 L6 12.4 A0.5 0.5 0 0 1 5.4 11.6 Z \
        M7.2 10.5 A0.5 0.5 0 0 1 8.2 10.5 V16.5 A0.5 0.5 0 0 1 7.2 16.5 Z \
        M10.2 12.5 A2.2 2.5 0 0 1 14.6 12.5 V14.5 A2.2 2.5 0 0 1 10.2 14.5 Z \
        M11.2 12.5 V14.5 A1.2 1.5 0 0 0 13.6 14.5 V12.5 A1.2 1.5 0 0 0 11.2 12.5 Z";
    let arrow = if forward { FORWARD } else { BACK };
    // F1: where parts overlap, they add up.
    let data = format!("F1 {arrow} {TEN}");
    PathIcon::new().data(data).width(SIZE).height(SIZE)
}

/// A button with an icon and a label.
pub fn action(icon: &str, label: &str) -> Button {
    let label_text = TextBlock::new()
        .text(label)
        .text_trimming(TextTrimming::CharacterEllipsis);
    Button::new()
        // Screen readers do not find the text by themselves.
        .automation_name(label)
        .content(row(8.0, (glyph(icon, 16.0), label_text)))
}

pub fn card(content: impl Into<View>) -> Border {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(1.0)
        .corner_radius(4.0)
        .content(content)
}

/// The corners of something `size` wide and high that make it a circle.
pub fn round(size: f64) -> CornerRadius {
    CornerRadius::uniform(size / 2.0)
}

/// How serious something is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Caution,
    Critical,
}

/// The colour of an icon that says so. Those for a caution are Windows' own,
/// which the library has no names for.
pub fn tone_color(tone: Tone, look: Look) -> Brush {
    match tone {
        Tone::Critical => ThemeBrush::SystemCritical.into(),
        Tone::Caution if look.high_contrast => ThemeBrush::PrimaryText.into(),
        Tone::Caution if look.dark => Color::rgb(0xFC, 0xE1, 0x00).into(),
        Tone::Caution => Color::rgb(0x9D, 0x5D, 0x00).into(),
        Tone::Plain => ThemeBrush::PrimaryText.into(),
    }
}

/// The background that goes with it.
pub fn tone_background(tone: Tone, look: Look) -> Brush {
    match tone {
        Tone::Critical => ThemeBrush::SystemCriticalBackground.into(),
        Tone::Caution if look.high_contrast => ThemeBrush::CardBackground.into(),
        Tone::Caution if look.dark => Color::rgb(0x43, 0x35, 0x19).into(),
        Tone::Caution => Color::rgb(0xFF, 0xF4, 0xCE).into(),
        Tone::Plain => ThemeBrush::CardBackground.into(),
    }
}

/// Content in a column in the middle.
fn centered(content: impl Into<View>) -> Border {
    Border::new()
        .max_width(COLUMN)
        .padding(Thickness::new(MARGIN, 8.0, MARGIN, MARGIN))
        .content(content)
}

/// A page that scrolls.
pub fn page(content: impl Into<View>, links: &Links) -> ScrollView {
    // The grid, because a scroll view does not center what has a maximum
    // width.
    ScrollView::new()
        .element_ref(&links.list.view)
        .content(Grid::new().children((centered(content),)))
}

/// A page with its buttons below, which stay in place. A line parts them
/// while something is hidden behind it.
pub fn page_with_buttons(
    content: impl Into<View>,
    buttons: impl Into<View>,
    state: &State,
    links: &Links,
) -> View {
    let line = if state.more_below { 1.0 } else { 0.0 };
    let buttons = Border::new()
        .grid_row(1)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::new(0.0, line, 0.0, 0.0))
        .padding(Thickness::new(0.0, 9.0 - line, 0.0, 0.0))
        .content(centered(buttons));
    Grid::new()
        .rows([GridLength::STAR, GridLength::Auto])
        .children((page(content, links), buttons))
        .into()
}
