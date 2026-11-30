use nom::Parser;
use nom::{
    branch::alt,
    bytes::complete::{tag, take},
    combinator::{map, map_res, recognize},
    error::ErrorKind,
    multi::many0,
    sequence::{delimited, pair, preceded},
    IResult,
};

use super::separators::{dquote, lparen, rparen};
use super::utf8::utf8_nonascii;
use super::utils::unfold_lws;
use super::whitespace::{crlf, lws, sws, wsp};

// Type alias for parser result
pub type ParseResult<'a, O> = IResult<&'a [u8], O>;

// quoted-pair = "\" (%x00-09 / %x0B-0C / %x0E-7F)
pub fn quoted_pair(input: &[u8]) -> ParseResult<'_, &[u8]> {
    recognize(pair(
        tag(&b"\\"[..]),
        map_res(take(1usize), |c: &[u8]| {
            // Check if byte is empty or CR/LF (invalid escapes in SIP)
            if c.is_empty() || c[0] == b'\r' || c[0] == b'\n' {
                Err(nom::Err::<_>::Failure(nom::error::Error::new(
                    input,
                    ErrorKind::Verify,
                )))
            } else {
                Ok(c)
            }
        }),
    ))
    .parse(input)
}

// RFC 3261 defines folded-line = 1*WSP CRLF 1*WSP
// This is a specific parser for correctly handling line folding in quoted strings
pub fn folded_line(input: &[u8]) -> ParseResult<'_, &[u8]> {
    recognize(pair(preceded(many0(wsp), crlf), many0(wsp))).parse(input)
}

// qdtext = LWS / %x21 / %x23-5B / %x5D-7E / UTF8-NONASCII
pub fn qdtext(input: &[u8]) -> ParseResult<'_, &[u8]> {
    alt((
        // Use lws for proper line folding recognition
        lws,
        // Alternative: directly recognize folded-line sequence (improves line folding in quoted strings)
        folded_line,
        recognize(map_res(take(1usize), |c: &[u8]| {
            if c.is_empty()
                || !(c[0] == 0x21
                    || (c[0] >= 0x23 && c[0] <= 0x5B)
                    || (c[0] >= 0x5D && c[0] <= 0x7E))
            {
                Err("Not qdtext ASCII")
            } else {
                Ok(c)
            }
        })),
        utf8_nonascii,
    ))
    .parse(input)
}

// quoted-string = SWS DQUOTE *(qdtext / quoted-pair ) DQUOTE
// Returns the raw content within the quotes, including escape sequences but without the surrounding quotes.
pub fn quoted_string(input: &[u8]) -> ParseResult<'_, &[u8]> {
    preceded(
        sws,
        delimited(dquote, recognize(many0(alt((qdtext, quoted_pair)))), dquote),
    )
    .parse(input)
}

/// Unescapes a quoted string by removing the escape character (\)
/// and interpreting the escaped characters according to RFC 3261.
/// Also handles line folding according to the RFC.
pub fn unescape_quoted_string(input: &[u8]) -> Vec<u8> {
    // First unfold LWS (handle line folding)
    let unfolded = unfold_lws(input);

    // Then process escape sequences
    let mut result = Vec::with_capacity(unfolded.len());
    let mut i = 0;

    while i < unfolded.len() {
        if unfolded[i] == b'\\' && i + 1 < unfolded.len() {
            // Skip backslash and copy the escaped character (except for CRLF)
            // Note: RFC 3261 doesn't allow escaping of CR/LF, which should be
            // caught by the quoted_pair parser
            result.push(unfolded[i + 1]);
            i += 2;
        } else {
            result.push(unfolded[i]);
            i += 1;
        }
    }

    result
}

/// High-level quoted string parser that both parses and unescapes the content,
/// providing full RFC compliance for quoted strings.
/// Returns the properly unescaped string content as `Vec<u8>`.
pub fn parse_quoted_string(input: &[u8]) -> ParseResult<'_, Vec<u8>> {
    map(quoted_string, unescape_quoted_string).parse(input)
}

// ctext = %x21-27 / %x2A-5B / %x5D-7E / UTF8-NONASCII / LWS
pub fn ctext(input: &[u8]) -> ParseResult<'_, &[u8]> {
    alt((
        // Use lws for proper line folding recognition
        lws,
        // Alternative: directly recognize folded-line sequence (improves line folding in comments)
        folded_line,
        recognize(map_res(take(1usize), |c: &[u8]| {
            if c.is_empty()
                || !((c[0] >= 0x21 && c[0] <= 0x27)
                    || (c[0] >= 0x2A && c[0] <= 0x5B)
                    || (c[0] >= 0x5D && c[0] <= 0x7E))
            {
                Err("Not ctext ASCII")
            } else {
                Ok(c)
            }
        })),
        utf8_nonascii,
    ))
    .parse(input)
}

/// Maximum nesting depth accepted for a `comment` (RFC 3261 §25.1).
///
/// The `comment` rule is recursive, and each nesting level costs a stack
/// frame, so the parser caps the depth instead of letting it grow with the
/// message size. Comments in real `Server`, `User-Agent` and `Retry-After`
/// values nest one or two levels; 32 leaves a wide margin. A deeper comment
/// is a parse error (`ErrorKind::TooLarge`), so the header is handled like
/// any other header that does not match its grammar.
///
/// This is a constant rather than a configuration option because it bounds
/// parser recursion rather than expressing a policy: valid headers never come
/// near it.
pub const MAX_COMMENT_DEPTH: usize = 32;

// comment = LPAREN *(ctext / quoted-pair / comment) RPAREN
// Recursive parser with a depth bound. We return the content inside the parens.
pub fn comment(input: &[u8]) -> ParseResult<'_, &[u8]> {
    comment_at_depth(input, 1)
}

fn comment_at_depth(input: &[u8], depth: usize) -> ParseResult<'_, &[u8]> {
    // Consumes LPAREN and surrounding SWS. Only once an opening paren has
    // matched do we enforce the depth bound, so that `comment` stays a
    // recoverable `Error` (not a `Failure`) for input that isn't a comment.
    let (rest, _) = lparen(input)?;
    if depth > MAX_COMMENT_DEPTH {
        return Err(nom::Err::Failure(nom::error::Error::new(
            input,
            ErrorKind::TooLarge,
        )));
    }
    let (rest, content) = recognize(many0(alt((ctext, quoted_pair, |i| {
        comment_at_depth(i, depth + 1)
    }))))
    .parse(rest)?;
    // Consumes RPAREN and surrounding SWS
    let (rest, _) = rparen(rest)?;
    Ok((rest, content))
}

/// Unescapes a comment by removing the escape character (\)
/// and interpreting the escaped characters according to RFC 3261.
/// Also handles line folding according to the RFC.
pub fn unescape_comment(input: &[u8]) -> Vec<u8> {
    unescape_quoted_string(input) // Same unescaping rules apply
}

/// High-level comment parser that both parses and unescapes the content,
/// providing full RFC compliance for comments.
/// Returns the properly unescaped comment content as `Vec<u8>`.
pub fn parse_comment(input: &[u8]) -> ParseResult<'_, Vec<u8>> {
    map(comment, unescape_comment).parse(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_comment_nesting_within_limit() {
        let depth = MAX_COMMENT_DEPTH;
        let input = format!("{}x{}", "(".repeat(depth), ")".repeat(depth));
        let (rem, _) = comment(input.as_bytes()).unwrap();
        assert!(rem.is_empty());
    }

    #[test]
    fn test_comment_nesting_over_limit_is_rejected() {
        let depth = MAX_COMMENT_DEPTH + 1;
        let input = format!("{}x{}", "(".repeat(depth), ")".repeat(depth));
        assert!(matches!(
            comment(input.as_bytes()),
            Err(nom::Err::Failure(_))
        ));
    }

    #[test]
    fn test_comment_deep_unbalanced_nesting_does_not_overflow_stack() {
        // Unbalanced input far past the depth limit must fail without
        // deep recursion. Run on a deliberately small stack.
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let input = "(".repeat(100_000);
                comment(input.as_bytes()).is_err()
            })
            .unwrap();
        assert!(handle.join().unwrap());
    }

    #[test]
    fn test_qdtext_utf8() {
        // RFC 3261 Section 25.1 requires UTF8-NONASCII to be valid inside quoted strings
        let input = &[0xE2, 0x82, 0xAC]; // Euro sign (€)
        let result = qdtext(input);
        assert!(result.is_ok());
        let (rem, val) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, input);
    }

    #[test]
    fn test_ctext_utf8() {
        // RFC 3261 Section 25.1 requires UTF8-NONASCII to be valid inside comments
        let input = &[0xC3, 0xA7]; // Cedilla (ç)
        let result = ctext(input);
        assert!(result.is_ok());
        let (rem, val) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, input);
    }

    #[test]
    fn test_quoted_pair() {
        // RFC 3261 - Section 25.1 (Basic Rules) defines quoted-pair:
        // quoted-pair = "\" (%x00-09 / %x0B-0C / %x0E-7F)

        // Valid escaped characters
        let (rem, val) = quoted_pair(b"\\a").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"\\a");

        let (rem, val) = quoted_pair(b"\\\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"\\\"");

        let (rem, val) = quoted_pair(b"\\\\").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"\\\\");

        // RFC 3261 allows escaping most ASCII characters
        for c in (0u8..=127u8).filter(|&c| c != b'\r' && c != b'\n') {
            let input = vec![b'\\', c];
            let (rem, val) = quoted_pair(&input).unwrap();
            assert!(rem.is_empty());
            assert_eq!(val, &input);
        }

        // Cannot escape CR or LF according to RFC
        assert!(quoted_pair(b"\\\r").is_err());
        assert!(quoted_pair(b"\\\n").is_err());

        // Incomplete escape sequence
        assert!(quoted_pair(b"\\").is_err());
    }

    #[test]
    fn test_quoted_string_rfc3261() {
        // RFC 3261 - Section 25.1 defines quoted-string:
        // quoted-string = SWS DQUOTE *(qdtext / quoted-pair) DQUOTE SWS

        // Basic quoted string
        let (rem, val) = quoted_string(b"\"Hello World\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Hello World");

        // Empty quoted string
        let (rem, val) = quoted_string(b"\"\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"");

        // According to RFC, quoted strings should unquote when parsed
        // This test verifies whether escaped characters are preserved in the output
        let (rem, val) = quoted_string(b"\"Hello \\\"Quoted\\\" World\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Hello \\\"Quoted\\\" World");

        // With surrounding whitespace (SWS)
        let (rem, val) = quoted_string(b" \t \"Hello\" \t ").unwrap();
        assert_eq!(rem, b" \t ");
        assert_eq!(val, b"Hello");

        // Invalid cases
        // Missing closing quote
        assert!(quoted_string(b"\"Hello").is_err());

        // Not starting with a quote
        assert!(quoted_string(b"Hello\"").is_err());
    }

    #[test]
    fn test_quoted_string_rfc4475() {
        // Test cases based on RFC 4475 (SIP Torture Test Messages)

        // RFC 4475 - 3.1.1.6 - Message with No LWS between Display Name and <
        let (rem, val) = quoted_string(b"\"Bob\"<sip:bob@biloxi.com>").unwrap();
        assert_eq!(rem, b"<sip:bob@biloxi.com>");
        assert_eq!(val, b"Bob");

        // RFC 4475 - 3.1.1.11 - Escaped Quotes in Display Names
        // RFC requires the escaping mechanism to be supported
        let (rem, val) = quoted_string(b"\"\\\"\\\"\"").unwrap();
        assert!(rem.is_empty());
        // The raw bytes from the parser include the escapes
        assert_eq!(val, b"\\\"\\\"");

        // RFC 4475 - 3.1.2.6 - Message with Unusual Reason Phrase
        // Should support various whitespace and control characters
        let input = b"\"   \tAbc\"";
        let (rem, val) = quoted_string(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"   \tAbc");
    }

    #[test]
    fn test_comment() {
        // RFC 3261 - Section 25.1 defines comment syntax:
        // comment = LPAREN *(ctext / quoted-pair / comment) RPAREN

        // Basic comment
        let (rem, val) = comment(b"(This is a comment)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"This is a comment");

        // Comment with escaped parentheses (RFC requires support for this)
        let (rem, val) = comment(b"(Comment with \\(escaped\\) parentheses)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Comment with \\(escaped\\) parentheses");

        // Nested comment (RFC requires support for nested comments)
        let (rem, val) = comment(b"(Outer (Nested) Comment)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Outer (Nested) Comment");

        // Multiple levels of nesting
        let (rem, val) = comment(b"(Level1 (Level2 (Level3) More2) More1)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Level1 (Level2 (Level3) More2) More1");

        // With UTF-8 characters (RFC requires UTF8-NONASCII support)
        let input = b"(Comment with \xC3\xA9 character)"; // é
        let (rem, val) = comment(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Comment with \xC3\xA9 character");

        // With surrounding whitespace (RFC defines LPAREN/RPAREN to include optional SWS)
        let (rem, val) = comment(b" \t(Comment)\t ").unwrap();
        assert!(rem.is_empty() || rem == b" \t" || rem == b"\t ");
        assert_eq!(val, b"Comment");

        // Invalid cases
        // Missing closing parenthesis
        assert!(comment(b"(Open comment").is_err());
    }

    #[test]
    fn test_rfc5118_utf8_handling() {
        // Tests based on RFC 5118 (SIP Internationalization)

        // UTF-8 characters in quoted strings
        let input = b"\"caf\xC3\xA9\""; // "café"
        let (rem, val) = quoted_string(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"caf\xC3\xA9");

        // UTF-8 characters in comments
        let input = b"(caf\xC3\xA9)"; // (café)
        let (rem, val) = comment(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"caf\xC3\xA9");
    }

    #[test]
    fn test_lws_in_quoted_strings() {
        // RFC 3261 requires proper handling of LWS in quoted strings

        // With our improved LWS handling, folded lines are now properly handled
        let input = b"\"Line 1\r\n Line 2\"";
        // The quoted_string parser should now succeed with folded lines
        let (rem, val) = quoted_string(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Line 1\r\n Line 2"); // Raw output preserves CRLF

        // Test with regular LWS (spaces and tabs)
        let input = b"\"Line 1   Line 2\"";
        let (rem, val) = quoted_string(input).unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Line 1   Line 2");

        // The unescaping function should handle LWS folding
        let input = b"Line 1\r\n Line 2 with \\\"quotes\\\"";
        let result = unescape_quoted_string(input);
        assert_eq!(result, b"Line 1 Line 2 with \"quotes\"");
    }

    #[test]
    fn test_unescape_quoted_string() {
        // Test basic unescaping
        assert_eq!(unescape_quoted_string(b"Hello World"), b"Hello World");

        // Test escaping of special characters
        assert_eq!(
            unescape_quoted_string(b"Hello \\\"Quoted\\\" World"),
            b"Hello \"Quoted\" World"
        );
        assert_eq!(
            unescape_quoted_string(b"\\\\Backslashes\\\\"),
            b"\\Backslashes\\"
        );

        // Test with various escaped characters
        assert_eq!(unescape_quoted_string(b"\\a\\b\\c\\d"), b"abcd");

        // Test combining line folding with escaping
        assert_eq!(
            unescape_quoted_string(b"Line 1\r\n Line 2 with \\\"quotes\\\""),
            b"Line 1 Line 2 with \"quotes\""
        );
    }

    #[test]
    fn test_parse_quoted_string() {
        // Test the high-level parser with various cases

        // Basic unescaping
        let (rem, val) = parse_quoted_string(b"\"Hello \\\"World\\\"\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Hello \"World\"");

        // With line folding - now works with our improved implementation
        let (rem, val) = parse_quoted_string(b"\"Line 1\r\n Line 2\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Line 1 Line 2");

        // Complex case with line folding and escaping
        let (rem, val) =
            parse_quoted_string(b"\"Line 1\r\n with \\\"quotes\\\" and \\\\ backslash\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Line 1 with \"quotes\" and \\ backslash");

        // With UTF-8
        let (rem, val) = parse_quoted_string(b"\"caf\xC3\xA9 \\\"special\\\"\"").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"caf\xC3\xA9 \"special\"");
    }

    #[test]
    fn test_parse_comment() {
        // Test the high-level comment parser

        // Basic comment
        let (rem, val) = parse_comment(b"(Simple comment)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Simple comment");

        // With escaping
        let (rem, val) = parse_comment(b"(Comment with \\(escaped\\) parens)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Comment with (escaped) parens");

        // With line folding - now works with our improved implementation
        let (rem, val) = parse_comment(b"(Line 1\r\n Line 2)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Line 1 Line 2");

        // With UTF-8
        let (rem, val) = parse_comment(b"(caf\xC3\xA9 \\(special\\))").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"caf\xC3\xA9 (special)");

        // With nested comments
        let (rem, val) = parse_comment(b"(Outer (Nested) Comment)").unwrap();
        assert!(rem.is_empty());
        assert_eq!(val, b"Outer (Nested) Comment");
    }

    #[test]
    #[ignore]
    fn test_rfc_compliance_roadmap() {
        // This test documents the RFC compliance status
        // It's marked as ignored because it's meant as documentation, not an actual test

        // Current Status of RFC Compliance:
        // [✓] Basic quoted-string parsing
        // [✓] Basic quoted-pair escaping
        // [✓] UTF-8 support for international characters
        // [✓] Function to unescape quoted string content (unescape_quoted_string)
        // [✓] High-level parsers that handle unescaping (parse_quoted_string, parse_comment)
        // [✓] Support for line folding via improved lws function
        // [✓] Direct handling of CRLF+WSP in qdtext and ctext
        // [✓] Proper implementation of LPAREN and RPAREN

        // Implementation Improvements Made:
        // [✓] The lws function in whitespace.rs now properly implements RFC 3261's
        //     definition: LWS = [*WSP CRLF] 1*WSP
        //
        // [✓] Added direct folded_line parser in quoted.rs to ensure quoted strings
        //     can contain CRLF+WSP sequences as required by RFC
        //
        // [✓] Updated the lparen and rparen functions in separators.rs to match
        //     the RFC definitions: LPAREN = SWS "(" and RPAREN = ")" SWS

        // The current implementation now provides full RFC compliance as evidenced
        // by the passing tests for:
        // - Parsing quoted strings with CRLF+WSP sequences
        // - Parsing comments with CRLF+WSP sequences
        // - Properly unescaping and normalizing content in the high-level API
    }
}
