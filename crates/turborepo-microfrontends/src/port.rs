pub(crate) const MIN_PORT: u16 = 3000;
pub(crate) const MAX_PORT: u16 = 8000;
const PORT_RANGE: u16 = MAX_PORT - MIN_PORT;

pub(crate) fn generate_port_from_name(name: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in name.chars() {
        let code = u32::from(c) as i32;
        hash = (hash << 5).overflowing_sub(hash).0.overflowing_add(code).0;
    }
    let hash = hash.abs_diff(0);
    let port = hash % u32::from(PORT_RANGE);
    MIN_PORT + port as u16
}

pub(crate) fn parse_port_from_host(host: &str) -> Option<u16> {
    let without_protocol = if let Some(idx) = host.find("://") {
        &host[idx + 3..]
    } else {
        host
    };

    if let Some(colon_idx) = without_protocol.rfind(':')
        && let Ok(port) = without_protocol[colon_idx + 1..].parse::<u16>()
    {
        return Some(port);
    }

    None
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn generate_port_matches_independent_pins_and_bounds() {
        let cases = [
            ("", 3000),
            ("a", 3097),
            ("web", 5588),
            ("docs", 6955),
            ("test-450", 7724),
            ("my-vercel-project", 4580),
            ("my-very-long-application-name", 5253),
            ("\u{10ffff}", 7111),
            ("café-🚀", 5180),
        ];

        for (name, expected) in cases {
            let port = generate_port_from_name(name);
            assert_eq!(port, expected, "unexpected port for '{name}'");
            assert_eq!(
                generate_port_from_name(name),
                port,
                "port should be deterministic for '{name}'"
            );
            assert!(
                (MIN_PORT..MAX_PORT).contains(&port),
                "port {port} out of range for '{name}'"
            );
        }
    }

    #[test]
    fn parse_port_from_host_extracts_valid_u16_ports() {
        let cases = [
            ("localhost:3000", Some(3000)),
            ("http://localhost:3000", Some(3000)),
            ("https://127.0.0.1:8080", Some(8080)),
            ("localhost", None),
            ("http://localhost", None),
            ("localhost:notaport", None),
            ("localhost:70000", None),
            ("", None),
        ];

        for (host, expected) in cases {
            assert_eq!(
                parse_port_from_host(host),
                expected,
                "unexpected port parsed from '{host}'"
            );
        }
    }
}
