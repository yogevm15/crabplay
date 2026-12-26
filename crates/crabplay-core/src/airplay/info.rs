//! `GET /info`: the receiver's binary plist with its name, model, feature
//! bits and long-term key. Every field is optional: unknown or mistyped
//! values are ignored, never fatal. `raw` keeps the whole dictionary for
//! the session policy (`airplay::policy`: the canvas, audio formats).
//!
//! The Apple TV answers a plain `GET /info` with the same dictionary
//! before pairing and over the encrypted channel
//! (`tests/fixtures/airplay/appletv-info-verified.bplist`), but without
//! `displays`; other receivers (the LG) send them before pairing too.

use std::io::{Read, Write};

use crate::codec::bplist::Plist;
use crate::error::{Error, Result};
use crate::net::rtsp::RtspClient;

/// The fields of `/info` we use. `raw` keeps the whole dictionary.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub name: Option<String>,
    pub model: Option<String>,
    pub device_id: Option<String>,
    pub source_version: Option<String>,
    pub features: u64,
    /// The receiver's long-term Ed25519 key.
    pub pk: Option<Vec<u8>>,
    /// `supportedFormats.screenStream`: the screen stream's audio formats.
    pub screen_formats: Option<u64>,
    pub raw: Plist,
}

/// A 64-bit value, which bplists carry as a (possibly negative) signed
/// integer.
pub fn bits64(p: Option<&Plist>) -> Option<u64> {
    p.and_then(Plist::as_i128)
        .filter(|v| *v >= i64::MIN as i128 && *v <= u64::MAX as i128)
        .map(|v| v as u64)
}

fn string(p: Option<&Plist>) -> Option<String> {
    p.and_then(Plist::as_str).map(str::to_owned)
}

impl Info {
    /// Parses the body of a `/info` response.
    pub fn parse(body: &[u8]) -> Result<Info> {
        Info::from_plist(Plist::from_bytes(body)?)
    }

    pub fn from_plist(raw: Plist) -> Result<Info> {
        let d = raw
            .as_dict()
            .ok_or_else(|| Error::malformed("info: top level is not a dictionary"))?;
        let screen_formats = d
            .get("supportedFormats")
            .and_then(Plist::as_dict)
            .and_then(|f| bits64(f.get("screenStream")));
        Ok(Info {
            name: string(d.get("name")),
            model: string(d.get("model")),
            device_id: string(d.get("deviceID")),
            source_version: string(d.get("sourceVersion")),
            // A 64-bit field sent as a signed integer.
            features: bits64(d.get("features")).unwrap_or_default(),
            pk: d.get("pk").and_then(Plist::as_data).map(<[u8]>::to_vec),
            screen_formats,
            raw,
        })
    }
}

/// `GET /info` on a control connection (plain or encrypted).
pub fn get_info<S: Read + Write>(client: &mut RtspClient<S>) -> Result<Info> {
    let resp = client
        .request("GET", "/info", &[], None)?
        .error_for_status("info: GET /info")?;
    Info::parse(&resp.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::policy::{bit, has};
    use crate::net::http::{Conn, Version};

    fn fixture_body(rel: &str) -> Vec<u8> {
        let raw = crate::util::vectors::fixture(rel);
        let mut conn = Conn::new(crate::net::http::tests::Duplex::new(&raw));
        let resp = conn.read_response(false).unwrap();
        assert_eq!(resp.version, Version::Rtsp10);
        resp.body
    }

    #[test]
    fn unpaired_apple_tv() {
        let info = Info::parse(&fixture_body("net/appletv-info.rtsp")).unwrap();
        assert_eq!(info.model.as_deref(), Some("AppleTV6,2"));
        assert_eq!(info.name.as_deref(), Some("Livingroom"));
        assert_eq!(info.device_id.as_deref(), Some("AA:BB:CC:00:00:0A"));
        assert_eq!(info.features, 4330070159449382869);
        assert_eq!(
            crate::airplay::discovery::format_features(info.features),
            "0x4A7FDFD5,0x3C177FDE"
        );
        assert_eq!(info.pk.as_deref(), Some(&(0..32).collect::<Vec<u8>>()[..]));
        assert!(has(info.features, bit::PTP) && has(info.features, bit::MULTI_CODEC));
        assert!(info.raw.get("displays").is_none());
    }

    #[test]
    fn verified_apple_tv() {
        // Captured over the encrypted channel after pair-verify.
        let body = crate::util::vectors::fixture("airplay/appletv-info-verified.bplist");
        let info = Info::parse(&body).unwrap();
        assert_eq!(info.model.as_deref(), Some("AppleTV6,2"));
        assert_eq!(info.device_id.as_deref(), Some("AA:BB:CC:00:00:0A"));
        assert_eq!(info.source_version.as_deref(), Some("960.13.1"));
        assert_eq!(info.features, 4330070159449382869);
        assert_eq!(info.pk.as_deref(), Some(&(0..32).collect::<Vec<u8>>()[..]));
        assert_eq!(info.screen_formats, Some(21235712));
        assert!(has(info.features, bit::SCREEN_MIRRORING));
    }

    #[test]
    fn lenient_fields() {
        let p = Plist::dict()
            .with("features", -1i64)
            .with("name", 5i64)
            .with("supportedFormats", Plist::dict().with("screenStream", "x"));
        let info = Info::from_plist(p).unwrap();
        assert_eq!(info.features, u64::MAX);
        assert_eq!(info.name, None);
        assert_eq!(info.screen_formats, None);
        assert!(Info::from_plist(Plist::from("x")).is_err());
        assert!(Info::parse(b"bplist00garbage").is_err());
    }
}
