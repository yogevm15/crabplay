//! Calling the actions of a UPnP service.

use std::fmt;
use std::time::Duration;

use super::http::{exchange, Url};
use super::xml::{escape_text, Tag, Tags};
use crate::error::{Error, Result};
use crate::net::http::Response;
use crate::util::stop::Stop;

/// A service of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Its type, with the version that the device speaks.
    pub kind: String,
    /// Where it takes calls.
    pub url: Url,
}

/// Why a call failed.
#[derive(Debug)]
pub enum Failure {
    /// The device said no, with this code of UPnP or, without one, of HTTP.
    Fault(u16),
    /// It did not answer, or not in a way that makes sense.
    Broken(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Failure {
        Failure::Broken(e)
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        match failure {
            Failure::Broken(e) => e,
            fault => Error::protocol(fault.to_string()),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Failure::Fault(code) => code,
            Failure::Broken(e) => return e.fmt(f),
        };
        // AVTransport:1, section 2.4.
        let what = match code {
            401 | 602 => "it does not know that command",
            701 => "it cannot do that now",
            704 | 714 => "it does not know this format",
            705 => "it is locked",
            710 | 711 => "it cannot go to that position",
            715 => "the file is in use",
            716 => "it did not find the file",
            _ => "it refused",
        };
        write!(f, "{what} (error {code})")
    }
}

/// What an action returned, by name.
#[derive(Debug, Default)]
pub struct Reply(Vec<(String, String)>);

impl Reply {
    fn read(response: &Response) -> Reply {
        let document = String::from_utf8_lossy(&response.body);
        let values = Tags::new(&document).filter_map(|tag| match tag {
            Tag::Close(name, text) => Some((name.to_owned(), text)),
            Tag::Open(_) => None,
        });
        Reply(values.collect())
    }

    /// Without the white space around it; empty if it is not there.
    pub fn get(&self, name: &str) -> &str {
        let value = self.0.iter().find(|(n, _)| n == name);
        value.map_or("", |(_, text)| text.trim())
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(n, _)| n == name)
    }
}

impl Service {
    /// Calls `action` with `arguments`, which old devices want in the order of
    /// the specification. Waits up to `limit` for the answer.
    pub fn call(
        &self,
        action: &str,
        arguments: &[(&str, &str)],
        limit: Duration,
        stop: &Stop,
    ) -> Result<Reply, Failure> {
        let mut request = self.url.request("POST").body(
            "text/xml; charset=\"utf-8\"",
            envelope(&self.kind, action, arguments).into_bytes(),
        );
        let soap_action = format!("\"{}#{action}\"", self.kind);
        request.headers.set("SOAPAction", &*soap_action);
        let mut response = exchange(&self.url, &request, limit, stop)?;
        if response.status == 405 {
            // The other way to call, from before SOAP was common.
            request.method = "M-POST".into();
            request
                .headers
                .set(
                    "MAN",
                    "\"http://schemas.xmlsoap.org/soap/envelope/\"; ns=01",
                )
                .set("01-SOAPAction", soap_action);
            response = exchange(&self.url, &request, limit, stop)?;
        }
        let reply = Reply::read(&response);
        // Some send errors with the status 200.
        if response.is_success() && !reply.has("Fault") {
            return Ok(reply);
        }
        let code = reply.get("errorCode").parse().unwrap_or(response.status);
        debug!("{action}: error {code} {}", reply.get("errorDescription"));
        Err(Failure::Fault(code))
    }
}

fn envelope(service: &str, action: &str, arguments: &[(&str, &str)]) -> String {
    let arguments: String = arguments
        .iter()
        .map(|(name, value)| format!("<{name}>{}</{name}>", escape_text(value)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{arguments}</u:{action}></s:Body></s:Envelope>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::http::{Conn, Request, Version};
    use std::net::TcpListener;

    const KIND: &str = "urn:schemas-upnp-org:service:AVTransport:2";

    /// Calls a device that answers with these responses, one connection each.
    /// Returns the requests, too.
    fn call(answers: &[&'static str]) -> (Vec<Request>, Result<Reply, Failure>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let service = Service {
            kind: KIND.into(),
            url: Url::parse(&format!("http://{}/ctl", listener.local_addr().unwrap())).unwrap(),
        };
        let answers = answers.to_vec();
        let device = std::thread::spawn(move || {
            let answer = |answer: &str| {
                let mut conn = Conn::new(listener.accept().unwrap().0);
                let request = conn.read_request().unwrap();
                std::io::Write::write_all(conn.get_mut(), answer.as_bytes()).unwrap();
                request
            };
            answers.into_iter().map(answer).collect()
        });
        let arguments = [("InstanceID", "0"), ("CurrentURI", "http://x/?a&\"b\"")];
        let limit = Duration::from_secs(10);
        let result = service.call("SetAVTransportURI", &arguments, limit, &Stop::new());
        (device.join().unwrap(), result)
    }

    #[test]
    fn the_message() {
        let (requests, reply) = call(&["HTTP/1.1 200 OK\r\n\r\n"]);
        // Nothing to say is no error.
        assert_eq!(reply.unwrap().get("Result"), "");
        let [request] = &requests[..] else { panic!() };
        assert_eq!((&*request.method, &*request.target), ("POST", "/ctl"));
        assert_eq!(request.version, Version::Http11);
        let action = format!("\"{KIND}#SetAVTransportURI\"");
        assert_eq!(request.headers.get("SOAPAction"), Some(&*action));
        assert_eq!(request.headers.get("Connection"), Some("close"));
        let body = String::from_utf8(request.body.clone()).unwrap();
        let call = format!(
            "<s:Body><u:SetAVTransportURI xmlns:u=\"{KIND}\"><InstanceID>0</InstanceID>\
             <CurrentURI>http://x/?a&amp;\"b\"</CurrentURI></u:SetAVTransportURI></s:Body>"
        );
        assert!(body.contains(&call), "{body}");
    }

    #[test]
    fn answers() {
        let (_, reply) = call(&["HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
             10\r\n<e><RelTime> 0:0\r\nf\r\n0:05\n</RelTime>\r\n5\r\n</e>\n\r\n0\r\n\r\n"]);
        assert_eq!(reply.unwrap().get("RelTime"), "0:00:05");

        const FAULT: &str = "\r\n\r\n<s:Fault><faultcode>s:Client</faultcode><detail>\
             <UPnPError><errorCode>701</errorCode></UPnPError></detail></s:Fault>";
        for (head, body, code) in [
            ("HTTP/1.1 500 Internal Server Error", FAULT, 701),
            ("HTTP/1.1 200 OK", FAULT, 701),
            ("HTTP/1.1 500 Oops", "\r\n\r\nno XML", 500),
        ] {
            let answer: &'static str = format!("{head}{body}").leak();
            let failure = call(&[answer]).1.unwrap_err();
            assert!(
                matches!(failure, Failure::Fault(c) if c == code),
                "{failure}"
            );
        }
        let failure = call(&["garbage\r\n\r\n"]).1.unwrap_err();
        assert!(matches!(failure, Failure::Broken(_)), "{failure}");
    }

    #[test]
    fn the_other_way_to_call() {
        let (requests, reply) = call(&["HTTP/1.1 405 No\r\n\r\n", "HTTP/1.1 200 OK\r\n\r\n"]);
        reply.unwrap();
        assert_eq!(requests[1].method, "M-POST");
        assert!(requests[1].headers.contains("01-SOAPAction"));
    }
}
