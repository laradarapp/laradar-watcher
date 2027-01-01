use ureq::ProxyProtocol;

use crate::error::Error;

const SCHEME: &str = "it must begin with http://, because only HTTP proxies are supported";
const FORM: &str = "it must be http://host:port or http://user:password@host:port, with special \
                    characters in the user name and password percent-encoded";

/// An HTTP proxy that every connection to the server goes through.
///
/// It may hold a password, so it deliberately cannot be printed.
pub struct Proxy {
    settings: ureq::Proxy,
}

impl Proxy {
    /// Reads the value of `LARADAR_PROXY`. An error names the rule that the value breaks, never the value.
    ///
    /// The HTTP client is more lenient than this. It would take `http://user:12#x@host:3128` for the host
    /// `user`, and part of the credentials would pass for an address that messages may show. What can end
    /// an address early is therefore refused before the client sees it.
    ///
    /// The client forwards plain HTTP without a tunnel unless told otherwise, and an answer of the proxy
    /// would then read as one of the server.
    pub fn parse(value: &str) -> Result<Self, Error> {
        let address = match value.split_once("://") {
            Some((scheme, address)) if scheme.eq_ignore_ascii_case("http") => address,
            _ => return Err(Error::InvalidProxy(SCHEME)),
        };
        let address = address.strip_suffix('/').unwrap_or(address);
        if address.contains(['/', '?', '#']) {
            return Err(Error::InvalidProxy(FORM));
        }

        let parsed = ureq::Proxy::new(&format!("http://{address}"))
            .map_err(|_| Error::InvalidProxy(FORM))?;
        let port = parsed
            .uri()
            .port_u16()
            .filter(|&port| port != 0)
            .ok_or(Error::InvalidProxy(FORM))?;

        let mut builder = ureq::Proxy::builder(ProxyProtocol::Http)
            .host(parsed.host())
            .port(port)
            .force_tunnel(true);
        if let Some(username) = parsed.username() {
            builder = builder.username(username);
        }
        if let Some(password) = parsed.password() {
            builder = builder.password(password);
        }
        let settings = builder.build().map_err(|_| Error::InvalidProxy(FORM))?;
        Ok(Self { settings })
    }

    /// The proxy as the HTTP client takes it.
    pub fn settings(&self) -> &ureq::Proxy {
        &self.settings
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic)]

    use super::*;

    #[test]
    fn reads_an_address_with_and_without_credentials() {
        let cases = [
            ("http://h:1", "h", 1, None, None),
            ("HTTP://h:1", "h", 1, None, None),
            ("http://h:1/", "h", 1, None, None),
            ("http://[::1]:3128", "[::1]", 3128, None, None),
            (
                "http://user:p%40ss%2F@proxy.example:3128",
                "proxy.example",
                3128,
                Some("user"),
                Some("p@ss/"),
            ),
            ("http://user@h:1", "h", 1, Some("user"), None),
        ];
        for (value, host, port, username, password) in cases {
            let proxy = Proxy::parse(value).unwrap_or_else(|error| panic!("{value}: {error}"));
            let settings = proxy.settings();

            assert_eq!(settings.host(), host, "{value}");
            assert_eq!(settings.port(), port, "{value}");
            assert_eq!(settings.username(), username, "{value}");
            assert_eq!(settings.password(), password, "{value}");
            assert!(settings.force_tunnel(), "{value}");
        }
    }

    #[test]
    fn names_the_rule_that_a_value_breaks_and_never_the_value() {
        let scheme = "LARADAR_PROXY cannot be used: it must begin with http://, because only HTTP \
                      proxies are supported";
        let form = "LARADAR_PROXY cannot be used: it must be http://host:port or \
                    http://user:password@host:port, with special characters in the user name and \
                    password percent-encoded";
        let cases = [
            ("proxy.example:3128", scheme),
            ("https://proxy.example:3128", scheme),
            ("socks5://proxy.example:1080", scheme),
            ("http://", form),
            ("http://:3128", form),
            ("http://user:secret@:3128", form),
            ("http://proxy.example", form),
            ("http://user:secret@proxy.example", form),
            ("http://proxy.example:0", form),
            ("http://proxy.example:99999", form),
            ("http://proxy.example:3128/path", form),
            ("http://proxy.example:3128?query", form),
            ("http://proxy example:3128", form),
            ("http://proxy.example:3128\n", form),
            ("http://user:12#x@host:3128", form),
            ("http://user:12/x@host:3128", form),
        ];
        for (value, expected) in cases {
            let message = Proxy::parse(value)
                .err()
                .map_or_else(String::new, |error| error.to_string());
            assert_eq!(message, expected, "{value}");
        }
    }
}
