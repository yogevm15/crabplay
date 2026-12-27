//! The document in which a UPnP device says what it is and what it can do.

use super::http::{exchange, Url};
use super::soap::Service;
use super::xml::{Tag, Tags};
use crate::error::Result;
use crate::util::stop::Stop;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(4);
/// Media renderers in one document at most; more than one is rare.
const MAX_RENDERERS: usize = 8;
const MAX_NAME: usize = 128;

/// A device that plays what a URL leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renderer {
    /// Its unique device name, which stays the same.
    pub udn: String,
    pub name: String,
    pub model: Option<String>,
    /// Plays, pauses and stops.
    pub transport: Service,
    /// Knows the formats.
    pub connections: Option<Service>,
}

/// Fetches the description at `url` and returns the renderers in it.
pub fn fetch(url: &Url, stop: &Stop) -> Result<Vec<Renderer>> {
    let response = exchange(url, &url.request("GET"), LIMIT, stop)?;
    let response = response.error_for_status("the description of a renderer")?;
    Ok(renderers(&String::from_utf8_lossy(&response.body), url))
}

/// What has been read of a `<device>`, or of a `<service>` in one.
#[derive(Default)]
struct Element {
    is_service: bool,
    udn: String,
    name: String,
    model: String,
    kind: String,
    control: String,
    transport: Option<(String, String)>,
    connections: Option<(String, String)>,
}

/// The renderers in the description at `url`. Speakers put theirs inside of
/// another device.
fn renderers(document: &str, url: &Url) -> Vec<Renderer> {
    let mut found: Vec<Element> = Vec::new();
    let mut open: Vec<Element> = Vec::new();
    let mut base = url.clone();
    for tag in Tags::new(document) {
        let (name, text) = match tag {
            Tag::Open(name @ ("device" | "service")) => {
                let is_service = name == "service";
                open.push(Element {
                    is_service,
                    ..Element::default()
                });
                continue;
            }
            Tag::Open(_) => continue,
            Tag::Close("device" | "service", _) => {
                let Some(done) = open.pop() else { continue };
                if !done.is_service {
                    found.push(done);
                } else if let Some(device) = open.last_mut() {
                    let slot = match service_name(&done.kind) {
                        Some("AVTransport") => &mut device.transport,
                        Some("ConnectionManager") => &mut device.connections,
                        _ => continue,
                    };
                    slot.get_or_insert((done.kind, done.control));
                }
                continue;
            }
            Tag::Close("URLBase", text) => {
                base = url.join(&text).unwrap_or(base);
                continue;
            }
            Tag::Close(name, text) => (name, text),
        };
        let Some(element) = open.last_mut() else {
            continue;
        };
        match name {
            "UDN" => element.udn = clean(&text),
            "friendlyName" => element.name = clean(&text),
            "modelName" => element.model = clean(&text),
            "serviceType" => element.kind = text.trim().to_owned(),
            "controlURL" => element.control = text,
            _ => {}
        }
    }
    let service = |(kind, control): (String, String)| {
        let url = base.join(&control)?;
        Some(Service { kind, url })
    };
    let renderer = |device: Element| {
        let model = Some(device.model).filter(|m| !m.is_empty());
        // Samsung TVs put this in front of the name.
        let name = device.name.trim_start_matches("[TV]").trim();
        let name = match name.is_empty() {
            true => model.clone()?,
            false => name.to_owned(),
        };
        Some(Renderer {
            udn: Some(device.udn).filter(|udn| !udn.is_empty())?,
            name,
            model,
            transport: service(device.transport?)?,
            connections: device.connections.and_then(service),
        })
    };
    let renderers = found.into_iter().filter_map(renderer);
    renderers.take(MAX_RENDERERS).collect()
}

/// `urn:schemas-upnp-org:service:AVTransport:1` is `AVTransport`, in any
/// version. The message to a service has to name the version it said.
fn service_name(kind: &str) -> Option<&str> {
    let name = kind.strip_prefix("urn:schemas-upnp-org:service:")?;
    name.split(':').next()
}

/// A name to show, or to compare: on one line, not too long, and without what
/// would change the text around it.
fn clean(text: &str) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    };
    let shown = text.trim().chars().filter(|&c| !hidden(c));
    shown.take(MAX_NAME).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;
    use crate::util::vectors::fixture;

    fn read(name: &str) -> Vec<Renderer> {
        let document = String::from_utf8(fixture(&format!("dlna/{name}.xml"))).unwrap();
        renderers(&document, &url())
    }

    fn url() -> Url {
        Url::parse("http://192.168.1.50:1489/dev/desc.xml").unwrap()
    }

    fn service(kind: &str, url: &str) -> Service {
        Service {
            kind: format!("urn:schemas-upnp-org:service:{kind}"),
            url: Url::parse(url).unwrap(),
        }
    }

    #[test]
    fn real_descriptions() {
        let kodi = read("kodi");
        let control = "9ef1c9b6-0000-4000-8000-0000000000a1/control.xml";
        let at = |name| format!("http://192.168.1.50:1489/{name}/{control}");
        let expected = Renderer {
            udn: "uuid:9ef1c9b6-0000-4000-8000-0000000000a1".into(),
            name: "Kodi TV".into(),
            model: Some("Kodi".into()),
            transport: service("AVTransport:1", &at("AVTransport")),
            connections: Some(service("ConnectionManager:1", &at("ConnectionManager"))),
        };
        assert_eq!(kodi, [expected]);

        let [rygel] = &read("rygel")[..] else {
            panic!()
        };
        assert_eq!(rygel.name, "GStreamer Player");
        // It wants to be asked in its own version.
        let url = "http://192.168.1.50:1489/Control/Playbin/RygelAVTransport";
        assert_eq!(rygel.transport, service("AVTransport:2", url));

        let [gmediarender] = &read("gmediarender")[..] else {
            panic!()
        };
        // From its `<URLBase>`.
        let url = "http://192.168.1.50:49494/upnp/control/rendertransport1";
        assert_eq!(gmediarender.transport, service("AVTransport:1", url));
    }

    /// A speaker and a server in one document that is not well-formed.
    #[test]
    fn a_renderer_within_another_device() {
        let service = |name: &str, url: &str| {
            format!(
                "<service><serviceType>urn:schemas-upnp-org:service:{name}:1</serviceType>\
                 <controlURL>{url}</controlURL></service>"
            )
        };
        let document = format!(
            "<root><device><friendlyName>Zone</friendlyName><UDN>uuid:1</UDN><serviceList>{}\
             </serviceList><deviceList>\
             <device><UDN>uuid:2</UDN><friendlyName>[TV] Tom & Jerry\u{202e}</friendlyName>\
             <sec:Cap>x</sec:Cap><serviceList>{}{}</serviceList></device>\
             <device><UDN>uuid:3</UDN><modelName>Only model</modelName>{}</device>\
             <device><friendlyName>No UDN</friendlyName>{}</device>\
             </deviceList></device></root>",
            service("ConnectionManager", "/zone"),
            service("AVTransport", "ctl/av"),
            service("ConnectionManager", "ctl/cm"),
            service("AVTransport", "http://10.9.9.9/other"),
            service("AVTransport", "/x"),
        );
        let found = renderers(&document, &url());
        let names: Vec<_> = found.iter().map(|r| (&*r.udn, &*r.name)).collect();
        assert_eq!(names, [("uuid:2", "Tom & Jerry"), ("uuid:3", "Only model")]);
        let control = found[0].connections.as_ref().unwrap().url.clone();
        assert_eq!(control, url().join("/dev/ctl/cm").unwrap());
        assert_eq!(
            found[1].transport.url.addr,
            "192.168.1.50:80".parse().unwrap()
        );
    }

    #[test]
    fn hostile_descriptions() {
        assert_eq!(renderers(&"<device>".repeat(30_000), &url()), []);
        let many = "<device><UDN>u</UDN><modelName>m</modelName><service><serviceType>\
             urn:schemas-upnp-org:service:AVTransport:1</serviceType></service></device>";
        assert_eq!(renderers(&many.repeat(500), &url()).len(), MAX_RENDERERS);
        let seeds = ["kodi", "rygel", "gmediarender"].map(|n| fixture(&format!("dlna/{n}.xml")));
        let mut rng = Rng::new(2);
        for _ in 0..2_000 {
            let document = rng.mutate_any(&seeds);
            for r in renderers(&String::from_utf8_lossy(&document), &url()) {
                assert!(r.name.chars().count() <= MAX_NAME);
                assert_eq!(r.transport.url.addr.ip(), url().addr.ip());
            }
        }
    }
}
