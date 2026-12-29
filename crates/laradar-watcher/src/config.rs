use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::Error;

/// What the watcher needs to know to serve one environment.
///
/// It holds the token, so it deliberately cannot be printed.
pub struct Config {
    /// Base URL of the Laradar server.
    pub url: String,
    /// Ingest token of the environment.
    pub token: String,
    /// Directory shared with `laradar-beacon`.
    pub spool: PathBuf,
}

impl Config {
    /// Reads the configuration through `variable`, which looks up an environment variable.
    ///
    /// Everything is required. A fallback would send events to a server nobody chose.
    pub fn read(variable: impl Fn(&str) -> Option<OsString>) -> Result<Self, Error> {
        let required = |name| {
            variable(name)
                .filter(|value| !value.is_empty())
                .ok_or(Error::MissingVariable(name))
        };
        let text = |name| {
            required(name)?
                .into_string()
                .map_err(|_| Error::VariableNotText(name))
        };

        Ok(Self {
            url: text("LARADAR_URL")?,
            token: text("LARADAR_TOKEN")?,
            spool: required("LARADAR_SPOOL")?.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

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
