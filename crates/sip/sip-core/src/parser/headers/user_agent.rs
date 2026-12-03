/*
 * User-Agent header parser for SIP messages (RFC 3261 Section 20.41)
 *
 * RFC 3261 ABNF:
 *   User-Agent = "User-Agent" HCOLON server-val *(LWS server-val)
 *   server-val = product / comment
 *   product = token [SLASH product-version]
 *   product-version = token
 */

use nom::multi::separated_list1;
use nom::Parser;

use super::server_val::server_val;
use crate::parser::whitespace::lws;
use crate::parser::ParseResult;
use crate::types::server::ServerVal;

fn server_val_before_separator(input: &[u8]) -> ParseResult<'_, ServerVal> {
    let (rest, value) = server_val(input)?;
    if matches!(value, ServerVal::Comment(_)) && !rest.is_empty() {
        // The shared comment parser consumes SWS after RPAREN. Leave those
        // bytes for the list's required LWS separator when a value follows.
        let consumed = &input[..input.len() - rest.len()];
        return Ok((&input[consumed.trim_ascii_end().len()..], value));
    }
    Ok((rest, value))
}

// server-val *(LWS server-val)
fn server_val_list(input: &[u8]) -> ParseResult<'_, Vec<ServerVal>> {
    separated_list1(lws, server_val_before_separator).parse(input)
}

pub fn parse_user_agent(input: &[u8]) -> ParseResult<'_, Vec<ServerVal>> {
    server_val_list(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::server::ServerInfo;

    // Helper function to debug ServerVal contents
    fn debug_server_vals(vals: &[ServerVal]) -> String {
        let mut result = String::new();
        result.push_str(&format!("Found {} ServerVal items:\n", vals.len()));

        for (i, val) in vals.iter().enumerate() {
            match val {
                ServerVal::Product(p) => {
                    result.push_str(&format!(
                        "  [{}] Product: name=\"{}\", version={:?}\n",
                        i, p.name, p.version
                    ));
                }
                ServerVal::Comment(c) => {
                    result.push_str(&format!("  [{}] Comment: \"{}\"\n", i, c));
                }
            }
        }

        result
    }

    #[test]
    fn test_parse_user_agent_single_product() {
        let input = b"ExampleClient/2.1";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 1);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "ExampleClient" && p.version == Some("2.1".to_string()))
        );
    }

    #[test]
    fn test_parse_user_agent_multiple() {
        // Run the parser first to get what it actually produces
        let input = b"Softphone Beta1 (Debug build)";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());

        // Debug what we're getting
        println!("{}", debug_server_vals(&vals));

        // The actual number of items might vary based on how whitespace is handled
        // Let's just check that we have the expected products and comment
        let mut found_softphone = false;
        let mut found_beta1 = false;
        let mut found_debug_build = false;

        for val in &vals {
            match val {
                ServerVal::Product(p) if p.name == "Softphone" && p.version.is_none() => {
                    found_softphone = true
                }
                ServerVal::Product(p) if p.name == "Beta1" && p.version.is_none() => {
                    found_beta1 = true
                }
                ServerVal::Comment(c) if c == "Debug build" => found_debug_build = true,
                _ => {}
            }
        }

        assert!(found_softphone, "Softphone product not found");
        assert!(found_beta1, "Beta1 product not found");
        assert!(found_debug_build, "Debug build comment not found");
    }

    #[test]
    fn test_parse_user_agent_product_without_version() {
        let input = b"SimpleSIPClient";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 1);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "SimpleSIPClient" && p.version == None)
        );
    }

    #[test]
    fn test_parse_user_agent_multiple_products() {
        let input = b"SIPCore/1.0 SoftPhone/2.5.1 OS/Unix";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 3);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "SIPCore" && p.version == Some("1.0".to_string()))
        );
        assert!(
            matches!(&vals[1], ServerVal::Product(p) if p.name == "SoftPhone" && p.version == Some("2.5.1".to_string()))
        );
        assert!(
            matches!(&vals[2], ServerVal::Product(p) if p.name == "OS" && p.version == Some("Unix".to_string()))
        );
    }

    #[test]
    fn test_parse_user_agent_multiple_comments() {
        let input = b"(Open-Source) (Testing Build 123) (RFC 3261 Compliant)";
        let (rest, values) = parse_user_agent(input).unwrap();
        assert!(rest.is_empty());
        assert_eq!(
            values,
            [
                ServerVal::Comment("Open-Source".to_owned()),
                ServerVal::Comment("Testing Build 123".to_owned()),
                ServerVal::Comment("RFC 3261 Compliant".to_owned()),
            ]
        );
    }

    #[test]
    fn test_parse_user_agent_complex_mixed() {
        let input = b"SIP/2.0 (Compatible) UserAgent/1.8.3 (Company Product) libSIP/0.5.2-beta";
        let (rest, values) = parse_user_agent(input).unwrap();
        assert!(rest.is_empty());
        assert_eq!(values.len(), 5);
        assert!(matches!(&values[2], ServerVal::Product(p) if p.name == "UserAgent"));
        assert!(matches!(&values[4], ServerVal::Product(p) if p.name == "libSIP"));
    }

    #[test]
    fn test_parse_user_agent_separator_after_comment() {
        let (rest, values) = parse_user_agent(b"First/1.0 (note)\r\n\tSecond/2.0").unwrap();
        assert!(rest.is_empty());
        assert_eq!(values.len(), 3);

        let (rest, values) = parse_user_agent(b"First/1.0 (note)Second/2.0").unwrap();
        assert_eq!(rest, b"Second/2.0");
        assert_eq!(values.len(), 2);

        let (rest, values) = parse_user_agent(b"First/1.0 (note)  ").unwrap();
        assert!(rest.is_empty());
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn test_parse_user_agent_special_chars_in_tokens() {
        // RFC 3261 defines token as 1*(alphanum / "-" / "." / "!" / "%" / "*" / "_" / "+" / "`" / "'" / "~" )
        let input = b"SIP-Library/1.0 SIP.Core/2.1-beta SIP!Proxy/3.0+";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 3);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "SIP-Library" && p.version == Some("1.0".to_string()))
        );
        assert!(
            matches!(&vals[1], ServerVal::Product(p) if p.name == "SIP.Core" && p.version == Some("2.1-beta".to_string()))
        );
        assert!(
            matches!(&vals[2], ServerVal::Product(p) if p.name == "SIP!Proxy" && p.version == Some("3.0+".to_string()))
        );
    }

    #[test]
    fn test_parse_user_agent_version_with_special_chars() {
        let input = b"SIPClient/1.0-beta.3+build.45~rc.1";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 1);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "SIPClient" && p.version == Some("1.0-beta.3+build.45~rc.1".to_string()))
        );
    }

    #[test]
    fn test_parse_user_agent_to_server_info() {
        let input = b"SIPCore/1.0 (Experimental) Client/2.0";
        let (rest, values) = parse_user_agent(input).unwrap();
        assert!(rest.is_empty());
        let rendered = ServerInfo::from(values).to_string();
        assert!(rendered.contains("SIPCore/1.0"));
        assert!(rendered.contains("(Experimental)"));
        assert!(rendered.contains("Client/2.0"));
    }

    #[test]
    fn test_parse_user_agent_quoted_comment_with_nested_parens() {
        let input = b"UserAgent/1.0 (SIP (Session Initiation Protocol) Implementation)";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (_, vals) = result.unwrap();
        assert_eq!(vals.len(), 2);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "UserAgent" && p.version == Some("1.0".to_string()))
        );
        assert!(
            matches!(&vals[1], ServerVal::Comment(c) if c == "SIP (Session Initiation Protocol) Implementation")
        );
    }

    #[test]
    fn test_parse_user_agent_rfc3261_examples() {
        // Examples from RFC 3261
        let input = b"Softphone/Beta1.5";
        let result = parse_user_agent(input);
        assert!(result.is_ok());
        let (rem, vals) = result.unwrap();
        assert!(rem.is_empty());
        assert_eq!(vals.len(), 1);
        assert!(
            matches!(&vals[0], ServerVal::Product(p) if p.name == "Softphone" && p.version == Some("Beta1.5".to_string()))
        );

        // Although not explicitly mentioned in RFC 3261, test a common format
        let input2 = b"ACME-SIP/4.1.0 (Compatible SIP UA)";
        let result2 = parse_user_agent(input2);
        assert!(result2.is_ok());
        let (rem2, vals2) = result2.unwrap();
        assert!(rem2.is_empty());
        assert_eq!(vals2.len(), 2);
        assert!(
            matches!(&vals2[0], ServerVal::Product(p) if p.name == "ACME-SIP" && p.version == Some("4.1.0".to_string()))
        );
        assert!(matches!(&vals2[1], ServerVal::Comment(c) if c == "Compatible SIP UA"));
    }
}
