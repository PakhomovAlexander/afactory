//! Minimal, strict HTTP/1.1 request parser and response writer with upfront size enforcement.

use crate::error::{GatewayError, Result};

/// Parsed HTTP/1.1 request head (request line + headers).
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub framing: BodyFraming,
}

/// Request body framing derived from HTTP/1.1 headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFraming {
    ContentLength(usize),
    Chunked,
}

/// Complete parsed HTTP/1.1 request.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Case-insensitive lookup of the first matching header value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Case-insensitive iterator over all header values matching `name`.
    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Complete HTTP request target (`path`, or `path?query` when a query string is present).
    pub fn request_target(&self) -> std::borrow::Cow<'_, str> {
        match &self.query {
            Some(q) => std::borrow::Cow::Owned(format!("{}?{q}", self.path)),
            None => std::borrow::Cow::Borrowed(&self.path),
        }
    }
}

/// Serialized HTTP/1.1 response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json(status: u16, reason: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8".to_string(),
            body,
        }
    }

    pub fn from_error(err: &GatewayError) -> Self {
        let (status, reason) = err.http_status();
        let body = serde_json::to_vec(&err.to_redacted_body())
            .unwrap_or_else(|_| b"{\"schema\":\"af-gateway/error@1\",\"code\":\"internal_error\",\"message\":\"internal gateway error\"}".to_vec());
        Self::json(status, reason, body)
    }

    /// Encode this response into HTTP/1.1 wire bytes (`Connection: close`).
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        );
        let mut out = Vec::with_capacity(head.len() + self.body.len());
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(&self.body);
        out
    }
}

/// Find the end of the HTTP header block (`\r\n\r\n`), enforcing `max_header_bytes`.
pub fn find_header_end(buf: &[u8], max_header_bytes: usize) -> Result<Option<usize>> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        let header_end = pos + 4;
        if header_end > max_header_bytes {
            return Err(GatewayError::HeadersTooLarge {
                limit_bytes: max_header_bytes,
            });
        }
        return Ok(Some(header_end));
    }
    if buf.len() > max_header_bytes {
        return Err(GatewayError::HeadersTooLarge {
            limit_bytes: max_header_bytes,
        });
    }
    Ok(None)
}

/// Parse an HTTP/1.1 request head (`raw` ends with `\r\n\r\n`).
pub fn parse_request_head(raw: &[u8]) -> Result<RequestHead> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| GatewayError::BadRequest("request headers must be valid UTF-8".to_string()))?;
    let trimmed = text
        .strip_suffix("\r\n\r\n")
        .ok_or_else(|| GatewayError::BadRequest("missing header terminator".to_string()))?;
    let mut lines = trimmed.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| GatewayError::BadRequest("empty request line".to_string()))?;
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or_else(|| GatewayError::BadRequest("invalid HTTP method".to_string()))?
        .to_string();
    let target = parts
        .next()
        .filter(|p| p.starts_with('/'))
        .ok_or_else(|| GatewayError::BadRequest("invalid request target".to_string()))?;
    let version = parts
        .next()
        .ok_or_else(|| GatewayError::BadRequest("missing HTTP version".to_string()))?;
    if parts.next().is_some() || (version != "HTTP/1.1" && version != "HTTP/1.0") {
        return Err(GatewayError::BadRequest(
            "unsupported HTTP version".to_string(),
        ));
    }

    // Split route path and optional query string (path is used for routing; full request target is signed).
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), (!q.is_empty()).then(|| q.to_string())),
        None => (target.to_string(), None),
    };

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(GatewayError::BadRequest(
                "malformed header line".to_string(),
            ));
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || !name.bytes().all(is_header_token_byte) {
            return Err(GatewayError::BadRequest("invalid header name".to_string()));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value.parse::<usize>().map_err(|_| {
                GatewayError::BadRequest("invalid Content-Length header".to_string())
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(GatewayError::BadRequest(
                    "conflicting Content-Length headers".to_string(),
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            let lower = value.to_ascii_lowercase();
            if lower == "chunked" {
                is_chunked = true;
            } else {
                return Err(GatewayError::BadRequest(
                    "unsupported Transfer-Encoding".to_string(),
                ));
            }
        }
        headers.push((name.to_string(), value.to_string()));
    }

    if is_chunked && content_length.is_some() {
        return Err(GatewayError::BadRequest(
            "Transfer-Encoding and Content-Length cannot both be set".to_string(),
        ));
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else {
        BodyFraming::ContentLength(content_length.unwrap_or(0))
    };

    Ok(RequestHead {
        method,
        path,
        query,
        headers,
        framing,
    })
}

/// Maximum allowed byte length of a single HTTP/1.1 chunk size line (excluding CRLF).
pub const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;
/// Maximum allowed total byte length of HTTP/1.1 chunked trailer headers.
pub const MAX_CHUNK_TRAILER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedState {
    SizeLine,
    Data { remaining: usize },
    DataCrlf,
    Trailers { consumed_bytes: usize },
    Done,
}

/// Incremental HTTP/1.1 chunked transfer-encoding decoder.
///
/// Consumes completed chunk headers, payload bytes, CRLFs, and trailers from the caller's
/// wire buffer into the decoded body buffer while strictly enforcing:
/// - `decoded.len() <= max_body_bytes`
/// - individual chunk size line length `<= MAX_CHUNK_LINE_BYTES`
/// - total trailer header bytes `<= max_trailer_bytes`
#[derive(Debug, Clone)]
pub struct ChunkedDecoder {
    max_body_bytes: usize,
    max_trailer_bytes: usize,
    state: ChunkedState,
    decoded: Vec<u8>,
}

impl ChunkedDecoder {
    pub fn new(max_body_bytes: usize, max_trailer_bytes: usize) -> Self {
        Self {
            max_body_bytes,
            max_trailer_bytes,
            state: ChunkedState::SizeLine,
            decoded: Vec::new(),
        }
    }

    /// Consume as many complete bytes as possible from `wire`.
    ///
    /// Returns `Ok(true)` once the terminating `0\r\n...\r\n` chunk and trailers are complete,
    /// `Ok(false)` when more wire bytes are needed, or an error immediately upon protocol
    /// violation or limit exceedance.
    pub fn decode(&mut self, wire: &mut Vec<u8>) -> Result<bool> {
        let mut cursor = 0usize;
        let result = loop {
            match self.state {
                ChunkedState::SizeLine => {
                    if let Some(rel_end) = wire[cursor..].windows(2).position(|w| w == b"\r\n") {
                        if rel_end > MAX_CHUNK_LINE_BYTES {
                            break Err(GatewayError::BadRequest(
                                "chunk size line exceeds maximum length".to_string(),
                            ));
                        }
                        let Ok(size_line) = std::str::from_utf8(&wire[cursor..cursor + rel_end])
                        else {
                            break Err(GatewayError::BadRequest(
                                "chunk size line must be ASCII".to_string(),
                            ));
                        };
                        let size_hex = size_line.split(';').next().unwrap_or("").trim();
                        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            break Err(GatewayError::BadRequest("invalid chunk size".to_string()));
                        }
                        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
                            break Err(GatewayError::BadRequest("invalid chunk size".to_string()));
                        };
                        cursor += rel_end + 2;

                        if chunk_len == 0 {
                            self.state = ChunkedState::Trailers { consumed_bytes: 0 };
                        } else {
                            let new_len = self.decoded.len().saturating_add(chunk_len);
                            if new_len > self.max_body_bytes {
                                break Err(GatewayError::PayloadTooLarge {
                                    limit_bytes: self.max_body_bytes,
                                    actual_bytes: new_len,
                                });
                            }
                            self.state = ChunkedState::Data {
                                remaining: chunk_len,
                            };
                        }
                    } else {
                        if wire.len() - cursor > MAX_CHUNK_LINE_BYTES + 1 {
                            break Err(GatewayError::BadRequest(
                                "chunk size line exceeds maximum length".to_string(),
                            ));
                        }
                        break Ok(false);
                    }
                }
                ChunkedState::Data { remaining } => {
                    let avail = wire.len() - cursor;
                    if avail == 0 {
                        break Ok(false);
                    }
                    let take = avail.min(remaining);
                    self.decoded.extend_from_slice(&wire[cursor..cursor + take]);
                    cursor += take;
                    let left = remaining - take;
                    if left == 0 {
                        self.state = ChunkedState::DataCrlf;
                    } else {
                        self.state = ChunkedState::Data { remaining: left };
                        break Ok(false);
                    }
                }
                ChunkedState::DataCrlf => {
                    if wire.len() - cursor < 2 {
                        break Ok(false);
                    }
                    if &wire[cursor..cursor + 2] != b"\r\n" {
                        break Err(GatewayError::BadRequest(
                            "missing CRLF after chunk payload".to_string(),
                        ));
                    }
                    cursor += 2;
                    self.state = ChunkedState::SizeLine;
                }
                ChunkedState::Trailers { consumed_bytes } => {
                    if let Some(rel_end) = wire[cursor..].windows(2).position(|w| w == b"\r\n") {
                        if rel_end == 0 {
                            cursor += 2;
                            self.state = ChunkedState::Done;
                            break Ok(true);
                        }
                        let new_consumed = consumed_bytes.saturating_add(rel_end + 2);
                        if new_consumed > self.max_trailer_bytes {
                            break Err(GatewayError::HeadersTooLarge {
                                limit_bytes: self.max_trailer_bytes,
                            });
                        }
                        cursor += rel_end + 2;
                        self.state = ChunkedState::Trailers {
                            consumed_bytes: new_consumed,
                        };
                    } else {
                        let pending = wire.len() - cursor;
                        if consumed_bytes.saturating_add(pending) > self.max_trailer_bytes + 2 {
                            break Err(GatewayError::HeadersTooLarge {
                                limit_bytes: self.max_trailer_bytes,
                            });
                        }
                        break Ok(false);
                    }
                }
                ChunkedState::Done => break Ok(true),
            }
        };

        if cursor > 0 {
            if cursor >= wire.len() {
                wire.clear();
            } else {
                wire.drain(..cursor);
            }
        }
        result
    }

    /// Take the decoded body bytes out of the decoder.
    pub fn take_body(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.decoded)
    }

    /// Consume the decoder and return the decoded body bytes.
    pub fn into_body(self) -> Vec<u8> {
        self.decoded
    }
}

/// Incrementally decode an HTTP/1.1 chunked body while strictly enforcing `max_body_bytes`.
///
/// Returns `Ok(Some(body))` once the terminating `0\r\n...\r\n` chunk is complete,
/// `Ok(None)` if more wire bytes are needed, or `Err(PayloadTooLarge)` as soon as the
/// decoded payload would exceed `max_body_bytes`.
pub fn try_decode_chunked(buf: &[u8], max_body_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut decoder = ChunkedDecoder::new(max_body_bytes, MAX_CHUNK_TRAILER_BYTES);
    let mut wire = buf.to_vec();
    if decoder.decode(&mut wire)? {
        Ok(Some(decoder.into_body()))
    } else {
        Ok(None)
    }
}

fn is_header_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}
