//! Which IPs a fetch may reach: the same rule as Python's `ipaddress` `is_global`, which the
//! original implementation used, after unwrapping IPv4-mapped and NAT64 (64:ff9b::/96) addresses.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn in_v4(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

fn in_v6(ip: Ipv6Addr, net: &str, prefix: u32) -> bool {
    let net: Ipv6Addr = net.parse().unwrap();
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

fn v4_private(ip: Ipv4Addr) -> bool {
    const EXCEPT: &[([u8; 4], u32)] = &[([192, 0, 0, 9], 32), ([192, 0, 0, 10], 32)];
    const PRIVATE: &[([u8; 4], u32)] = &[
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 29),
        ([192, 0, 0, 170], 31),
        ([192, 0, 2, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([240, 0, 0, 0], 4),
        ([255, 255, 255, 255], 32),
    ];
    PRIVATE.iter().any(|(n, p)| in_v4(ip, *n, *p)) && !EXCEPT.iter().any(|(n, p)| in_v4(ip, *n, *p))
}

fn v6_private(ip: Ipv6Addr) -> bool {
    const EXCEPT: &[(&str, u32)] = &[("2001:1::1", 128), ("2001:1::2", 128), ("2001:3::", 32), ("2001:4:112::", 48), ("2001:20::", 28), ("2001:30::", 28)];
    const PRIVATE: &[(&str, u32)] = &[
        ("::1", 128),
        ("::", 128),
        ("::ffff:0:0", 96),
        ("64:ff9b:1::", 48),
        ("100::", 64),
        ("2001::", 23),
        ("2001:db8::", 32),
        ("2001:10::", 28),
        ("fc00::", 7),
        ("fe80::", 10),
    ];
    PRIVATE.iter().any(|(n, p)| in_v6(ip, n, *p)) && !EXCEPT.iter().any(|(n, p)| in_v6(ip, n, *p))
}

/// Whether a fetch may connect to `ip`.
pub fn public(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                IpAddr::V4(v4)
            } else if in_v6(v6, "64:ff9b::", 96) {
                IpAddr::V4(Ipv4Addr::from((u128::from(v6) & 0xFFFF_FFFF) as u32))
            } else {
                IpAddr::V6(v6)
            }
        }
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => !in_v4(v4, [100, 64, 0, 0], 10) && !v4_private(v4) && !v4.is_multicast(),
        IpAddr::V6(v6) => !v6_private(v6) && !v6.is_multicast(),
    }
}

/// Parses an IP the way the original did: a scope id ("%eth0") is ignored.
pub fn parse_ip(text: &str) -> Option<IpAddr> {
    text.split('%').next()?.parse().ok()
}
