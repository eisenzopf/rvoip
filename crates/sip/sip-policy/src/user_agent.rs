use rvoip_sip_core::parser::token::is_token_char;
use rvoip_sip_core::types::TypedHeader;
use rvoip_sip_core::Request;

/// Maximum decoded request headers inspected by an applicable ingress policy.
pub const MAX_SCREENED_HEADERS: usize = 128;
/// Maximum total typed User-Agent entries inspected, including comments.
pub const MAX_USER_AGENT_VALUES: usize = 32;
/// Maximum total bytes in the inspected typed User-Agent entries.
pub const MAX_USER_AGENT_BYTES: usize = 4096;

pub(crate) fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_token_char)
}

#[derive(Clone, Copy)]
struct Product<'a> {
    name: &'a str,
    version: Option<&'a str>,
}

impl<'a> Product<'a> {
    fn parse(value: &'a str) -> Option<Self> {
        let (name, version) = match value.split_once('/') {
            Some((name, version)) if is_token(version) => (name, Some(version)),
            Some(_) => return None,
            None => (value, None),
        };
        is_token(name).then_some(Self { name, version })
    }
}

pub(crate) struct Products<'a> {
    values: [Option<Product<'a>>; MAX_USER_AGENT_VALUES],
}

impl<'a> Products<'a> {
    pub(crate) fn inspect(request: &'a Request) -> Option<Self> {
        if request.headers.len() > MAX_SCREENED_HEADERS {
            return None;
        }

        let mut values = [None; MAX_USER_AGENT_VALUES];
        let mut count = 0;
        let mut bytes = 0;
        for header in &request.headers {
            let TypedHeader::UserAgent(entries) = header else {
                continue;
            };
            if entries.len() > MAX_USER_AGENT_VALUES - count {
                return None;
            }
            for entry in entries {
                if entry.len() > MAX_USER_AGENT_BYTES - bytes {
                    return None;
                }
                bytes += entry.len();
                values[count] = Product::parse(entry);
                count += 1;
            }
        }

        Some(Self { values })
    }

    pub(crate) fn contains(&self, name: &str, version: Option<&str>) -> bool {
        self.values.iter().flatten().any(|product| {
            product.name.eq_ignore_ascii_case(name)
                && version.is_none_or(|expected| {
                    product
                        .version
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
                })
        })
    }
}
