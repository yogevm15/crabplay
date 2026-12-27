//! Which screen or window to share.

use crabplay_core::Kind;
use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Look, State, Tile};
use crate::text::{t, with};

/// The narrowest tile in which a window can be recognized.
const MIN: f64 = 143.0;

pub fn view(state: &State, links: &Links, send: &Send) -> View {
    let mut parts: Vec<View> = vec![heading(t().what_to_share, 28.0).into()];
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
            for (name, tiles) in [(t().screens, screens), (t().windows, windows)] {
                if !tiles.is_empty() {
                    parts.push(strong(name).margin(above(12.0)).into());
                    parts.push(group(name, &tiles, state, send));
                }
            }
        }
    }
    let to = state.chosen.as_ref();
    let label = to.map_or(t().share.to_owned(), |to| with(t().share_to, &to.name));
    let share = action(SCREEN, &label)
        .element_ref(&links.start.control)
        .style(ButtonStyle::Accent)
        .is_enabled(state.chosen_tile.is_some() && state.ready_for(Kind::Screen).is_some())
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .min_height(48.0)
        .on_click(send.callback(|()| Message::Share));
    // Why it cannot be shared (any more), or what else to know.
    let note = state.limit().unwrap_or(t().sound_stays_here.to_owned());
    let note = quiet(note, 12.0, state.look).text_alignment(TextAlignment::Center);
    let below = column(12.0, (note, share));
    page_with_buttons(column(8.0, parts), below, state, links)
}

fn group(name: &str, tiles: &[&Tile], state: &State, send: &Send) -> View {
    let width = item_width(state, MIN);
    let sources: Vec<_> = tiles.iter().map(|t| t.source.clone()).collect();
    let chosen = state.chosen_tile.as_ref();
    let selected = tiles.iter().position(|t| chosen.is_some_and(|c| c.is(t)));
    let items = tiles.iter().map(|t| {
        keyed(
            format!("{:?}", t.source),
            GridViewItem::new()
                .automation_name(&t.title)
                .content(tile(t, state.look, width)),
        )
    });
    let send = send.clone();
    GridView::new()
        .automation_name(name)
        .margin(OVERHANG)
        .keyed_items(items)
        .selected_index(selected)
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(source) = index.and_then(|i| sources.get(i)) {
                let _ = send.send(Message::ChooseTile(source.clone()));
            }
        })
        .into()
}

fn tile(tile: &Tile, look: Look, width: f64) -> View {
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
            title(tile, look),
        ),
    )
    .width(width)
    .margin(PADDING)
    .tooltip(&*tile.title)
}

/// Windows get two lines, always: the tiles of a grid view are as high as the
/// first one.
fn title(tile: &Tile, look: Look) -> TextBlock {
    const SIZE: f64 = 12.0;
    let lines = if tile.is_screen() { 1 } else { 2 };
    text(&tile.title, SIZE)
        .max_lines(lines)
        .min_height(f64::from(lines) * look.line(SIZE))
        .text_trimming(TextTrimming::CharacterEllipsis)
}
