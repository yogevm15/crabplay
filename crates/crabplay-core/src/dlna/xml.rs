//! Reading the XML of UPnP devices, and escaping what is sent to them.
//!
//! What devices send is often not well-formed: a bare `&` in a name, a prefix
//! nobody declared, a line before the XML declaration. And it comes from
//! anyone on the network. So this reads tag after tag, forgives what it can,
//! knows no entity but the five of XML, and does not recurse: a document
//! nested thousands of times deep would exhaust the stack of a parser that
//! does.

/// A tag, by its name without the prefix.
#[derive(Debug, PartialEq, Eq)]
pub enum Tag<'a> {
    Open(&'a str),
    /// With the text since the tag before it: that of an element which has no
    /// others in it.
    Close(&'a str, String),
}

/// The tags of a document, in order.
pub struct Tags<'a> {
    rest: &'a str,
    text: String,
    /// The end of `<name/>`, which was opened just now.
    empty: Option<&'a str>,
}

impl<'a> Tags<'a> {
    pub fn new(document: &'a str) -> Tags<'a> {
        Tags {
            rest: document,
            text: String::new(),
            empty: None,
        }
    }

    /// The text up to `end`, which is left out, too. Without an `end`, that is
    /// all there is.
    fn until(&mut self, end: &str) -> &'a str {
        let (text, rest) = self.rest.split_once(end).unwrap_or((self.rest, ""));
        self.rest = rest;
        text
    }

    /// What is in a tag, behind its `<`. A quoted `>` does not end it.
    fn tag(&mut self) -> &'a str {
        let mut quote = None;
        let end = self.rest.char_indices().find(|&(_, c)| {
            match quote {
                Some(q) if q == c => quote = None,
                None if matches!(c, '"' | '\'') => quote = Some(c),
                _ => {}
            }
            c == '>' && quote.is_none()
        });
        let (tag, rest) = match end {
            Some((i, _)) => (&self.rest[..i], &self.rest[i + 1..]),
            None => (self.rest, ""),
        };
        self.rest = rest;
        tag
    }
}

/// `u:Play xmlns:u="…"` is `Play`.
fn local_name(tag: &str) -> &str {
    let name = tag.split(|c: char| c.is_whitespace() || c == '/').next();
    let name = name.unwrap_or_default();
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

impl<'a> Iterator for Tags<'a> {
    type Item = Tag<'a>;

    fn next(&mut self) -> Option<Tag<'a>> {
        if let Some(name) = self.empty.take() {
            return Some(Tag::Close(name, String::new()));
        }
        while !self.rest.is_empty() {
            let text = self.until("<");
            unescape(text, &mut self.text);
            if self.rest.starts_with("!--") {
                self.until("-->");
            } else if let Some(data) = self.rest.strip_prefix("![CDATA[") {
                self.rest = data;
                let data = self.until("]]>");
                self.text.push_str(data);
            } else if self.rest.starts_with(['!', '?']) {
                self.tag();
            } else if !self.rest.is_empty() {
                let tag = self.tag();
                let text = std::mem::take(&mut self.text);
                if let Some(tag) = tag.strip_prefix('/') {
                    return Some(Tag::Close(local_name(tag), text));
                }
                let name = local_name(tag);
                self.empty = tag.ends_with('/').then_some(name);
                return Some(Tag::Open(name));
            }
        }
        None
    }
}

/// Appends `text` with its entities replaced. A `&` that begins none stays.
fn unescape(mut text: &str, out: &mut String) {
    while let Some((before, rest)) = text.split_once('&') {
        out.push_str(before);
        // The longest is `&#x10ffff;`.
        let entity = rest.char_indices().take(10).find(|&(_, c)| c == ';');
        let replaced = entity.and_then(|(end, _)| Some((entity_char(&rest[..end])?, end)));
        text = match replaced {
            Some((c, end)) => {
                out.push(c);
                &rest[end + 1..]
            }
            None => {
                out.push('&');
                rest
            }
        };
    }
    out.push_str(text);
}

fn entity_char(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = entity.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?)
        }
    }
}

/// `text` between two tags, or as the value of an attribute.
///
/// Titles and URLs are escaped twice, in the DIDL-Lite document and with it in
/// the SOAP message. Quotes that are escaped twice are too much for some
/// Samsung TVs, so this is not for the message.
pub fn escape(text: &str) -> String {
    escape_text(text).replace('"', "&quot;")
}

/// `text` between two tags. What XML does not allow at all is left out.
pub fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push(' '),
            '\0'..'\x20' | '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;

    /// The elements that have only text in them.
    fn leaves(document: &str) -> Vec<(&str, String)> {
        let mut open = "";
        let mut out = Vec::new();
        for tag in Tags::new(document) {
            match tag {
                Tag::Open(name) => open = name,
                Tag::Close(name, text) => {
                    if name == open {
                        out.push((name, text));
                    }
                    open = "";
                }
            }
        }
        out
    }

    #[test]
    fn reads_what_devices_send() {
        let document = "\u{feff}\n<?xml version=\"1.0\"?>\n<!DOCTYPE x>\
            <a:root xmlns:a=\"u>rn\"><!-- <x>no</x> -->\
            <name>Tom &amp; Jerry & &#x54;&#86; &nbsp; &quot;1&quot;</name>\
            <dlna:X_DOC other='<b>'>DMR-1.50</dlna:X_DOC><empty/><none a=\"1\" />\
            <data>a<![CDATA[<b>&amp;]]>c</data></a:root>";
        let expected = [
            ("name", "Tom & Jerry & TV &nbsp; \"1\""),
            ("X_DOC", "DMR-1.50"),
            ("empty", ""),
            ("none", ""),
            ("data", "a<b>&amp;c"),
        ];
        assert_eq!(leaves(document), expected.map(|(n, t)| (n, t.to_owned())));
    }

    /// Entities that stand for each other a billion times stay as they are.
    #[test]
    fn defines_no_entities() {
        let bomb = "<!DOCTYPE x [<!ENTITY a \"ha\"><!ENTITY b \"&a;&a;\">]><x>&b;</x>";
        assert_eq!(leaves(bomb), [("x", "&b;".to_owned())]);
    }

    #[test]
    fn nothing_from_the_network_harms() {
        let deep = "<a>".repeat(100_000);
        assert_eq!(Tags::new(&deep).count(), 100_000);
        let seeds = [
            "<a:b c=\"d>e\">f&amp;g</a:b>",
            "<?xml?><!--x--><![CDATA[y]]><é/>&#x10ffff;&#xd800;&;",
        ];
        let seeds = seeds.map(|s| s.as_bytes().to_vec());
        let mut rng = Rng::new(1);
        for _ in 0..20_000 {
            let document = rng.mutate_any(&seeds);
            for tag in Tags::new(&String::from_utf8_lossy(&document)) {
                let (Tag::Open(name) | Tag::Close(name, _)) = tag;
                assert!(name.len() <= document.len() * 3);
            }
        }
    }

    #[test]
    fn what_is_escaped_is_read_back() {
        let text = "a <b> & \"c\" 'd' é";
        for escaped in [escape(text), escape_text(text)] {
            let document = format!("<x>{escaped}</x>");
            assert_eq!(leaves(&document), [("x", text.to_owned())]);
        }
        assert!(!escape(text).contains('"'));
        assert_eq!(escape("a\0b\nc"), "ab c");
    }
}
