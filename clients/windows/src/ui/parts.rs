//! What the views are made of: Windows' type ramp, icons, cards.

use windows_reactor::*;

// Glyphs of Segoe Fluent Icons, which Windows 10 has as Segoe MDL2 Assets.
pub const SCREEN: &str = "\u{E7F4}";
pub const VIDEO: &str = "\u{E714}";
pub const MUSIC: &str = "\u{E8D6}";
pub const SETTINGS: &str = "\u{E713}";
pub const STOP: &str = "\u{E71A}";
pub const CLOSE: &str = "\u{E711}";
pub const ERROR: &str = "\u{E783}";
pub const WARNING: &str = "\u{E7BA}";
pub const INFO: &str = "\u{E946}";
pub const WINDOW: &str = "\u{E737}";

/// The widest a column of text and controls gets.
pub const COLUMN: f64 = 560.0;
/// Around the content of a page.
pub const MARGIN: f64 = 24.0;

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

pub fn glyph(code: &str, size: f64) -> FontIcon {
    FontIcon::new().glyph(code).font_size(size)
}

pub fn column(spacing: f64, children: impl IntoViews) -> StackPanel {
    StackPanel::new().spacing(spacing).children(children)
}

pub fn row(spacing: f64, children: impl IntoViews) -> StackPanel {
    column(spacing, children).orientation(Orientation::Horizontal)
}

/// What a button says, with an icon.
pub fn labelled(icon: &str, label: &str) -> View {
    row(
        8.0,
        (
            glyph(icon, 16.0),
            TextBlock::new()
                .text(label)
                .text_trimming(TextTrimming::CharacterEllipsis),
        ),
    )
    .into()
}

pub fn card(content: impl Into<View>) -> Border {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(1.0)
        .corner_radius(4.0)
        .content(content)
}

/// A page that scrolls, its content in a column in the middle.
pub fn page(content: impl Into<View>) -> ScrollViewer {
    ScrollViewer::new().content(
        Border::new()
            .max_width(COLUMN)
            .padding(Thickness::new(MARGIN, 8.0, MARGIN, MARGIN))
            .content(content),
    )
}
