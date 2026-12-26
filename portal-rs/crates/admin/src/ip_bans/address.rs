//! One exact host address in its only accepted spelling (amendment section 1).
use std::net::{IpAddr, Ipv4Addr};

/// A canonical host literal of 1 to 39 ASCII bytes. `Debug` hides it, so it cannot
/// reach a log or an error by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Address(String);

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Address(redacted)")
    }
}

impl Address {
    /// What a person typed. Any valid spelling of one host is accepted and rewritten;
    /// ranges, ports, zones and addresses that name no single remote host are refused.
    pub fn parse(raw: &str) -> Option<Self> {
        let ip: IpAddr = raw.trim().parse().ok()?;
        let ip = ip.to_canonical();
        let host = match ip {
            IpAddr::V4(v4) => !v4.is_broadcast(),
            IpAddr::V6(_) => true,
        };
        (host && !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast())
            .then(|| Self(literal(ip)))
    }

    /// Wire and storage: the literal must already equal its canonical encoding.
    pub fn canonical(raw: &str) -> Option<Self> {
        Self::parse(raw).filter(|address| address.0 == raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// RFC 5952 with IPv4-mapped addresses as IPv4. The standard formatter is not used
/// for IPv6 because it prints some ranges with a dotted tail.
fn literal(ip: IpAddr) -> String {
    let v6 = match ip {
        IpAddr::V4(v4) => return v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => return v4.to_string(),
            None => v6,
        },
    };
    let segments = v6.segments();
    let (mut start, mut length, mut index) = (0, 0, 0);
    while index < segments.len() {
        let run = segments
            .iter()
            .skip(index)
            .take_while(|segment| **segment == 0)
            .count();
        if run > length {
            (start, length) = (index, run);
        }
        index += run.max(1);
    }
    let hex = |part: &[u16]| {
        part.iter()
            .map(|segment| format!("{segment:x}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    if length < 2 {
        return hex(&segments);
    }
    let (head, rest) = segments.split_at(start);
    let tail = rest.get(length..).unwrap_or_default();
    format!("{}::{}", hex(head), hex(tail))
}

/// Whether free text spells an address. Staff notes must not carry one.
pub fn mentioned_in(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_hexdigit() || matches!(c, '.' | ':')))
        .any(|token| {
            let trimmed = token.trim_matches(['.', ':']);
            [token, trimmed, token.trim_end_matches('.')]
                .iter()
                .any(|part| part.parse::<IpAddr>().is_ok())
                || token
                    .split(':')
                    .any(|part| part.trim_matches('.').parse::<Ipv4Addr>().is_ok())
        })
}
