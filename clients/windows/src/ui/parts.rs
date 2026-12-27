//! What the views are made of: Windows' type ramp, icons, cards.

use windows_reactor::*;

use super::Links;
use crate::model::{self, Look, State};
use crate::text::right_to_left;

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
    const SIZE: f64 = 24.0;
    const BACK: &str =
        "M3.3 3.4 A0.6 0.6 0 0 1 4.5 3.4 V8.25 A0.6 0.6 0 0 1 3.3 8.25 Z M3.9 7.65 H8.7 A0.6 \
        0.6 0 0 1 8.7 8.85 H3.9 A0.6 0.6 0 0 1 3.9 7.65 Z M3.41 7.91 A10.48 10.48 0 0 1 \
        20.59 7.91 A0.6 0.6 0 0 1 19.61 8.59 A9.28 9.28 0 0 0 4.39 8.59 Z";
    const FORWARD: &str =
        "M20.7 3.4 A0.6 0.6 0 0 0 19.5 3.4 V8.25 A0.6 0.6 0 0 0 20.7 8.25 Z M20.1 7.65 H15.3 \
        A0.6 0.6 0 0 0 15.3 8.85 H20.1 A0.6 0.6 0 0 0 20.1 7.65 Z M20.59 7.91 A10.48 10.48 0 \
        0 0 3.41 7.91 A0.6 0.6 0 0 0 4.39 8.59 A9.28 9.28 0 0 1 19.61 8.59 Z";
    const TEN: &str =
        "M8.74 12.12 A0.6 0.6 0 0 1 9.46 13.08 L7.06 14.88 A0.6 0.6 0 0 1 6.34 13.92 Z M8.5 \
        12.6 A0.6 0.6 0 0 1 9.7 12.6 V20.2 A0.6 0.6 0 0 1 8.5 20.2 Z M12.1 15.1 A2.8 3.1 0 0 \
        1 17.7 15.1 V17.7 A2.8 3.1 0 0 1 12.1 17.7 Z M13.3 15.1 V17.7 A1.6 1.9 0 0 0 16.5 \
        17.7 V15.1 A1.6 1.9 0 0 0 13.3 15.1 Z";
    const MIRRORED_TEN: &str =
        "M15.26 12.12 A0.6 0.6 0 0 0 14.54 13.08 L16.94 14.88 A0.6 0.6 0 0 0 17.66 13.92 Z \
        M15.5 12.6 A0.6 0.6 0 0 0 14.3 12.6 V20.2 A0.6 0.6 0 0 0 15.5 20.2 Z M11.9 15.1 A2.8 \
        3.1 0 0 0 6.3 15.1 V17.7 A2.8 3.1 0 0 0 11.9 17.7 Z M10.7 15.1 V17.7 A1.6 1.9 0 0 1 \
        7.5 17.7 V15.1 A1.6 1.9 0 0 1 10.7 15.1 Z";
    let arrow = if forward { FORWARD } else { BACK };
    // Right to left, WinUI mirrors all of it.
    let ten = if right_to_left() { MIRRORED_TEN } else { TEN };
    // F1: where parts overlap, they add up.
    let data = format!("F1 {arrow} {ten}");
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
