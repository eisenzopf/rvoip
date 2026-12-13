//! Provider-call recovery: lookup, terminate-existing and the pre-spend
//! refusal of idempotent creation, against a loopback mock of Vapi's REST API.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rvoip_core::adapter::ExternalConnectionReference;
use rvoip_vapi::{
    VapiAdapter, VapiApiKey, VapiAssistant, VapiCallOptions, VapiCallQuery, VapiCallStatus,
    VapiConfig, VapiError, VapiOperationKey, VapiTerminateOutcome, VAPI_CALL_REFERENCE_KIND,
};
use serde_json::{json, Value};
use url::Url;

const CALL_CANARY: &str = "call-id-canary-5d1e";
const KEY_CANARY: &str = "api-key-canary-9b2f";

#[derive(Clone, Default)]
struct Mock {
    base: Arc<Mutex<String>>,
    creates: Arc<AtomicUsize>,
    lookups: Arc<AtomicUsize>,
    lookup_auth: Arc<Mutex<Vec<Option<String>>>>,
    controls: Arc<Mutex<Vec<(String, Value, Option<String>)>>>,
    calls: Arc<Mutex<HashMap<String, Value>>>,
    list_queries: Arc<Mutex<Vec<(Option<String>, Option<String>)>>>,
    list_body: Arc<Mutex<Option<Value>>>,
}

fn auth(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn create(State(mock): State<Mock>) -> Response {
    mock.creates.fetch_add(1, Ordering::SeqCst);
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn lookup(State(mock): State<Mock>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    mock.lookups.fetch_add(1, Ordering::SeqCst);
    mock.lookup_auth.lock().unwrap().push(auth(&headers));
    match mock.calls.lock().unwrap().get(&id) {
        Some(call) => Json(call.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn list(State(mock): State<Mock>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    mock.list_queries
        .lock()
        .unwrap()
        .push((query, auth(&headers)));
    if let Some(body) = mock.list_body.lock().unwrap().clone() {
        return Json(body).into_response();
    }
    let mut calls: Vec<Value> = mock.calls.lock().unwrap().values().cloned().collect();
    calls.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Json(Value::Array(calls)).into_response()
}

async fn control(
    State(mock): State<Mock>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    mock.controls
        .lock()
        .unwrap()
        .push((id.clone(), body, auth(&headers)));
    if let Some(call) = mock.calls.lock().unwrap().get_mut(&id) {
        call["status"] = json!("ended");
    }
    Json(json!({"status": "ok"})).into_response()
}

async fn start() -> (Url, Mock) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mock = Mock::default();
    *mock.base.lock().unwrap() = format!("http://{address}");
    let app = Router::new()
        .route("/call", post(create).get(list))
        .route("/call/{id}", get(lookup))
        .route("/control/{id}", post(control))
        .with_state(mock.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (Url::parse(&format!("http://{address}/")).unwrap(), mock)
}

fn adapter(api_base: Url) -> Arc<VapiAdapter> {
    VapiAdapter::new(
        VapiConfig::new(VapiApiKey::new(KEY_CANARY).unwrap())
            .with_api_base(api_base)
            .with_loopback_test_transport(),
    )
    .unwrap()
}

fn reference(id: &str) -> ExternalConnectionReference {
    ExternalConnectionReference::new(VAPI_CALL_REFERENCE_KIND, id).unwrap()
}

fn insert_call(mock: &Mock, id: &str, status: &str, with_control: bool) {
    let base = mock.base.lock().unwrap().clone();
    let ws = base.replace("http://", "ws://");
    let mut call = json!({
        "id": id,
        "status": status,
        "transport": {"websocketCallUrl": format!("{ws}/transport/{id}")},
    });
    if with_control {
        call["monitor"] = json!({
            "listenUrl": format!("{ws}/listen/{id}"),
            "controlUrl": format!("{base}/control/{id}"),
        });
    }
    if status == "ended" {
        call["endedReason"] = json!("customer-ended-call");
    }
    mock.calls.lock().unwrap().insert(id.to_owned(), call);
}

#[tokio::test]
async fn get_call_reports_status_and_rebuilds_an_existing_call() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    insert_call(&mock, CALL_CANARY, "in-progress", true);

    let info = adapter.get_call(&reference(CALL_CANARY)).await.unwrap();
    assert_eq!(info.status(), VapiCallStatus::InProgress);
    assert!(info.has_control());
    assert!(info.has_websocket_transport());
    assert_eq!(info.reference().expose_secret(), CALL_CANARY);
    let debug = format!("{info:?}");
    assert!(!debug.contains(CALL_CANARY), "{debug}");
    assert!(!debug.contains("control/"), "{debug}");
    assert_eq!(
        mock.lookup_auth.lock().unwrap().last().cloned().flatten(),
        Some(format!("Bearer {KEY_CANARY}"))
    );

    let existing = info
        .existing_call(VapiCallOptions::new(VapiAssistant::saved("assistant")))
        .unwrap();
    assert!(!format!("{existing:?}").contains(CALL_CANARY));
    assert_eq!(mock.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn get_call_errors_are_diagnostic_safe() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);

    let missing = adapter.get_call(&reference(CALL_CANARY)).await.unwrap_err();
    assert_eq!(missing, VapiError::HttpStatus(404));
    assert!(!missing.to_string().contains(CALL_CANARY));

    // A response for a different call is refused.
    insert_call(&mock, "other-call", "in-progress", true);
    let other = mock.calls.lock().unwrap()["other-call"].clone();
    mock.calls.lock().unwrap().insert(CALL_CANARY.into(), other);
    let mismatch = adapter.get_call(&reference(CALL_CANARY)).await.unwrap_err();
    assert!(matches!(mismatch, VapiError::InvalidResponse(_)));

    let foreign = ExternalConnectionReference::new("sip.call-id", CALL_CANARY).unwrap();
    assert_eq!(
        adapter.get_call(&foreign).await.unwrap_err(),
        VapiError::InvalidCallReference
    );
    let ended = {
        insert_call(&mock, "ended-call", "ended", false);
        adapter.get_call(&reference("ended-call")).await.unwrap()
    };
    assert_eq!(ended.status(), VapiCallStatus::Ended);
    assert_eq!(ended.ended_reason(), Some("customer-ended-call"));
    assert_eq!(
        ended
            .existing_call(VapiCallOptions::new(VapiAssistant::saved("assistant")))
            .unwrap_err(),
        VapiError::NotActive
    );
    assert_eq!(mock.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn terminate_sends_end_call_without_the_private_key() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    insert_call(&mock, CALL_CANARY, "in-progress", true);

    let outcome = adapter
        .terminate_call(&reference(CALL_CANARY))
        .await
        .unwrap();
    assert_eq!(outcome, VapiTerminateOutcome::EndRequested);
    {
        let controls = mock.controls.lock().unwrap();
        assert_eq!(controls.len(), 1);
        assert_eq!(controls[0].0, CALL_CANARY);
        assert_eq!(controls[0].1, json!({"type": "end-call"}));
        assert_eq!(
            controls[0].2, None,
            "the private API key must not reach the control URL"
        );
    }

    // Terminating again finds the call ended and sends nothing.
    let again = adapter
        .terminate_call(&reference(CALL_CANARY))
        .await
        .unwrap();
    assert_eq!(again, VapiTerminateOutcome::AlreadyEnded);
    assert_eq!(mock.controls.lock().unwrap().len(), 1);

    // A per-tenant credential is used for the lookup.
    insert_call(&mock, "tenant-call", "in-progress", true);
    adapter
        .terminate_call_with_api_key(
            &reference("tenant-call"),
            &VapiApiKey::new("tenant-key").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        mock.lookup_auth.lock().unwrap().last().cloned().flatten(),
        Some("Bearer tenant-key".to_owned())
    );

    insert_call(&mock, "no-control", "in-progress", false);
    assert_eq!(
        adapter
            .terminate_call(&reference("no-control"))
            .await
            .unwrap_err(),
        VapiError::CallControlUnavailable
    );
    assert_eq!(mock.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn insecure_control_url_is_refused() {
    let (api_base, mock) = start().await;
    // Loopback test transport allows plain HTTP only for loopback hosts.
    let adapter = adapter(api_base);
    mock.calls.lock().unwrap().insert(
        CALL_CANARY.into(),
        json!({
            "id": CALL_CANARY,
            "status": "in-progress",
            "monitor": {"controlUrl": "http://control.example.invalid/control"},
        }),
    );
    let error = adapter.get_call(&reference(CALL_CANARY)).await.unwrap_err();
    assert!(matches!(error, VapiError::InvalidResponse(_)));
    assert!(!error.to_string().contains("example.invalid"));
}

#[test]
fn idempotent_create_is_reported_unsupported() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (api_base, _mock) = start().await;
        let adapter = adapter(api_base);
        assert!(!adapter.supports_idempotent_create());
        let options = VapiCallOptions::new(VapiAssistant::saved("assistant"))
            .with_operation_key(VapiOperationKey::new("op-canary-1").unwrap());
        assert!(!format!("{options:?}").contains("op-canary-1"));
    });
}

fn query_pairs(raw: &Option<String>) -> Vec<(String, String)> {
    let raw = raw.clone().unwrap_or_default();
    url::form_urlencoded::parse(raw.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

#[tokio::test]
async fn list_calls_sends_provider_filters_and_never_creates() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    insert_call(&mock, "call-a", "in-progress", true);
    insert_call(&mock, "call-b", "ended", false);
    mock.calls.lock().unwrap().get_mut("call-a").unwrap()["createdAt"] =
        json!("2026-12-12T10:00:00.000Z");

    // No filters: no query string at all.
    let all = adapter.list_calls(&VapiCallQuery::new()).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].reference().expose_secret(), "call-a");
    assert_eq!(all[0].reference().kind(), VAPI_CALL_REFERENCE_KIND);
    assert_eq!(all[0].status(), VapiCallStatus::InProgress);
    assert!(all[0].has_control());
    assert_eq!(
        all[0].created_at(),
        Some(
            chrono::DateTime::parse_from_rfc3339("2026-12-12T10:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc)
        )
    );
    assert_eq!(all[1].status(), VapiCallStatus::Ended);
    assert_eq!(all[1].ended_reason(), Some("customer-ended-call"));
    assert_eq!(all[1].created_at(), None);
    assert_eq!(mock.list_queries.lock().unwrap()[0].0, None);
    assert_eq!(
        mock.list_queries.lock().unwrap()[0].1,
        Some(format!("Bearer {KEY_CANARY}"))
    );

    let start_at = chrono::DateTime::parse_from_rfc3339("2026-12-12T09:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let end_at = start_at + chrono::Duration::minutes(5);
    let query = VapiCallQuery::new()
        .with_assistant_id("assistant-canary")
        .with_created_at_or_after(start_at)
        .with_created_before(end_at)
        .with_limit(25);
    assert!(!format!("{query:?}").contains("assistant-canary"));
    adapter.list_calls(&query).await.unwrap();
    let sent = query_pairs(&mock.list_queries.lock().unwrap()[1].0);
    assert_eq!(
        sent,
        vec![
            ("assistantId".to_owned(), "assistant-canary".to_owned()),
            (
                "createdAtGe".to_owned(),
                "2026-12-12T09:00:00.000Z".to_owned()
            ),
            (
                "createdAtLt".to_owned(),
                "2026-12-12T09:05:00.000Z".to_owned()
            ),
            ("limit".to_owned(), "25".to_owned()),
        ]
    );

    // A tenant credential is used instead of the adapter's.
    adapter
        .list_calls_with_api_key(
            &VapiCallQuery::new(),
            &VapiApiKey::new("tenant-key").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        mock.list_queries.lock().unwrap()[2].1,
        Some("Bearer tenant-key".to_owned())
    );
    assert_eq!(mock.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn list_calls_filters_by_metadata_marker_on_the_returned_page() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    for (id, metadata) in [
        ("call-1", json!({"rvoipOperation": "op-1", "other": 1})),
        ("call-2", json!({"rvoipOperation": "op-2"})),
        ("call-3", Value::Null),
    ] {
        insert_call(&mock, id, "in-progress", false);
        mock.calls.lock().unwrap().get_mut(id).unwrap()["metadata"] = metadata;
    }
    insert_call(&mock, "call-4", "in-progress", false);

    let query = VapiCallQuery::new().with_metadata_marker("rvoipOperation", "op-1");
    let matched = adapter.list_calls(&query).await.unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].reference().expose_secret(), "call-1");
    // The marker is not sent to Vapi, which has no metadata filter.
    assert_eq!(mock.list_queries.lock().unwrap()[0].0, None);
    assert!(!format!("{query:?}").contains("op-1"));

    let none = adapter
        .list_calls(&VapiCallQuery::new().with_metadata_marker("rvoipOperation", "op-9"))
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn list_calls_rejects_bad_queries_before_any_request() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    let at = chrono::Utc::now();
    for query in [
        VapiCallQuery::new().with_limit(0),
        VapiCallQuery::new().with_limit(rvoip_vapi::MAX_VAPI_CALL_QUERY_LIMIT + 1),
        VapiCallQuery::new().with_assistant_id(" "),
        VapiCallQuery::new().with_assistant_id("a\nb"),
        VapiCallQuery::new()
            .with_created_at_or_after(at)
            .with_created_before(at),
        VapiCallQuery::new().with_metadata_marker("", "x"),
    ] {
        assert!(matches!(
            adapter.list_calls(&query).await.unwrap_err(),
            VapiError::InvalidCallOptions(_)
        ));
    }
    assert!(adapter
        .list_calls(&VapiCallQuery::new().with_limit(rvoip_vapi::MAX_VAPI_CALL_QUERY_LIMIT))
        .await
        .is_ok());
    assert_eq!(mock.list_queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn list_calls_refuses_a_malformed_page_without_leaking_it() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    *mock.list_body.lock().unwrap() = Some(json!({"results": [], "canary": CALL_CANARY}));
    let error = adapter.list_calls(&VapiCallQuery::new()).await.unwrap_err();
    assert!(matches!(error, VapiError::InvalidResponse(_)), "{error:?}");
    assert!(!error.to_string().contains(CALL_CANARY));
}

#[tokio::test]
async fn list_calls_skips_unusable_calls_and_keeps_the_rest() {
    let (api_base, mock) = start().await;
    let adapter = adapter(api_base);
    *mock.list_body.lock().unwrap() = Some(json!([
        {"id": "", "status": "queued"},
        {"id": "bad\nid", "status": "queued"},
        {"id": CALL_CANARY, "status": "in-progress",
         "monitor": {"controlUrl": "http://control.example.invalid/c"}},
        {"id": "ws-canary", "status": "in-progress",
         "transport": {"websocketCallUrl": "ws://socket.example.invalid/t"}},
        {"id": "good-call", "status": "ended", "endedReason": "customer-ended-call"},
    ]));
    let calls = adapter.list_calls(&VapiCallQuery::new()).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].reference().expose_secret(), "good-call");
    assert_eq!(calls[0].status(), VapiCallStatus::Ended);
}
