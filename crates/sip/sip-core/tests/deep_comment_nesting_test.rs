//! Regression tests for the comment nesting limit in eagerly parsed headers
//! (`Server`, `User-Agent`, `Retry-After`).
//!
//! The `comment` rule is recursive. These tests check that comments nested
//! far past `MAX_COMMENT_DEPTH`, including values folded across continuation
//! lines, are rejected without exhausting the thread stack, that the header
//! is then kept as received, and that ordinary nested comments still parse.

use rvoip_sip_core::framing::{inspect_sip_frame_with_policy, SipFramingPolicy};
use rvoip_sip_core::parser::quoted::MAX_COMMENT_DEPTH;
use rvoip_sip_core::{parse_message, HeaderName, TypedHeader};

/// Physical line length used when folding, under the per-line framing limit.
const FOLD_AT: usize = 4000;

/// A stack far smaller than a tokio worker's 2 MiB, so passing does not
/// depend on stack headroom.
const SMALL_STACK: usize = 256 * 1024;

/// Builds an OPTIONS request carrying `header: value`, folding the value onto
/// continuation lines of at most `FOLD_AT` bytes.
fn message_with_header(header: &str, value: &str) -> Vec<u8> {
    let folded = value
        .as_bytes()
        .chunks(FOLD_AT)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect::<Vec<_>>()
        .join("\r\n ");
    format!(
        "OPTIONS sip:a@b.c SIP/2.0\r\n\
         Via: SIP/2.0/UDP 1.2.3.4;branch=z9hG4bK1\r\n\
         From: <sip:x@y>;tag=1\r\n\
         To: <sip:a@b.c>\r\n\
         Call-ID: 1\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         {header}: {folded}\r\n\
         Content-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

fn folded_message(header: &str, depth: usize, balanced: bool) -> Vec<u8> {
    let value = if balanced {
        format!("{}x{}", "(".repeat(depth), ")".repeat(depth))
    } else {
        "(".repeat(depth)
    };
    message_with_header(header, &value)
}

/// Parse on a thread with the tokio worker default stack (2 MiB).
fn parse_on_worker_sized_stack(msg: Vec<u8>) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            // Accepting or rejecting the message are both fine; aborting is not.
            let _ = parse_message(&msg);
        })
        .unwrap()
        .join()
        .expect("parser thread must not die");
}

/// Parses on a small-stack thread. Returns whether `parse_message`
/// succeeded, and the header it produced for `name`.
fn parse_on_small_stack(msg: Vec<u8>, name: HeaderName) -> (bool, Option<TypedHeader>) {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || match parse_message(&msg) {
            Ok(parsed) => (true, parsed.header(&name).cloned()),
            Err(_) => (false, None),
        })
        .unwrap()
        .join()
        .expect("parser thread must not die")
}

/// The message still parses, and the over-deep header is kept untyped.
fn assert_kept_as_received(msg: Vec<u8>, name: HeaderName, label: &str) {
    match parse_on_small_stack(msg, name) {
        (true, Some(TypedHeader::Other(..))) => {}
        (ok, header) => panic!(
            "{label}: expected Ok message with the header kept as Other, \
             got ok={ok} header={header:?}"
        ),
    }
}

#[test]
fn deep_unbalanced_comment_passes_framing_but_does_not_crash() {
    for header in ["Server", "User-Agent"] {
        let msg = folded_message(header, 6000, false);
        // The folded header gets through stream framing, so this exercises
        // the parser rather than the framing limits.
        assert!(inspect_sip_frame_with_policy(&msg, SipFramingPolicy::Stream).is_ok());
        parse_on_worker_sized_stack(msg);
    }
}

#[test]
fn deep_balanced_comment_does_not_crash() {
    for header in ["Server", "User-Agent"] {
        parse_on_worker_sized_stack(folded_message(header, 20_000, true));
    }
}

#[test]
fn deep_retry_after_comment_does_not_crash() {
    let value_prefix = "120 ";
    let mut msg = String::from_utf8(folded_message("Retry-After", 6000, false)).unwrap();
    msg = msg.replacen("Retry-After: ", &format!("Retry-After: {value_prefix}"), 1);
    parse_on_worker_sized_stack(msg.into_bytes());
}

#[test]
fn over_deep_comment_header_falls_back_to_other() {
    let unbalanced = "(".repeat(6000);
    let balanced = format!("{}x{}", "(".repeat(6000), ")".repeat(6000));
    let cases = [
        ("Server", HeaderName::Server, unbalanced.clone()),
        (
            "Server",
            HeaderName::Server,
            format!("rvoip/1.0 {balanced}"),
        ),
        ("User-Agent", HeaderName::UserAgent, unbalanced.clone()),
        (
            "User-Agent",
            HeaderName::UserAgent,
            format!("ua/2 {balanced}"),
        ),
        (
            "Retry-After",
            HeaderName::RetryAfter,
            format!("120 {unbalanced}"),
        ),
        (
            "Retry-After",
            HeaderName::RetryAfter,
            format!("120 {balanced}"),
        ),
    ];
    for (header, name, value) in cases {
        assert_kept_as_received(message_with_header(header, &value), name, header);
    }
}

#[test]
fn comment_one_level_past_the_limit_falls_back_to_other() {
    let depth = MAX_COMMENT_DEPTH + 1;
    let value = format!("rvoip/1.0 {}x{}", "(".repeat(depth), ")".repeat(depth));
    assert_kept_as_received(
        message_with_header("Server", &value),
        HeaderName::Server,
        "Server",
    );
}

#[test]
fn nested_comments_within_the_limit_still_parse() {
    let depth = MAX_COMMENT_DEPTH;
    let at_limit = format!("{}x{}", "(".repeat(depth), ")".repeat(depth));
    let server = format!("rvoip/1.0 (Linux (x86_64; \\(build\\))) {at_limit}");
    match parse_on_small_stack(message_with_header("Server", &server), HeaderName::Server) {
        (true, Some(TypedHeader::Server(values))) => {
            assert!(values.iter().any(|v| v.starts_with("rvoip/1.0")));
            assert!(values.iter().any(|v| v.contains("x86_64")));
        }
        other => panic!("Server within the nesting limit did not parse: {other:?}"),
    }

    let ua = "softphone/3.2 (Windows NT 10.0; (Win64 (x64)))";
    match parse_on_small_stack(message_with_header("User-Agent", ua), HeaderName::UserAgent) {
        (true, Some(TypedHeader::UserAgent(values))) => {
            assert!(values.iter().any(|v| v.contains("Win64")));
        }
        other => panic!("User-Agent with nested comments did not parse: {other:?}"),
    }

    let retry = "120 (Maintenance (expected (short)))";
    match parse_on_small_stack(
        message_with_header("Retry-After", retry),
        HeaderName::RetryAfter,
    ) {
        (true, Some(TypedHeader::RetryAfter(value))) => {
            assert_eq!(value.delay, 120);
            assert_eq!(
                value.comment.as_deref(),
                Some("Maintenance (expected (short))")
            );
        }
        other => panic!("Retry-After with nested comments did not parse: {other:?}"),
    }
}
