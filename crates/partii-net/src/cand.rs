//! What an ICE candidate may say about the player's network before it leaves
//! the engine (and as it arrives). The edge's signalling applies the same
//! rules, tested against the same table (`tests/ice-candidates.json`), plus
//! one only it can: a home LAN's address goes only to a player who connects
//! from the same public address, so two players at home connect directly and
//! nobody else learns it. The engine can't tell who that is, so it sends LAN
//! host candidates and leaves the choice to the edge.
//!
//! - A host candidate on a home LAN's address (10/8, 172.16/12, 192.168/16,
//!   ULA fc00::/7) is kept, for the edge to pass on or drop.
//! - Any other raw private address is dropped: CGNAT 100.64/10, link-local
//!   169.254/16 and fe80::/10, loopback, site-local fec0::/10, `0.0.0.0/8`,
//!   `::`, and IPv4-mapped forms of all of these.
//! - An mDNS name (`<uuid>.local`), and srflx, prflx and relay candidates
//!   with public addresses are kept.
//! - A private `raddr` (srflx and relay carry the host address there once a
//!   page has camera or mic permission) is rewritten to `0.0.0.0` with
//!   `rport 0`; the candidate is kept.
//! - A candidate that doesn't parse is dropped.
//! - In SDP, `a=candidate` lines get the same rules, and a private address
//!   in `c=`, `o=` and `a=rtcp:` lines becomes `0.0.0.0`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What [`filter_candidate`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Sent as it was.
    Keep,
    /// Sent changed (the new line).
    Rewrite(String),
    /// Not sent.
    Drop,
}

impl Verdict {
    /// The line to send, if any (`line` is the original).
    pub fn line(self, line: &str) -> Option<String> {
        match self {
            Verdict::Keep => Some(line.to_string()),
            Verdict::Rewrite(s) => Some(s),
            Verdict::Drop => None,
        }
    }
}

fn v4_private(a: Ipv4Addr) -> bool {
    let o = a.octets();
    o[0] == 0
        || o[0] == 10
        || o[0] == 127
        || (o[0] == 100 && (64..128).contains(&o[1]))
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (16..32).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
}

fn v6_private(a: Ipv6Addr) -> bool {
    if let Some(v4) = a.to_ipv4_mapped() {
        return v4_private(v4);
    }
    let s = a.segments();
    a.is_unspecified()
        || a.is_loopback()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
}

/// An address as a candidate carries it: an IP (an IPv6 zone `%x` is cut)
/// or, when it isn't one, None.
fn ip(s: &str) -> Option<IpAddr> {
    let s = s.split('%').next().unwrap_or(s);
    let s = s
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s);
    s.parse().ok()
}

/// Is `s` a raw private address (the module's list)? Names are not.
pub fn private_ip(s: &str) -> bool {
    match ip(s) {
        Some(IpAddr::V4(a)) => v4_private(a),
        Some(IpAddr::V6(a)) => v6_private(a),
        None => false,
    }
}

/// An address a home LAN gives out.
fn lan_ip(s: &str) -> bool {
    match ip(s) {
        Some(IpAddr::V4(a)) => a.is_private(),
        Some(IpAddr::V6(a)) => (a.segments()[0] & 0xfe00) == 0xfc00,
        None => false,
    }
}

/// `0.0.0.0` or `::`: an address already hidden.
fn unspecified(s: &str) -> bool {
    ip(s).is_some_and(|a| a.is_unspecified())
}

/// An mDNS host name: `<label>.local`, the label letters, digits and `-`.
fn mdns(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.strip_suffix(".local").is_some_and(|l| {
        !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn digits(s: &str, max: u64) -> bool {
    !s.is_empty()
        && s.len() <= 10
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok_and(|v| v <= max)
}

/// One candidate (`candidate:…`, with or without a leading `a=`), by the
/// module's rules. An empty string (end of candidates) is kept.
pub fn filter_candidate(line: &str) -> Verdict {
    if line.is_empty() {
        return Verdict::Keep;
    }
    let (prefix, body) = match line.strip_prefix("a=") {
        Some(b) => ("a=", b),
        None => ("", line),
    };
    let mut t: Vec<String> = body.split(' ').map(str::to_string).collect();
    let ice_char = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
    let ok = t.len() >= 8
        && t.len() % 2 == 0
        && t[0]
            .strip_prefix("candidate:")
            .is_some_and(|f| !f.is_empty() && f.len() <= 32 && f.bytes().all(ice_char))
        && digits(&t[1], 256)
        && !t[2].is_empty()
        && t[2].len() <= 8
        && t[2].bytes().all(|b| b.is_ascii_alphabetic())
        && digits(&t[3], u32::MAX as u64)
        && digits(&t[5], 65535)
        && t[6] == "typ"
        && matches!(t[7].as_str(), "host" | "srflx" | "prflx" | "relay");
    if !ok {
        return Verdict::Drop;
    }
    // The address: a public IP, a LAN's on a host candidate, or an mDNS name.
    let lan_host = t[7] == "host" && lan_ip(&t[4]);
    match ip(&t[4]) {
        Some(_) if private_ip(&t[4]) && !lan_host => return Verdict::Drop,
        Some(_) => {}
        None if mdns(&t[4]) => {}
        None => return Verdict::Drop,
    }
    // The extensions, in pairs: raddr and rport checked, a private raddr hidden.
    let mut changed = false;
    let mut raddr_private = false;
    let mut i = 8;
    while i + 1 < t.len() {
        let (name, value) = (t[i].clone(), t[i + 1].clone());
        if name.is_empty() || value.is_empty() {
            return Verdict::Drop;
        }
        match name.as_str() {
            "raddr" => {
                if ip(&value).is_none() && !mdns(&value) {
                    return Verdict::Drop;
                }
                if unspecified(&value) {
                    // Already hidden (Chrome's "raddr 0.0.0.0 rport 0", or "::").
                    raddr_private = true;
                } else if private_ip(&value) {
                    t[i + 1] = "0.0.0.0".into();
                    changed = true;
                    raddr_private = true;
                }
            }
            "rport" if !digits(&value, 65535) => return Verdict::Drop,
            _ => {}
        }
        i += 2;
    }
    if raddr_private {
        if let Some(j) = (8..t.len()).step_by(2).find(|j| t[*j] == "rport") {
            if t[j + 1] != "0" {
                t[j + 1] = "0".into();
                changed = true;
            }
        }
    }
    if changed {
        Verdict::Rewrite(format!("{prefix}{}", t.join(" ")))
    } else {
        Verdict::Keep
    }
}

/// An `IN IP4|IP6 <addr>` tail (c=, o=, a=rtcp:) with a private address
/// rewritten to `0.0.0.0` (a `/ttl` suffix goes with it).
fn hide_conn_addr(tokens: &mut [String], at: usize) -> bool {
    let Some(a) = tokens.get(at) else {
        return false;
    };
    let addr = a.split('/').next().unwrap_or(a);
    if tokens.get(at - 1).is_some_and(|f| f == "IP4" || f == "IP6")
        && private_ip(addr)
        && !unspecified(addr)
    {
        tokens[at] = "0.0.0.0".into();
        return true;
    }
    false
}

/// A session description by the module's rules: `a=candidate` lines kept,
/// rewritten or removed; private addresses in `c=`, `o=` and `a=rtcp:`
/// lines become `0.0.0.0`. Line endings are kept.
pub fn filter_sdp(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    for piece in sdp.split_inclusive('\n') {
        let (line, end) = match piece.strip_suffix("\r\n") {
            Some(l) => (l, "\r\n"),
            None => match piece.strip_suffix('\n') {
                Some(l) => (l, "\n"),
                None => (piece, ""),
            },
        };
        if line.starts_with("a=candidate:") {
            if let Some(l) = filter_candidate(line).line(line) {
                out.push_str(&l);
                out.push_str(end);
            }
            continue;
        }
        let mut tokens: Vec<String> = line.split(' ').map(str::to_string).collect();
        let changed = if line.starts_with("c=") {
            // c=IN IP4 <addr>
            hide_conn_addr(&mut tokens, 2)
        } else if line.starts_with("o=") {
            // o=<user> <sess-id> <sess-version> IN IP4 <addr>
            hide_conn_addr(&mut tokens, 5)
        } else if line.starts_with("a=rtcp:") {
            // a=rtcp:<port> IN IP4 <addr>
            hide_conn_addr(&mut tokens, 3)
        } else {
            false
        };
        if changed {
            out.push_str(&tokens.join(" "));
        } else {
            out.push_str(line);
        }
        out.push_str(end);
    }
    out
}

/// A pc signal (`{"type": "cand", "cand": {"candidate": …}}`, or an offer or
/// answer with `sdp`) by the module's rules; None: not sent (a dropped
/// candidate).
pub fn filter_signal(mut signal: serde_json::Value) -> Option<serde_json::Value> {
    if let Some(c) = signal["cand"]["candidate"].as_str() {
        let line = filter_candidate(c).line(c)?;
        signal["cand"]["candidate"] = serde_json::Value::String(line);
    }
    if let Some(s) = signal["sdp"].as_str() {
        signal["sdp"] = serde_json::Value::String(filter_sdp(s));
    }
    Some(signal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table both implementations pass (the edge's test reads its copy).
    /// `lan`, where a case has it, is the answer between players on one
    /// network, which is what the engine sends.
    #[test]
    fn the_shared_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../tests/ice-candidates.json")).unwrap();
        let mut n = 0;
        for case in table["candidates"].as_array().unwrap() {
            let input = case["in"].as_str().unwrap();
            let got = filter_candidate(input);
            match case.get("lan").unwrap_or(&case["out"]).as_str().unwrap() {
                "keep" => assert_eq!(got, Verdict::Keep, "{input}"),
                "drop" => assert_eq!(got, Verdict::Drop, "{input}"),
                "rewrite" => assert_eq!(
                    got,
                    Verdict::Rewrite(case["to"].as_str().unwrap().into()),
                    "{input}"
                ),
                o => panic!("bad table entry {o}"),
            }
            n += 1;
        }
        for case in table["sdp"].as_array().unwrap() {
            let input = case["in"].as_str().unwrap();
            assert_eq!(
                filter_sdp(input),
                case.get("lan").unwrap_or(&case["out"]).as_str().unwrap(),
                "{}",
                case["name"]
            );
            n += 1;
        }
        assert!(n >= 30, "the table has {n} cases");
    }

    #[test]
    fn signals() {
        use serde_json::json;
        let host = json!({"type": "cand", "cand": {"candidate": "candidate:1 1 udp 2122260223 192.168.1.20 50000 typ host generation 0", "sdpMid": "0"}});
        assert_eq!(filter_signal(host.clone()), Some(host));
        let loopback = json!({"type": "cand", "cand": {"candidate": "candidate:1 1 udp 2122260223 127.0.0.1 50000 typ host", "sdpMid": "0"}});
        assert_eq!(filter_signal(loopback), None);
        let mdns = json!({"type": "cand", "cand": {"candidate": "candidate:1 1 udp 2122260223 4b4f2a4e-1c1d-4a4b-9f5e-1234567890ab.local 50000 typ host", "sdpMid": "0"}});
        assert_eq!(filter_signal(mdns.clone()), Some(mdns));
        let end = json!({"type": "cand", "cand": {"candidate": "", "sdpMid": "0"}});
        assert_eq!(filter_signal(end.clone()), Some(end));
        let srflx = json!({"type": "cand", "cand": {"candidate": "candidate:2 1 udp 1686052607 203.0.113.7 61000 typ srflx raddr 10.0.0.5 rport 50000"}});
        assert_eq!(
            filter_signal(srflx).unwrap()["cand"]["candidate"],
            "candidate:2 1 udp 1686052607 203.0.113.7 61000 typ srflx raddr 0.0.0.0 rport 0"
        );
        let offer = json!({"type": "offer", "sdp": "v=0\r\no=- 1 2 IN IP4 192.168.0.2\r\nc=IN IP4 10.1.2.3\r\na=candidate:1 1 udp 1 10.0.0.1 9 typ host\r\n"});
        assert_eq!(
            filter_signal(offer).unwrap()["sdp"],
            "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\nc=IN IP4 0.0.0.0\r\na=candidate:1 1 udp 1 10.0.0.1 9 typ host\r\n"
        );
    }
}
