use std::io::ErrorKind;

use ureq::ProxyProtocol;

use crate::error::Error;
use crate::shipper::is_broken_connection;

const SCHEME: &str = "it must begin with http://, because only HTTP proxies are supported";
const FORM: &str = "it must be http://host:port or http://user:password@host:port, with special \
                    characters in the user name and password percent-encoded";

/// An HTTP proxy that every connection to the server goes through.
///
/// It may hold a password, so it deliberately cannot be printed. Messages show its name only.
#[derive(Clone)]
pub struct Proxy {
    name: String,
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
        Ok(Self {
            name: format!("{}:{port}", parsed.host()),
            settings,
        })
    }

    /// The proxy as the HTTP client takes it.
    pub fn settings(&self) -> &ureq::Proxy {
        &self.settings
    }

    /// The proxy as messages show it: `host:port`, without credentials.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Says what the proxy had to do with an error of a request that went through it.
    ///
    /// The proxy is the only peer of the connection, so an error of the operating system concerns the proxy.
    /// Errors of TLS come as `InvalidData` and concern the server. After a timeout or a broken connection it
    /// is not known which of the two was at fault. Malformed settings stay as they are, because nothing was
    /// sent.
    pub fn explain(&self, error: Error) -> Error {
        let proxy = self.name.clone();
        match error {
            Error::Unreachable(cause @ ureq::Error::ConnectProxyFailed(_)) => {
                match refused_with(&cause) {
                    Some(407) => Error::ProxyCredentials { proxy },
                    Some(status @ 500..) => Error::ProxyFailed { proxy, status },
                    Some(status) => Error::ProxyRefused { proxy, status },
                    None => Error::ProxyUnreachable { proxy, cause },
                }
            }
            Error::Unreachable(cause) if is_system_error(&cause) => {
                Error::ProxyUnreachable { proxy, cause }
            }
            Error::Unreachable(ureq::Error::Http(_) | ureq::Error::BadUri(_)) => error,
            _ => Error::ThroughProxy {
                proxy,
                error: Box::new(error),
            },
        }
    }
}

/// The status with which the proxy refused a tunnel. The HTTP client gives it only within a text, such as
/// `proxy server responded 403/403`.
fn refused_with(error: &ureq::Error) -> Option<u16> {
    let ureq::Error::ConnectProxyFailed(text) = error else {
        return None;
    };
    let (status, _) = text
        .strip_prefix("proxy server responded ")?
        .split_once('/')?;
    status.parse().ok()
}

/// Whether the proxy could not be found, or the operating system reported an error other than the loss of
/// a connection that had been made.
fn is_system_error(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::HostNotFound => true,
        ureq::Error::Io(cause) => {
            cause.kind() != ErrorKind::InvalidData && !is_broken_connection(error)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::io;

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

            assert_eq!(proxy.name(), format!("{host}:{port}"), "{value}");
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

    #[test]
    fn says_what_the_proxy_had_to_do_with_an_error() {
        let io = |kind: ErrorKind| ureq::Error::Io(io::Error::new(kind, "details"));
        let refused = |text: &str| ureq::Error::ConnectProxyFailed(text.to_owned());
        let malformed = ureq::http::Uri::try_from("a b").unwrap_err();
        let unreachable = "cannot reach the proxy h:1: ";
        let could_not_reach = "It could not reach the host and port of LARADAR_URL: Laradar may be \
                               down, or the address wrong";
        let through = "through the proxy h:1: cannot reach the server: ";
        let cases = [
            (
                refused("proxy server responded 407/407"),
                "the proxy h:1 answered 407. LARADAR_PROXY needs a user name and a password that it accepts",
                "",
            ),
            (
                refused("proxy server responded 403/403"),
                "the proxy h:1 refused the tunnel with 403. It must allow CONNECT to the host and port of \
                 LARADAR_URL",
                "",
            ),
            (
                refused("proxy server responded 202/202"),
                "the proxy h:1 refused the tunnel with 202. It must allow CONNECT to the host and port of \
                 LARADAR_URL",
                "",
            ),
            (
                refused("proxy server responded 499/499"),
                "the proxy h:1 refused the tunnel with 499. It must allow CONNECT to the host and port of \
                 LARADAR_URL",
                "",
            ),
            (
                refused("proxy server responded 500/500"),
                "the proxy h:1 refused the tunnel with 500. ",
                could_not_reach,
            ),
            (
                refused("proxy server responded 502/502"),
                "the proxy h:1 refused the tunnel with 502. ",
                could_not_reach,
            ),
            (
                refused("proxy server responded 503/503"),
                "the proxy h:1 refused the tunnel with 503. ",
                could_not_reach,
            ),
            (
                refused("proxy server responded 504/504"),
                "the proxy h:1 refused the tunnel with 504. ",
                could_not_reach,
            ),
            (
                refused("proxy server did not respond"),
                unreachable,
                "CONNECT proxy failed: proxy server did not respond",
            ),
            (
                refused("another text"),
                unreachable,
                "CONNECT proxy failed: another text",
            ),
            (ureq::Error::HostNotFound, unreachable, "host not found"),
            (io(ErrorKind::ConnectionRefused), unreachable, "io: details"),
            (io(ErrorKind::Other), unreachable, "io: details"),
            (io(ErrorKind::InvalidData), through, "io: details"),
            (io(ErrorKind::BrokenPipe), through, "io: details"),
            (io(ErrorKind::UnexpectedEof), through, "io: details"),
            (
                ureq::Error::Timeout(ureq::Timeout::Connect),
                through,
                "timeout: connect",
            ),
            (
                ureq::Error::Timeout(ureq::Timeout::Global),
                through,
                "timeout: global",
            ),
            (
                ureq::Error::BadUri("text".to_owned()),
                "cannot reach the server: bad uri: text",
                "",
            ),
            (
                ureq::Error::Http(malformed.into()),
                "cannot reach the server: http: invalid uri character",
                "",
            ),
        ];
        let proxy =
            Proxy::parse("http://user:secret@h:1").unwrap_or_else(|error| panic!("{error}"));
        for (error, start, end) in cases {
            let message = proxy.explain(Error::Unreachable(error)).to_string();
            assert_eq!(message, format!("{start}{end}"));
        }

        let broken = || Error::UploadBroken(io(ErrorKind::BrokenPipe));
        assert_eq!(
            proxy.explain(broken()).to_string(),
            format!("through the proxy h:1: {}", broken())
        );
    }
}
