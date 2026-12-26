//! Which screen or window to share.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::{columns, State, Tile};

/// Between two tiles: the margins of a grid view's items.
const GAP: f64 = 4.0;

pub fn view(state: &State, start: &ElementRef, send: &Send) -> View {
    let mut parts: Vec<View> = vec![heading("What do you want to share?", 20.0).into()];
    match &state.tiles {
        None => parts.push(
            ProgressRing::new()
                .width(32.0)
                .height(32.0)
                .margin(48.0)
                .into(),
        ),
        Some(tiles) => {
            let (screens, windows): (Vec<&Tile>, Vec<&Tile>) =
                tiles.iter().partition(|t| t.is_screen());
            for (name, tiles) in [("Screens", screens), ("Windows", windows)] {
                if !tiles.is_empty() {
                    parts.push(
                        strong(name)
                            .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                            .into(),
                    );
                    parts.push(group(name, &tiles, state, send));
                }
            }
        }
    }
    let to = state.ready().map(|r| r.name.as_str()).unwrap_or_default();
    let share = Border::new()
        .grid_row(1)
        .max_width(COLUMN)
        .padding(Thickness::new(MARGIN, 8.0, MARGIN, MARGIN))
        .content(column(
            12.0,
            (
                quiet("The sound stays on this computer.", 12.0)
                    .text_alignment(TextAlignment::Center),
                Button::new()
                    .element_ref(start)
                    .style(ButtonStyle::Accent)
                    .is_enabled(state.chosen_tile().is_some() && state.ready().is_some())
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .min_height(48.0)
                    .on_click(send.callback(|()| Message::Share))
                    .content(labelled(SCREEN, &format!("Share to {to}"))),
            ),
        ));
    Grid::new()
        .rows([GridLength::STAR, GridLength::Auto])
        .children((page(column(8.0, parts)), share))
        .into()
}

fn group(name: &str, tiles: &[&Tile], state: &State, send: &Send) -> View {
    let (_, width) = columns(state.width.min(COLUMN) - 2.0 * MARGIN, GAP);
    let sources: Vec<_> = tiles.iter().map(|t| t.source.clone()).collect();
    let selected = sources
        .iter()
        .position(|s| Some(s) == state.chosen.as_ref());
    let items = tiles.iter().map(|t| {
        keyed(
            format!("{:?}", t.source),
            GridViewItem::new()
                .automation_name(&t.title)
                .content(tile(t, width)),
        )
    });
    let send = send.clone();
    GridView::new()
        .automation_name(name)
        // The items' right margin hangs over the edge of the column.
        .margin(Thickness::new(0.0, 0.0, -GAP, 0.0))
        .keyed_items(items)
        .selected_index(selected)
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(source) = index.and_then(|i| sources.get(i)) {
                let _ = send.send(Message::Choose(source.clone()));
            }
        })
        .into()
}

fn tile(tile: &Tile, width: f64) -> View {
    const PADDING: f64 = 8.0;
    let width = width - 2.0 * PADDING;
    let picture: View = match &tile.picture {
        Some(bytes) => Image::new()
            .source_data(EncodedImage::new(bytes.clone()))
            .stretch(Stretch::Uniform)
            .into(),
        None => glyph(if tile.is_screen() { SCREEN } else { WINDOW }, 24.0).into(),
    };
    column(
        6.0,
        (
            Border::new()
                .width(width)
                .height((width * 9.0 / 16.0).round())
                .corner_radius(4.0)
                .background(ThemeBrush::CardBackground)
                .content(picture),
            text(&tile.title, 12.0)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis),
        ),
    )
    .width(width)
    .margin(PADDING)
    .into()
}
