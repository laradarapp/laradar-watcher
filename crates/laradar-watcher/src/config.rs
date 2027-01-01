use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::Error;
use crate::proxy::Proxy;

const PROXY: &str = "LARADAR_PROXY";

/// What the watcher needs to know to serve one environment.
///
/// It holds the token and perhaps the password of a proxy, so it deliberately cannot be printed.
pub struct Config {
    /// Base URL of the Laradar server.
    pub url: String,
    /// Ingest token of the environment.
    pub token: String,
    /// Directory shared with `laradar-beacon`.
    pub spool: PathBuf,
    /// Proxy to reach the server through. Without one the watcher connects directly.
    pub proxy: Option<Proxy>,
}

impl Config {
    /// Reads the configuration through `variable`, which looks up an environment variable.
    ///
    /// Everything but the proxy is required. A fallback would send events to a server nobody chose.
    pub fn read(variable: impl Fn(&str) -> Option<OsString>) -> Result<Self, Error> {
        let optional = |name| variable(name).filter(|value| !value.is_empty());
        let required = |name| optional(name).ok_or(Error::MissingVariable(name));
        let as_text = |name, value: OsString| {
            value
                .into_string()
                .map_err(|_| Error::VariableNotText(name))
        };
        let text = |name| as_text(name, required(name)?);
        let proxy = optional(PROXY)
            .map(|value| Proxy::parse(&as_text(PROXY, value)?))
            .transpose()?;

        Ok(Self {
            url: text("LARADAR_URL")?,
            token: text("LARADAR_TOKEN")?,
            spool: required("LARADAR_SPOOL")?.into(),
            proxy,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use std::os::unix::ffi::OsStringExt;
    use std::path::Path;

    use super::*;

    const COMPLETE: [(&str, &str); 3] = [
        ("LARADAR_URL", "https://laradar.example"),
        ("LARADAR_TOKEN", "secret-token"),
        ("LARADAR_SPOOL", "/srv/app/storage/laradar"),
    ];

    fn read(variables: &[(&str, &str)]) -> Result<Config, Error> {
        Config::read(|wanted| {
            variables
                .iter()
                .find(|(name, _)| *name == wanted)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn reads_all_three_variables() {
        let config = read(&COMPLETE).unwrap_or_else(|error| panic!("{error}"));

        assert_eq!(config.url, "https://laradar.example");
        assert_eq!(config.token, "secret-token");
        assert_eq!(config.spool, Path::new("/srv/app/storage/laradar"));
    }

    #[test]
    fn connects_directly_unless_a_proxy_is_named() {
        let with_proxy = |value| {
            let variables = [COMPLETE.as_slice(), &[("LARADAR_PROXY", value)]].concat();
            read(&variables).unwrap_or_else(|error| panic!("{error}"))
        };

        assert!(read(&COMPLETE).is_ok_and(|config| config.proxy.is_none()));
        assert!(with_proxy("").proxy.is_none());
        let proxy = with_proxy("http://proxy.example:3128").proxy.unwrap();
        assert_eq!(proxy.settings().host(), "proxy.example");
    }

    #[test]
    fn names_a_proxy_that_is_not_text() {
        let error = Config::read(|name| match name {
            "LARADAR_PROXY" => Some(OsString::from_vec(b"http://secret\xff@h:1".to_vec())),
            _ => Some("set".into()),
        })
        .err()
        .unwrap();

        assert_eq!(error.to_string(), "LARADAR_PROXY is not valid UTF-8");
    }

    #[test]
    fn names_a_missing_or_empty_variable_without_showing_the_token() {
        for (missing, _) in COMPLETE {
            let without: Vec<_> = COMPLETE
                .into_iter()
                .filter(|(name, _)| *name != missing)
                .collect();
            let empty =
                COMPLETE.map(|(name, value)| (name, if name == missing { "" } else { value }));

            for variables in [without.as_slice(), &empty] {
                let message = read(variables).err().unwrap().to_string();
                assert_eq!(message, format!("{missing} is not set"));
            }
        }
    }
}
