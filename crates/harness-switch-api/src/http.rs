//! The request and response the API logic sees. Pure data, so every route is testable without a socket.

use std::net::IpAddr;

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Header names are lowercased.
    pub headers: Vec<(String, String)>,
    /// The socket peer. Never taken from a header such as `X-Forwarded-For`.
    pub peer: Option<IpAddr>,
    /// Only read for the one route that takes a JSON body.
    pub body: Vec<u8>,
}

impl Request {
    /// `target` is the request line's path plus optional query.
    pub fn new(
        method: &str,
        target: &str,
        headers: Vec<(String, String)>,
        peer: Option<IpAddr>,
    ) -> Self {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Self {
            method: method.to_ascii_uppercase(),
            path: path.to_owned(),
            query: parse_query(query),
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value))
                .collect(),
            peer,
            body: Vec::new(),
        }
    }

    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let digit = |offset: usize| bytes.get(i + offset).copied().and_then(hex);
                if let (Some(high), Some(low)) = (digit(1), digit(2)) {
                    out.push(high << 4 | low);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub const JSON: &str = "application/json; charset=utf-8";

impl Response {
    pub fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), JSON.to_owned())],
            body: body.to_string().into_bytes(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn text(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_percent_decoded() {
        let request = Request::new(
            "get",
            "/x?name=claude-alice%40example.com&page=2&flag",
            Vec::new(),
            None,
        );
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/x");
        assert_eq!(request.query("name"), Some("claude-alice@example.com"));
        assert_eq!(request.query("page"), Some("2"));
        assert_eq!(request.query("flag"), Some(""));
        assert_eq!(request.query("missing"), None);
    }

    #[test]
    fn a_dangling_percent_sign_stays_literal() {
        let request = Request::new("GET", "/x?a=100%&b=%4", Vec::new(), None);
        assert_eq!(request.query("a"), Some("100%"));
        assert_eq!(request.query("b"), Some("%4"));
    }
}
