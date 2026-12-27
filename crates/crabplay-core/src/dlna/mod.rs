//! UPnP media renderers, which most TVs and network speakers are, by the name
//! that people know: DLNA. A renderer gets a URL and fetches the file itself.

#[cfg(feature = "ffmpeg")]
mod ac3;
mod control;
mod description;
mod device;
#[cfg(test)]
pub mod fake;
mod formats;
mod governor;
mod http;
mod live;
mod player;
mod screen;
mod soap;
mod xml;

pub use http::Url;
pub use player::connect_player;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub use screen::check;
pub use screen::connect;

use crate::error::Result;
use crate::net::receiver::Dlna;
use crate::util::stop::Stop;
use control::Control;

/// Asks the device with the description at `url` for the renderers in it.
pub fn describe(url: &Url) -> Result<Vec<Dlna>> {
    let stop = Stop::new();
    let found = |renderer: description::Renderer| {
        let formats = Control::new(&renderer, stop.clone()).formats();
        Dlna {
            location: url.to_string(),
            addr: url.addr.ip(),
            udn: renderer.udn,
            name: renderer.name,
            model: renderer.model,
            video: formats.plays("video/"),
            audio: formats.plays("audio/"),
        }
    };
    let renderers = description::fetch(url, &stop)?;
    Ok(renderers.into_iter().map(found).collect())
}
