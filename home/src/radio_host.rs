//! Which stream URLs of the public station directory may go to a speaker. Anyone can add a station
//! there, so a URL whose host is `localhost` or an address inside the listener's own network is refused. A name is not
//! looked up, so one that resolves to a private address passes.
//!
//! The speaker or Home Assistant reads the URL, each with its own parser, so a host only some parsers accept (a short,
//! decimal or hex IPv4 address, a percent sign, a backslash) counts as an address and has to be a plain public one.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Whether an `http(s)` URL names a host outside the home network, as far as the URL itself says.
pub(super) fn is_public(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('\\') {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let (host, port) = match host_port.strip_prefix('[') {
        Some(inner) => match inner.split_once(']') {
            Some((v6, port)) => return is_port(port) && v6.parse().is_ok_and(is_public_v6),
            None => return false,
        },
        None => host_port.split_at(host_port.find(':').unwrap_or(host_port.len())),
    };
    is_port(port) && is_public_name(host)
}

/// Nothing, or `:` and digits.
fn is_port(text: &str) -> bool {
    text.is_empty()
        || text
            .strip_prefix(':')
            .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_public_name(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    if host.is_empty() || !host.bytes().all(plain) {
        return false;
    }
    let last = host.rsplit('.').next().unwrap_or("");
    if last == "localhost" {
        return false;
    }
    // The URL standard's rule: a last label that is a number makes the host an IPv4 address.
    let hex = last
        .strip_prefix("0x")
        .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    if hex || last.bytes().all(|b| b.is_ascii_digit()) {
        return host.parse().is_ok_and(is_public_v4);
    }
    true
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let shared = a == 100 && (64..128).contains(&b); // carrier-grade NAT, and Tailscale
    !(a == 0 || a >= 224 || shared || ip.is_private() || ip.is_loopback() || ip.is_link_local())
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, c, d, e, f, g, h] = ip.segments();
    let v4 = |hi: u16, lo: u16| {
        let ([a, b], [c, d]) = (hi.to_be_bytes(), lo.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match [a, b, c, d, e, f] {
        // An IPv4 address inside an IPv6 one: compatible (with `::` and `::1`), mapped, and the NAT64 prefix.
        [0, 0, 0, 0, 0, 0 | 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => v4(g, h),
        // 6to4 carries one too.
        [0x2002, hi, lo, ..] => v4(hi, lo),
        // Unique local, link local and the old site local, multicast.
        _ => a & 0xfe00 != 0xfc00 && a & 0xff80 != 0xfe80 && a & 0xff00 != 0xff00,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_in_the_home_network_is_refused_in_every_spelling() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "radio.localhost",
            "127.0.0.1",
            "127.0.0.1.",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.9",
            "172.31.255.1",
            "192.168.7.7",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "255.255.255.255",
            "2130706433",
            "0x7f000001",
            "0x7f.1",
            "0x",
            "0177.0.0.1",
            "010.0.0.1",
            "192.168.257",
            "4294967296",
            "1.2.3.4.5",
            "%31%32%37.0.0.1",
            "\u{ff11}27.0.0.1",
            "[::1]",
            "[::]",
            "[fe80::1]",
            "[fe80::1%25en0]",
            "[fd00::1]",
            "[::ffff:192.168.7.7]",
            "[::ffff:7f00:1]",
            "[::127.0.0.1]",
            "[64:ff9b::10.1.2.3]",
            "[2002:0a01:0203::1]",
            "[::1",
            "::1",
            "",
        ] {
            for url in [
                format!("http://{host}/live"),
                format!("https://{host}:8000/live"),
                format!("http://radio.example@{host}/live"),
                format!("http://{host}?x=1"),
            ] {
                assert!(!is_public(&url), "{url}");
            }
        }
        // Parsers disagree on which side of the `@` this one goes to.
        assert!(!is_public("http://127.0.0.1\\@radio.example/live"));
    }

    #[test]
    fn a_public_stream_passes() {
        for url in [
            "http://stream.example/live",
            "https://stream.example:8443/live;stream.mp3?a=b@c",
            "http://user@stream.example/live",
            "http://1.fm/live",
            "http://10.fm.example/live",
            "http://8.8.8.8:8000/live",
            "http://100.128.0.1/live",
            "http://172.32.0.1/live",
            "http://[2606:4700::1111]:8000/live",
            "http://[::ffff:8.8.8.8]/live",
        ] {
            assert!(is_public(url), "{url}");
        }
    }
}
