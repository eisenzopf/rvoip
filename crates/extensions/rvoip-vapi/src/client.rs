//! Vapi REST call creation and authenticated WebSocket setup.

use bytes::BytesMut;
use reqwest::Client;
use rvoip_core::adapter::ExternalConnectionReference;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;
use zeroize::Zeroizing;

use crate::config::VapiConfig;
use crate::error::{Result, VapiError};
use crate::types::{VapiCallInfo, VapiCallOptions, VapiCallStatus};

pub(crate) type VapiSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
pub(crate) struct VapiHttpClient {
    client: Client,
}

impl VapiHttpClient {
    pub(crate) fn new(config: &VapiConfig) -> Result<Self> {
        config.validate()?;
        let client = crate::ring_http_client_builder()
            .timeout(config.http_timeout)
            .https_only(!config.allow_insecure_transport)
            .build()
            .map_err(|_| VapiError::InvalidConfiguration("HTTP client setup failed"))?;
        Ok(Self { client })
    }

    pub(crate) async fn create_call(
        &self,
        config: &VapiConfig,
        options: &VapiCallOptions,
    ) -> Result<CreatedCall> {
        options.validate()?;
        // Checked before the endpoint is even built: a creation guarantee
        // Vapi cannot give must fail before anything can be billed.
        options.ensure_create_supported()?;
        let endpoint = config
            .api_base
            .join("call")
            .map_err(|_| VapiError::InvalidConfiguration("the API base cannot join /call"))?;
        let operation = async {
            let response = self
                .client
                .post(endpoint)
                .bearer_auth(
                    config
                        .api_key
                        .as_ref()
                        .ok_or(VapiError::InvalidConfiguration(
                            "this transport has no provider credential",
                        ))?
                        .expose_secret(),
                )
                .json(&options.create_call_payload())
                .send()
                .await
                .map_err(|_| VapiError::Http)?;
            let body = read_bounded_body(response, config).await?;
            parse_created_call(&body, config)
        };
        tokio::time::timeout(config.http_timeout, operation)
            .await
            .map_err(|_| VapiError::HttpTimeout)?
    }

    /// `GET /call/{id}`: look up an existing call. Never creates one.
    pub(crate) async fn get_call(
        &self,
        config: &VapiConfig,
        reference: &ExternalConnectionReference,
    ) -> Result<VapiCallInfo> {
        let call_id = vapi_call_id(reference)?;
        let mut endpoint = config
            .api_base
            .join("call/")
            .map_err(|_| VapiError::InvalidConfiguration("the API base cannot join /call"))?;
        endpoint
            .path_segments_mut()
            .map_err(|_| VapiError::InvalidConfiguration("the API base cannot join /call"))?
            .pop_if_empty()
            .push(call_id);
        let operation = async {
            let response = self
                .client
                .get(endpoint)
                .bearer_auth(provider_credential(config)?)
                .send()
                .await
                .map_err(|_| VapiError::Http)?;
            let body = read_bounded_body(response, config).await?;
            parse_call_info(&body, reference, config)
        };
        tokio::time::timeout(config.http_timeout, operation)
            .await
            .map_err(|_| VapiError::HttpTimeout)?
    }

    /// End a live call through its control URL (`{"type":"end-call"}`).
    ///
    /// Looks the call up first so an ended call is reported, not re-ended.
    /// The control URL is Vapi's per-call endpoint; the adapter's private
    /// API key is never sent to it.
    pub(crate) async fn end_call(
        &self,
        config: &VapiConfig,
        reference: &ExternalConnectionReference,
    ) -> Result<crate::types::VapiTerminateOutcome> {
        let info = self.get_call(config, reference).await?;
        if info.status.is_terminal() {
            return Ok(crate::types::VapiTerminateOutcome::AlreadyEnded);
        }
        let control_url = info
            .control_url
            .clone()
            .ok_or(VapiError::CallControlUnavailable)?;
        let operation = async {
            let response = self
                .client
                .post(control_url)
                .json(&serde_json::json!({"type": "end-call"}))
                .send()
                .await
                .map_err(|_| VapiError::Http)?;
            // Drain within the size bound; the body is not needed.
            let _ = read_bounded_body(response, config).await?;
            Ok(crate::types::VapiTerminateOutcome::EndRequested)
        };
        tokio::time::timeout(config.http_timeout, operation)
            .await
            .map_err(|_| VapiError::HttpTimeout)?
    }
}

fn provider_credential(config: &VapiConfig) -> Result<&str> {
    Ok(config
        .api_key
        .as_ref()
        .ok_or(VapiError::InvalidConfiguration(
            "this transport has no provider credential",
        ))?
        .expose_secret())
}

fn vapi_call_id(reference: &ExternalConnectionReference) -> Result<&str> {
    if reference.kind() != crate::adapter::VAPI_CALL_REFERENCE_KIND {
        return Err(VapiError::InvalidCallReference);
    }
    Ok(reference.expose_secret())
}

/// Check the status and read the body within `max_message_bytes`.
async fn read_bounded_body(
    mut response: reqwest::Response,
    config: &VapiConfig,
) -> Result<BytesMut> {
    let status = response.status();
    if !status.is_success() {
        return Err(VapiError::HttpStatus(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > config.max_message_bytes as u64)
    {
        return Err(VapiError::InvalidResponse(
            "the response exceeded the configured size limit",
        ));
    }
    let mut body = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| VapiError::Http)? {
        if body
            .len()
            .checked_add(chunk.len())
            .is_none_or(|length| length > config.max_message_bytes)
        {
            return Err(VapiError::InvalidResponse(
                "the response exceeded the configured size limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct CallLookupResponse {
    id: String,
    status: Option<String>,
    #[serde(rename = "endedReason")]
    ended_reason: Option<String>,
    transport: Option<CallLookupTransport>,
    monitor: Option<CallLookupMonitor>,
}

#[derive(Deserialize)]
struct CallLookupTransport {
    #[serde(rename = "websocketCallUrl")]
    websocket_call_url: Option<String>,
}

#[derive(Deserialize)]
struct CallLookupMonitor {
    #[serde(rename = "controlUrl")]
    control_url: Option<String>,
}

const MAX_ENDED_REASON_BYTES: usize = 256;

fn parse_call_info(
    body: &[u8],
    reference: &ExternalConnectionReference,
    config: &VapiConfig,
) -> Result<VapiCallInfo> {
    let parsed: CallLookupResponse = serde_json::from_slice(body)
        .map_err(|_| VapiError::InvalidResponse("the response was not a Vapi call object"))?;
    // A lookup must describe exactly the call that was asked for.
    if parsed.id != reference.expose_secret() {
        return Err(VapiError::InvalidResponse(
            "the response described a different call",
        ));
    }
    let status = parsed
        .status
        .as_deref()
        .map(VapiCallStatus::from_wire)
        .unwrap_or(VapiCallStatus::Unknown);
    let ended_reason = parsed.ended_reason.filter(|reason| {
        !reason.is_empty()
            && reason.len() <= MAX_ENDED_REASON_BYTES
            && reason
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    });
    let websocket_url = match parsed.transport.and_then(|t| t.websocket_call_url) {
        Some(raw) => {
            let url = Url::parse(&raw)
                .map_err(|_| VapiError::InvalidResponse("the WebSocket URL was invalid"))?;
            if !config.permits_websocket_url(&url) {
                return Err(VapiError::InvalidResponse(
                    "the WebSocket URL did not use an allowed secure transport",
                ));
            }
            Some(url)
        }
        None => None,
    };
    let control_url = match parsed.monitor.and_then(|m| m.control_url) {
        Some(raw) => {
            let url = Url::parse(&raw)
                .map_err(|_| VapiError::InvalidResponse("the control URL was invalid"))?;
            if !config.permits_http_url(&url)
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(VapiError::InvalidResponse(
                    "the control URL did not use an allowed secure transport",
                ));
            }
            Some(url)
        }
        None => None,
    };
    Ok(VapiCallInfo {
        reference: reference.clone(),
        status,
        ended_reason,
        websocket_url,
        control_url,
    })
}

#[derive(Deserialize)]
struct CallResponse {
    id: String,
    transport: CallTransport,
}

#[derive(Deserialize)]
struct CallTransport {
    #[serde(rename = "websocketCallUrl")]
    websocket_call_url: String,
}

pub(crate) struct CreatedCall {
    pub(crate) id: String,
    pub(crate) websocket_url: Url,
}

fn parse_created_call(body: &[u8], config: &VapiConfig) -> Result<CreatedCall> {
    let parsed: CallResponse = serde_json::from_slice(body)
        .map_err(|_| VapiError::InvalidResponse("the response was not a Vapi call object"))?;
    if parsed.id.trim().is_empty() || parsed.id.chars().any(char::is_control) {
        return Err(VapiError::InvalidResponse("the call ID was invalid"));
    }
    let websocket_url = Url::parse(&parsed.transport.websocket_call_url)
        .map_err(|_| VapiError::InvalidResponse("the WebSocket URL was invalid"))?;
    if !config.permits_websocket_url(&websocket_url) {
        return Err(VapiError::InvalidResponse(
            "the WebSocket URL did not use an allowed secure transport",
        ));
    }
    Ok(CreatedCall {
        id: parsed.id,
        websocket_url,
    })
}

pub(crate) async fn connect_websocket(
    config: &VapiConfig,
    websocket_url: &Url,
) -> Result<VapiSocket> {
    if !config.permits_websocket_url(websocket_url) {
        return Err(VapiError::WebSocketSetup);
    }
    let mut request = websocket_url
        .as_str()
        .into_client_request()
        .map_err(|_| VapiError::WebSocketSetup)?;
    let bearer = Zeroizing::new(format!(
        "Bearer {}",
        config
            .api_key
            .as_ref()
            .ok_or(VapiError::InvalidConfiguration(
                "this transport has no provider credential"
            ))?
            .expose_secret()
    ));
    let mut authorization =
        HeaderValue::from_str(&bearer).map_err(|_| VapiError::WebSocketSetup)?;
    authorization.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, authorization);

    let socket_config = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(config.max_message_bytes.saturating_add(1))
        .max_message_size(Some(config.max_message_bytes))
        .max_frame_size(Some(config.max_message_bytes));
    let connector = crate::ring_websocket_connector().map_err(|_| VapiError::WebSocketSetup)?;
    let (socket, _) = tokio::time::timeout(
        config.websocket_timeout,
        tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(socket_config),
            true,
            Some(connector),
        ),
    )
    .await
    .map_err(|_| VapiError::WebSocketTimeout)?
    .map_err(|_| VapiError::WebSocketSetup)?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VapiApiKey;

    fn test_config() -> VapiConfig {
        VapiConfig::new(VapiApiKey::new("test-key").unwrap())
            .with_api_base(Url::parse("http://127.0.0.1:3000/").unwrap())
            .with_loopback_test_transport()
    }

    #[test]
    fn parses_exact_returned_websocket_url() {
        let config = test_config();
        let call = parse_created_call(
            br#"{"id":"call-1","transport":{"websocketCallUrl":"ws://127.0.0.1:9000/exact?token=opaque"}}"#,
            &config,
        )
        .unwrap();
        assert_eq!(call.id, "call-1");
        assert_eq!(
            call.websocket_url.as_str(),
            "ws://127.0.0.1:9000/exact?token=opaque"
        );
    }

    #[test]
    fn rejects_insecure_non_loopback_return_url() {
        let config = test_config();
        let result = parse_created_call(
            br#"{"id":"call-1","transport":{"websocketCallUrl":"ws://example.com/socket"}}"#,
            &config,
        );
        assert!(matches!(result, Err(VapiError::InvalidResponse(_))));
    }

    #[test]
    fn rejects_malformed_or_incomplete_call_responses() {
        let config = test_config();
        for body in [
            br#"{"id":"call-1","transport":{}}"#.as_slice(),
            br#"{"id":"","transport":{"websocketCallUrl":"ws://127.0.0.1:9000/socket"}}"#,
            br#"{"not":"a-call"}"#,
            b"{bad-json",
        ] {
            assert!(matches!(
                parse_created_call(body, &config),
                Err(VapiError::InvalidResponse(_))
            ));
        }
    }
}
