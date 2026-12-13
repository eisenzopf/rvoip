//! SIP over WebSocket (RFC 7118) toward an outbound proxy.
//!
//! A [`WebSocketOutbound`] names the `ws://` or `wss://` URL of a WebSocket
//! SIP server. That server is the outbound proxy: registrar and request URIs
//! stay `sip:`/`sips:` URIs, the URL becomes the first route, and every
//! request the stack routes to WebSocket travels over one pooled connection
//! to it. Requests the server sends back over that connection (incoming
//! calls, in-dialog requests) are answered on the same connection. No
//! WebSocket listener is bound.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::errors::{Result, SessionError};

/// Default keep-alive interval on the WebSocket flow; the same as
/// [`Config::outbound_keepalive_interval_secs`](crate::Config::outbound_keepalive_interval_secs).
const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(25);

/// Outbound SIP over WebSocket settings for [`Config::with_websocket_outbound`]
/// and [`EndpointBuilder::websocket_outbound`].
///
/// `Debug` reports the scheme, host and port; the URL path and query are
/// reported by length only because deployments put access tokens there.
///
/// [`Config::with_websocket_outbound`]: crate::Config::with_websocket_outbound
/// [`EndpointBuilder::websocket_outbound`]: crate::EndpointBuilder::websocket_outbound
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use rvoip_sip::WebSocketOutbound;
///
/// let outbound = WebSocketOutbound::new("wss://pbx.example.com:8089/ws")?
///     .with_keepalive(Duration::from_secs(30));
/// assert!(outbound.is_secure());
/// assert_eq!(outbound.host(), "pbx.example.com");
/// assert_eq!(outbound.port(), 8089);
/// assert_eq!(outbound.path_and_query(), "/ws");
/// assert_eq!(outbound.proxy_route_uri(), "sip:pbx.example.com:8089;transport=wss;lr");
/// # Ok::<(), rvoip_sip::SessionError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WebSocketOutbound {
    url: String,
    target: rvoip_sip_transport::WebSocketClientTarget,
    tls_ca_path: Option<PathBuf>,
    keepalive: Option<Duration>,
}

impl WebSocketOutbound {
    /// Parse a `ws://host[:port][/path][?query]` or `wss://…` URL.
    ///
    /// The port defaults to 80 (`ws`) or 443 (`wss`) and the path to `/`.
    /// User information and fragments are rejected. Keep-alive starts at
    /// 25 seconds.
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let target = rvoip_sip_transport::WebSocketClientTarget::parse(&url).map_err(|_| {
            SessionError::ConfigError(
                "WebSocket outbound URL must be ws:// or wss:// with a valid host and port"
                    .to_string(),
            )
        })?;
        Ok(Self {
            url,
            target,
            tls_ca_path: None,
            keepalive: Some(DEFAULT_KEEPALIVE),
        })
    }

    /// Add a PEM CA bundle to the trust store used to verify a `wss://`
    /// server. Verification is always on; without this the system roots
    /// (plus [`Config::tls_extra_ca_path`](crate::Config::tls_extra_ca_path))
    /// apply.
    pub fn with_tls_ca_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.tls_ca_path = Some(path.into());
        self
    }

    /// Ping the flow at this interval (RFC 5626 keep-alive, carried as
    /// WebSocket ping/pong) once a REGISTER succeeds over it. A missed pong
    /// re-registers.
    pub fn with_keepalive(mut self, interval: Duration) -> Self {
        self.keepalive = (!interval.is_zero()).then_some(interval);
        self
    }

    /// Do not send keep-alives on the flow.
    pub fn without_keepalive(mut self) -> Self {
        self.keepalive = None;
        self
    }

    /// The URL as given.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `true` for `wss://`.
    pub fn is_secure(&self) -> bool {
        self.target.is_secure()
    }

    /// The URL host: a lowercase DNS name or an IP literal.
    pub fn host(&self) -> &str {
        self.target.host()
    }

    /// The URL port.
    pub fn port(&self) -> u16 {
        self.target.port()
    }

    /// The HTTP request target sent in the WebSocket upgrade.
    pub fn path_and_query(&self) -> &str {
        self.target.path_and_query()
    }

    /// The extra CA bundle for `wss://`, if set.
    pub fn tls_ca_path(&self) -> Option<&Path> {
        self.tls_ca_path.as_deref()
    }

    /// The keep-alive interval, or `None` when disabled.
    pub fn keepalive(&self) -> Option<Duration> {
        self.keepalive
    }

    /// The SIP URI used as the first route: the URL's host and port with
    /// `transport=ws` or `transport=wss` and `lr`.
    ///
    /// `transport=wss` is an rvoip-internal routing marker that selects the
    /// secure WebSocket client transport. RFC 7118 §5.2 defines only
    /// `transport=ws` for SIP URIs, so the Contact always uses `ws`. The
    /// route goes out as a Route header that the WebSocket server consumes
    /// (`lr`).
    pub fn proxy_route_uri(&self) -> String {
        format!(
            "sip:{}:{};transport={};lr",
            self.host_for_uri(),
            self.port(),
            self.transport_param()
        )
    }

    /// `ws` or `wss`.
    pub(crate) fn transport_param(&self) -> &'static str {
        if self.is_secure() {
            "wss"
        } else {
            "ws"
        }
    }

    fn host_for_uri(&self) -> String {
        let host = self.host();
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        }
    }
}

/// A fresh RFC 7118 §5 host for one client's Via and Contact: twelve random
/// lowercase alphanumerics under the reserved `.invalid` TLD, so the client's
/// own address never appears and nothing can resolve it.
pub(crate) fn random_invalid_host() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let token: String = (0..12)
        .map(|_| ALPHABET[(rand::random::<u64>() % ALPHABET.len() as u64) as usize] as char)
        .collect();
    format!("{token}.invalid")
}

/// The default Contact for a WebSocket client: `sip:<user>@<host>;transport=ws`.
///
/// RFC 7118 §5.2 defines only `transport=ws` for SIP URIs (`WSS` exists only
/// as a Via transport; the §8.1 example pairs a `SIP/2.0/WSS` Via with a
/// `transport=ws` Contact), so a `wss://` client also uses `transport=ws`.
/// The user part is percent-escaped outside RFC 3261's unreserved and
/// user-unreserved characters, so `;`, `@`, `%`, `?` and `/` cannot change
/// the URI's structure.
pub(crate) fn invalid_host_contact(user: &str, host: &str) -> String {
    format!("sip:{}@{host};transport=ws", escape_user(user))
}

fn escape_user(user: &str) -> String {
    let mut escaped = String::with_capacity(user.len());
    for byte in user.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()&=+$,".contains(&byte) {
            escaped.push(byte as char);
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

impl fmt::Debug for WebSocketOutbound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebSocketOutbound")
            .field("scheme", &self.transport_param())
            .field("host", &self.host())
            .field("port", &self.port())
            .field("path_and_query_bytes", &self.path_and_query().len())
            .field("tls_ca_path_present", &self.tls_ca_path.is_some())
            .field("keepalive", &self.keepalive)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scheme_defaults_and_route() {
        let plain = WebSocketOutbound::new("ws://10.0.0.5").unwrap();
        assert!(!plain.is_secure());
        assert_eq!(plain.port(), 80);
        assert_eq!(plain.path_and_query(), "/");
        assert_eq!(plain.proxy_route_uri(), "sip:10.0.0.5:80;transport=ws;lr");

        let secure = WebSocketOutbound::new("WSS://PBX.Example.com?token=x").unwrap();
        assert!(secure.is_secure());
        assert_eq!(secure.host(), "pbx.example.com");
        assert_eq!(secure.port(), 443);
        assert_eq!(secure.path_and_query(), "/?token=x");

        let v6 = WebSocketOutbound::new("ws://[2001:db8::1]:8080/sip").unwrap();
        assert_eq!(v6.host(), "2001:db8::1");
        assert_eq!(
            v6.proxy_route_uri(),
            "sip:[2001:db8::1]:8080;transport=ws;lr"
        );
    }

    #[test]
    fn rejects_malformed_urls() {
        for url in [
            "http://pbx.example.com",
            "ws://",
            "ws://user@pbx.example.com/ws",
            "ws://pbx.example.com/ws#frag",
            "ws://pbx.example.com:0/",
            "ws://pbx.example.com:70000/",
            "ws://pbx example.com/",
            "ws://[2001:db8::1/",
        ] {
            assert!(WebSocketOutbound::new(url).is_err(), "{url}");
        }
    }

    #[test]
    fn debug_hides_path_and_query() {
        let outbound = WebSocketOutbound::new("wss://pbx.example.com/ws?token=secret").unwrap();
        let debug = format!("{outbound:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("/ws"));
        assert!(debug.contains("pbx.example.com"));
    }

    #[test]
    fn invalid_hosts_are_random_and_reserved() {
        let first = random_invalid_host();
        let second = random_invalid_host();
        assert_ne!(first, second);
        for host in [&first, &second] {
            let (token, tld) = host.split_once('.').unwrap();
            assert_eq!(tld, "invalid");
            assert_eq!(token.len(), 12);
            assert!(token
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()));
        }
        assert_eq!(
            invalid_host_contact("alice", &first),
            format!("sip:alice@{first};transport=ws")
        );
        assert_eq!(
            invalid_host_contact("a;b@c%d?e/f g", "x.invalid"),
            "sip:a%3Bb%40c%25d%3Fe%2Ff%20g@x.invalid;transport=ws"
        );
        let escaped = invalid_host_contact("a;b@c%d", "x.invalid");
        let uri: rvoip_sip_core::Uri = escaped.parse().expect("escaped Contact parses");
        assert_eq!(uri.host.to_string(), "x.invalid");
    }

    #[test]
    fn zero_keepalive_disables() {
        let outbound = WebSocketOutbound::new("ws://pbx.example.com")
            .unwrap()
            .with_keepalive(Duration::ZERO);
        assert_eq!(outbound.keepalive(), None);
    }
}
