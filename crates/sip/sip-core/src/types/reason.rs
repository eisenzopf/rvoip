//! Reason header as defined in RFC 3326
//!
//! The Reason header field provides information on why a SIP request was issued,
//! often conveying details about a call failure or a redirection reason.
//!
//! # Format
//!
//! ```text
//! Reason: protocol ;cause=code ;text="comment"
//! ```
//!
//! # Examples
//!
//! ```text
//! Reason: SIP ;cause=200 ;text="Call completed elsewhere"
//! Reason: Q.850 ;cause=16 ;text="Terminated"
//! ```
//!
//! A single `Reason` header can carry several comma-separated values, one per
//! protocol, as carriers send for example
//! `Reason: SIP;cause=200;text="Call completed elsewhere", Q.850;cause=16`.
//! [`Reason`] holds one value; use [`Reason::parse_all`] or
//! [`Reason::all_from_headers`] to read every value.

use std::fmt::{self, Write as _};
use std::str::FromStr;

use crate::error::{Error, Result};
use crate::types::headers::HeaderValue;
use crate::types::headers::{Header, HeaderName, TypedHeader, TypedHeaderTrait};
use serde::{Deserialize, Serialize};

/// The Reason header as defined in RFC 3326.
///
/// This header is used to indicate why a particular SIP request was generated,
/// particularly for requests like BYE and CANCEL that terminate dialogs or
/// transactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reason {
    /// The protocol causing the event (e.g., "SIP", "Q.850")
    protocol: String,

    /// The protocol cause value
    cause: u16,

    /// Optional human-readable text explaining the reason
    text: Option<String>,
}

impl Reason {
    /// Create a new Reason header with the given protocol, cause, and optional text
    ///
    /// # Arguments
    ///
    /// * `protocol` - The protocol identifier (e.g., "SIP", "Q.850")
    /// * `cause` - The cause code (e.g., 200, 486, 603)
    /// * `text` - Optional text explaining the reason
    ///
    /// # Returns
    ///
    /// A new Reason header
    ///
    /// # Example
    ///
    /// ```
    /// use rvoip_sip_core::types::reason::Reason;
    ///
    /// let reason = Reason::new("SIP", 486, Some("Busy Here"));
    /// ```
    pub fn new(protocol: impl Into<String>, cause: u16, text: Option<impl Into<String>>) -> Self {
        Self {
            protocol: protocol.into(),
            cause,
            text: text.map(Into::into),
        }
    }

    /// Get the protocol value
    ///
    /// # Returns
    ///
    /// The protocol string
    pub fn protocol(&self) -> &str {
        &self.protocol
    }

    /// Get the cause code
    ///
    /// # Returns
    ///
    /// The cause code
    pub fn cause(&self) -> u16 {
        self.cause
    }

    /// Get the text value, if any
    ///
    /// # Returns
    ///
    /// The text, if present
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// Set the text value
    ///
    /// # Arguments
    ///
    /// * `text` - The new text value
    pub fn set_text(&mut self, text: Option<impl Into<String>>) {
        self.text = text.map(Into::into);
    }

    /// Set the cause code
    ///
    /// # Arguments
    ///
    /// * `cause` - The new cause code
    pub fn set_cause(&mut self, cause: u16) {
        self.cause = cause;
    }

    /// Create a `Q.850` Reason value (RFC 3326, ITU-T Q.850).
    ///
    /// Named cause values are in [`crate::types::q850`].
    ///
    /// # Example
    ///
    /// ```
    /// use rvoip_sip_core::types::{q850, reason::Reason};
    ///
    /// let reason = Reason::q850(q850::NORMAL_CLEARING, Some("Normal call clearing"));
    /// assert!(reason.is_q850());
    /// assert_eq!(reason.to_string(), "Q.850 ;cause=16 ;text=\"Normal call clearing\"");
    /// ```
    pub fn q850(cause: u16, text: Option<impl Into<String>>) -> Self {
        Self::new(crate::types::q850::PROTOCOL, cause, text)
    }

    /// Whether the protocol is `SIP` (compared case-insensitively).
    pub fn is_sip(&self) -> bool {
        self.protocol.eq_ignore_ascii_case("SIP")
    }

    /// Whether the protocol is `Q.850` (compared case-insensitively).
    pub fn is_q850(&self) -> bool {
        self.protocol
            .eq_ignore_ascii_case(crate::types::q850::PROTOCOL)
    }

    /// Parse every comma-separated value of a `Reason` header value.
    ///
    /// Commas, semicolons and escaped quotes inside a quoted `text` parameter
    /// do not split values. Empty list elements are skipped. Fails if any
    /// value is malformed or if there is no value at all.
    ///
    /// # Example
    ///
    /// ```
    /// use rvoip_sip_core::types::reason::Reason;
    ///
    /// let all = Reason::parse_all(
    ///     "SIP;cause=200;text=\"Call completed elsewhere\", Q.850;cause=16",
    /// )
    /// .unwrap();
    /// assert_eq!(all.len(), 2);
    /// assert_eq!(all[0].cause(), 200);
    /// assert_eq!(all[1].protocol(), "Q.850");
    /// assert_eq!(all[1].cause(), 16);
    /// ```
    pub fn parse_all(s: &str) -> Result<Vec<Self>> {
        let values = split_unquoted(s, ',')
            .into_iter()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(parse_single_reason)
            .collect::<Result<Vec<_>>>()?;
        if values.is_empty() {
            return Err(Error::ParseError("Empty Reason header".to_string()));
        }
        Ok(values)
    }

    /// Collect every Reason value from a message's headers, in order.
    ///
    /// This reads each `Reason` header, including a header with several
    /// comma-separated values (which the typed-header parser keeps as
    /// received, as `TypedHeader::Other`). Values that don't parse are
    /// skipped.
    ///
    /// # Example
    ///
    /// ```
    /// use rvoip_sip_core::types::headers::{HeaderName, HeaderValue, TypedHeader};
    /// use rvoip_sip_core::types::reason::Reason;
    ///
    /// let headers = vec![TypedHeader::Other(
    ///     HeaderName::Reason,
    ///     HeaderValue::text("SIP;cause=200;text=\"Call completed elsewhere\", Q.850;cause=16"),
    /// )];
    /// let all = Reason::all_from_headers(&headers);
    /// assert_eq!(all.len(), 2);
    /// assert!(all[1].is_q850());
    /// ```
    pub fn all_from_headers(headers: &[TypedHeader]) -> Vec<Self> {
        let mut reasons = Vec::new();
        for header in headers {
            match header {
                TypedHeader::Reason(reason) => reasons.push(reason.clone()),
                TypedHeader::Other(HeaderName::Reason, value) => {
                    let value = value.to_string();
                    reasons.extend(
                        split_unquoted(&value, ',')
                            .into_iter()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .filter_map(|value| parse_single_reason(value).ok()),
                    );
                }
                _ => {}
            }
        }
        reasons
    }
}

/// Split `s` at each `separator` that is outside a quoted string. Inside a
/// quoted string a backslash escapes the next character (RFC 3261
/// `quoted-pair`).
fn split_unquoted(s: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, c) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if in_quotes && c == '\\' {
            escaped = true;
        } else if c == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && c == separator {
            parts.push(&s[start..index]);
            start = index + c.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Remove the surrounding quotes of a quoted string and undo its escapes.
/// A value without surrounding quotes is returned as it is.
fn unquote(value: &str) -> String {
    let value = value.trim();
    if !(value.len() >= 2 && value.starts_with('"') && value.ends_with('"')) {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() - 2);
    let mut chars = value[1..value.len() - 1].chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse one Reason value (`protocol *(SEMI reason-param)`).
fn parse_single_reason(s: &str) -> Result<Reason> {
    let parts: Vec<&str> = split_unquoted(s.trim(), ';')
        .into_iter()
        .map(str::trim)
        .collect();

    // First part is the protocol
    let protocol = parts[0].to_string();

    // Parse cause and text from the parameters
    let mut cause: Option<u16> = None;
    let mut text: Option<String> = None;

    for part in &parts[1..] {
        let Some((name, value)) = part.split_once('=') else {
            continue; // Ignore flag parameters
        };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("cause") {
            match value.parse::<u16>() {
                Ok(c) => cause = Some(c),
                Err(_) => return Err(Error::ParseError(format!("Invalid cause value: {}", value))),
            }
        } else if name.eq_ignore_ascii_case("text") {
            text = Some(unquote(value));
        }
        // Ignore other parameters
    }

    match cause {
        Some(c) => Ok(Reason {
            protocol,
            cause: c,
            text,
        }),
        None => Err(Error::ParseError(
            "Missing required 'cause' parameter".to_string(),
        )),
    }
}

/// Whether `c` may not appear on the wire inside a Reason value.
///
/// RFC 3261 §25.1 allows no CR or LF in a quoted-string, not even as a
/// quoted-pair, and no other control character outside a quoted-pair.
/// HTAB is linear whitespace and stays.
fn is_wire_control(c: char) -> bool {
    c.is_ascii_control() && c != '\t'
}

/// Write `value`, replacing each run of control characters with one space,
/// so application text can never end the header line or start a new one.
/// With `quote`, also escape `"` and `\` for a quoted-string.
fn write_sanitized(f: &mut fmt::Formatter<'_>, value: &str, quote: bool) -> fmt::Result {
    let mut in_control_run = false;
    for c in value.chars() {
        if is_wire_control(c) {
            if !in_control_run {
                f.write_char(' ')?;
                in_control_run = true;
            }
            continue;
        }
        in_control_run = false;
        if quote && (c == '"' || c == '\\') {
            f.write_char('\\')?;
        }
        f.write_char(c)?;
    }
    Ok(())
}

impl fmt::Display for Reason {
    /// Render the value for the wire.
    ///
    /// The `text` parameter is a quoted-string: `"` and `\` are escaped, and
    /// each run of control characters other than HTAB (CR and LF included)
    /// becomes one space, so application-supplied text cannot break the
    /// header. Control characters in the protocol are replaced the same way.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_sanitized(f, &self.protocol, false)?;
        write!(f, " ;cause={}", self.cause)?;

        if let Some(text) = &self.text {
            f.write_str(" ;text=\"")?;
            write_sanitized(f, text, true)?;
            f.write_str("\"")?;
        }

        Ok(())
    }
}

impl FromStr for Reason {
    type Err = Error;

    /// Parse a Reason value.
    ///
    /// If the input holds several comma-separated values, this returns the
    /// first one; use [`Reason::parse_all`] to read them all.
    fn from_str(s: &str) -> Result<Self> {
        let first = split_unquoted(s, ',')
            .into_iter()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .ok_or_else(|| Error::ParseError("Empty Reason header".to_string()))?;
        parse_single_reason(first)
    }
}

impl TypedHeaderTrait for Reason {
    type Name = HeaderName;

    fn header_name() -> Self::Name {
        HeaderName::Reason
    }

    fn to_header(&self) -> Header {
        Header::new(Self::header_name(), HeaderValue::text(&self.to_string()))
    }

    fn from_header(header: &Header) -> Result<Self> {
        if header.name != HeaderName::Reason {
            return Err(Error::InvalidHeader(format!(
                "Expected Reason header, got {:?}",
                header.name
            )));
        }

        let value = header.value.to_string();
        Reason::from_str(&value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reason_new() {
        let reason = Reason::new("SIP", 486, Some("Busy Here"));
        assert_eq!(reason.protocol(), "SIP");
        assert_eq!(reason.cause(), 486);
        assert_eq!(reason.text(), Some("Busy Here"));
    }

    #[test]
    fn test_reason_display() {
        let reason = Reason::new("SIP", 486, Some("Busy Here"));
        assert_eq!(reason.to_string(), "SIP ;cause=486 ;text=\"Busy Here\"");

        let reason = Reason::new("Q.850", 16, None::<String>);
        assert_eq!(reason.to_string(), "Q.850 ;cause=16");
    }

    #[test]
    fn test_reason_from_str() {
        let reason = Reason::from_str("SIP ;cause=486 ;text=\"Busy Here\"").unwrap();
        assert_eq!(reason.protocol(), "SIP");
        assert_eq!(reason.cause(), 486);
        assert_eq!(reason.text(), Some("Busy Here"));

        let reason = Reason::from_str("Q.850;cause=16").unwrap();
        assert_eq!(reason.protocol(), "Q.850");
        assert_eq!(reason.cause(), 16);
        assert_eq!(reason.text(), None);
    }

    #[test]
    fn test_reason_multiple_values() {
        let input = "SIP;cause=200;text=\"Call completed elsewhere\", Q.850;cause=16";

        // FromStr keeps returning one value: the first.
        let first = Reason::from_str(input).unwrap();
        assert_eq!(first.protocol(), "SIP");
        assert_eq!(first.cause(), 200);
        assert_eq!(first.text(), Some("Call completed elsewhere"));

        let all = Reason::parse_all(input).unwrap();
        assert_eq!(
            all,
            vec![
                Reason::new("SIP", 200, Some("Call completed elsewhere")),
                Reason::q850(16, None::<String>),
            ]
        );
        assert!(all[0].is_sip() && !all[0].is_q850());
        assert!(all[1].is_q850() && !all[1].is_sip());

        assert!(Reason::parse_all("").is_err());
        assert!(Reason::parse_all(" , ").is_err());
        assert!(Reason::parse_all("SIP;cause=200, Q.850").is_err());
    }

    #[test]
    fn test_reason_quoted_text_with_separators_and_escapes() {
        let input = r#"Q.850;cause=16;text="a; b, \"c\" \\ d", SIP ;cause=487"#;
        let all = Reason::parse_all(input).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].cause(), 16);
        assert_eq!(all[0].text(), Some(r#"a; b, "c" \ d"#));
        assert_eq!(all[1].protocol(), "SIP");
        assert_eq!(all[1].cause(), 487);

        // Display escapes the text so it round-trips.
        let rendered = all[0].to_string();
        assert_eq!(rendered, r#"Q.850 ;cause=16 ;text="a; b, \"c\" \\ d""#);
        assert_eq!(Reason::from_str(&rendered).unwrap(), all[0]);
    }

    #[test]
    fn test_reason_text_control_characters_never_reach_the_wire() {
        let reason = Reason::q850(16, Some("a\r\nb"));
        assert_eq!(reason.to_string(), r#"Q.850 ;cause=16 ;text="a b""#);
        // The stored value is what the application gave.
        assert_eq!(reason.text(), Some("a\r\nb"));

        // Bare CR, bare LF, a header-injection attempt, other controls and
        // DEL each collapse to one space per run; HTAB stays.
        for (text, wire) in [
            ("a\rb", "a b"),
            ("a\nb", "a b"),
            ("a\r\n\r\nb", "a b"),
            ("x\r\nX-Injected: 1", "x X-Injected: 1"),
            ("nul\0bell\x07del\x7f", "nul bell del "),
            ("\r\nleading", " leading"),
            ("tab\tkept", "tab\tkept"),
            ("quote \"\r\n\\", r#"quote \" \\"#),
        ] {
            let rendered = Reason::q850(16, Some(text)).to_string();
            assert_eq!(
                rendered,
                format!("Q.850 ;cause=16 ;text=\"{wire}\""),
                "{text:?}"
            );
            assert!(!rendered.contains(['\r', '\n']));
            // What goes out parses back as one Reason value.
            assert_eq!(Reason::parse_all(&rendered).unwrap().len(), 1, "{text:?}");
        }

        let header = Reason::new("SIP\r\nX-Injected: 1", 200, None::<String>).to_header();
        let wire = header.value.to_string();
        assert!(!wire.contains(['\r', '\n']), "{wire:?}");
        assert_eq!(wire, "SIP X-Injected: 1 ;cause=200");

        // Text without controls is rendered exactly as before.
        assert_eq!(
            Reason::q850(16, Some("Normal call clearing")).to_string(),
            r#"Q.850 ;cause=16 ;text="Normal call clearing""#
        );
    }

    #[test]
    fn test_reason_all_from_headers() {
        use crate::types::headers::HeaderValue;

        let headers = vec![
            TypedHeader::Reason(Reason::new("SIP", 486, Some("Busy Here"))),
            TypedHeader::Other(
                HeaderName::Reason,
                HeaderValue::text(
                    r#"SIP;cause=200;text="Call completed elsewhere", Q.850;cause=16"#,
                ),
            ),
            TypedHeader::Other(
                HeaderName::Reason,
                HeaderValue::text("garbage, Q.850;cause=17"),
            ),
            TypedHeader::Other(
                HeaderName::Other("X-Reason".into()),
                HeaderValue::text("Q.850;cause=1"),
            ),
        ];
        let all = Reason::all_from_headers(&headers);
        let causes: Vec<(&str, u16)> = all.iter().map(|r| (r.protocol(), r.cause())).collect();
        assert_eq!(
            causes,
            vec![("SIP", 486), ("SIP", 200), ("Q.850", 16), ("Q.850", 17)]
        );
    }

    #[test]
    fn test_reason_header_conversion() {
        let reason = Reason::new("SIP", 486, Some("Busy Here"));
        let header = reason.to_header();
        assert_eq!(header.name, HeaderName::Reason);
        assert_eq!(
            header.value.to_string(),
            "SIP ;cause=486 ;text=\"Busy Here\""
        );

        let reason2 = Reason::from_header(&header).unwrap();
        assert_eq!(reason, reason2);
    }
}
