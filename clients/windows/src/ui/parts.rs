//! What the views are made of: Windows' type ramp, icons, cards.

use windows_reactor::*;

use crate::model::{self, State};

// Glyphs of Segoe Fluent Icons, which Windows 10 has as Segoe MDL2 Assets.
pub const SCREEN: &str = "\u{E7F4}";
pub const VIDEO: &str = "\u{E714}";
pub const MUSIC: &str = "\u{E8D6}";
pub const SETTINGS: &str = "\u{E713}";
pub const STOP: &str = "\u{EE95}";
pub const CLOSE: &str = "\u{E711}";
pub const ERROR: &str = "\u{E783}";
pub const WARNING: &str = "\u{E7BA}";
pub const INFO: &str = "\u{E946}";
pub const WINDOW: &str = "\u{E737}";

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
    let column = state.width.clamp(super::SMALLEST.0, COLUMN);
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

/// Text of less importance.
pub fn quiet(s: impl AsRef<str>, size: f64) -> TextBlock {
    text(s, size).opacity(0.7)
}

pub fn heading(s: impl AsRef<str>, size: f64) -> TextBlock {
    text(s, size)
        .font_weight(FontWeight::SEMI_BOLD)
        .automation_heading_level(AutomationHeadingLevel::Level1)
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

/// Content in a column in the middle.
pub fn centered(content: impl Into<View>) -> Border {
    Border::new()
        .max_width(COLUMN)
        .padding(Thickness::new(MARGIN, 8.0, MARGIN, MARGIN))
        .content(content)
}

/// A page that scrolls.
pub fn page(content: impl Into<View>) -> ScrollViewer {
    // The grid, because a scroll viewer does not center what has a maximum
    // width.
    ScrollViewer::new().content(Grid::new().children((centered(content),)))
}
