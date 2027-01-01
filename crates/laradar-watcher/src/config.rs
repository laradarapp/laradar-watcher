use std::ffi::OsString;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use ureq::http::Uri;
use ureq::http::uri::Scheme;
use ureq::tls::{PemItem, RootCerts, parse_pem};

use crate::error::Error;
use crate::proxy::Proxy;

const PROXY: &str = "LARADAR_PROXY";
const AUTHORITIES: &str = "LARADAR_CA_FILE";

/// The longest path, in bytes, that a message shows although nothing exists there.
const LONGEST_SHOWN: usize = 255;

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
    /// Authorities to trust in addition to the public ones.
    pub authorities: Option<RootCerts>,
}

impl Config {
    /// Reads the configuration through `variable`, which looks up an environment variable.
    ///
    /// Everything but the proxy and the authorities is required. A fallback would send events to a server
    /// nobody chose. The file of the authorities is read here, once.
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
        let authorities = optional(AUTHORITIES)
            .map(|path| read_authorities(path.into()))
            .transpose()?;

        Ok(Self {
            url: text("LARADAR_URL")?,
            token: text("LARADAR_TOKEN")?,
            spool: required("LARADAR_SPOOL")?.into(),
            proxy,
            authorities,
        })
    }

    /// What is unsafe about the settings, although they work.
    pub fn warning(&self) -> Option<&'static str> {
        is_exposed(&self.url).then_some(
            "warning: LARADAR_URL is not encrypted, because it begins with http://. Whoever answers in the \
             place of the server can read the token and confirm batches, which are then deleted",
        )
    }
}

/// Whether requests to this address leave the machine unencrypted. An address that cannot be used is
/// reported when it is.
fn is_exposed(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    uri.scheme() == Some(&Scheme::HTTP) && !uri.host().is_some_and(is_loopback)
}

fn is_loopback(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || address
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn read_authorities(path: PathBuf) -> Result<RootCerts, Error> {
    match fs::read(&path) {
        Ok(pem) => certificates(&pem).ok_or(Error::InvalidAuthorities(path)),
        Err(_) if may_be_content(&path) => Err(Error::PastedAuthorities),
        Err(cause) => Err(Error::UnreadableAuthorities { path, cause }),
    }
}

/// Whether a value that could not be read as a file may be the content of one, which must not be shown.
///
/// Base64 without its `-----BEGIN` line looks like a relative path, and a short key is no longer than one. So
/// only a full path of ordinary length is taken for a path, or one where something exists.
fn may_be_content(path: &Path) -> bool {
    let is_plausible = path.is_absolute()
        && path.as_os_str().len() <= LONGEST_SHOWN
        && !path.to_string_lossy().contains("-----BEGIN");
    !is_plausible && !path.exists()
}

/// Takes the certificates of a PEM file and passes over anything else in it, such as a key. There are none to
/// trust if one is damaged.
///
/// Whether a block that calls itself a certificate is one cannot be told here. The HTTP client ignores it if not.
fn certificates(pem: &[u8]) -> Option<RootCerts> {
    let found: Vec<_> = parse_pem(pem)
        .filter_map(|item| match item {
            Ok(PemItem::Certificate(certificate)) => Some(Ok(certificate)),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<_, _>>()
        .ok()?;
    (!found.is_empty()).then(|| found.into())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;

    use ureq::tls::Certificate;

    use super::*;

    const COMPLETE: [(&str, &str); 3] = [
        ("LARADAR_URL", "https://laradar.example"),
        ("LARADAR_TOKEN", "secret-token"),
        ("LARADAR_SPOOL", "/srv/app/storage/laradar"),
    ];

    const NOT_A_PATH: &str =
        "LARADAR_CA_FILE cannot be used: it must be the full path of a file, not its content";

    /// A whole PEM file, encoded once more.
    const PEM_AS_BASE64: &str =
        "LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS0tLS0tClptbHljM1E9Ci0tLS0tRU5EIENFUlRJRklDQVRFLS0tLS0K";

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
    fn warns_of_an_address_that_is_not_encrypted_unless_it_is_this_machine() {
        let cases = [
            ("http://laradar.example", true),
            ("HTTP://laradar.example:8000/", true),
            ("http://192.168.1.5", true),
            ("http://localhost.example", true),
            ("http://127.0.0.1.example", true),
            ("http://localhost@laradar.example", true),
            ("https://laradar.example", false),
            ("http://localhost:8000", false),
            ("http://LOCALHOST", false),
            ("http://127.0.0.1:8000", false),
            ("http://127.8.0.1", false),
            ("http://[::1]:8000/", false),
            ("laradar.example", false),
            ("http://", false),
        ];
        for (url, expected) in cases {
            let variables = [
                ("LARADAR_URL", url),
                ("LARADAR_TOKEN", "secret-token"),
                ("LARADAR_SPOOL", "/spool"),
            ];
            let config = read(&variables).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(config.warning().is_some(), expected, "{url}");
        }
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
    fn trusts_public_authorities_only_unless_a_file_is_named() {
        let empty = [COMPLETE.as_slice(), &[("LARADAR_CA_FILE", "")]].concat();

        for variables in [COMPLETE.as_slice(), &empty] {
            assert!(read(variables).is_ok_and(|config| config.authorities.is_none()));
        }
    }

    #[test]
    fn names_a_file_that_cannot_be_read() {
        let named = [
            COMPLETE.as_slice(),
            &[("LARADAR_CA_FILE", "/nonexistent/authority.pem")],
        ]
        .concat();

        assert_eq!(
            read(&named).err().unwrap().to_string(),
            "LARADAR_CA_FILE cannot be used: cannot read /nonexistent/authority.pem: No such file or \
             directory (os error 2)"
        );
    }

    #[test]
    fn does_not_show_a_file_that_was_pasted_in_place_of_its_path() {
        let certificate = block("CERTIFICATE", "Zmlyc3Q=");
        let key = block("PRIVATE KEY", "a2V5");
        let base64 = "MIIBszCCAVmgAwIBAgIUQ+x/9Zk3".repeat(20);
        for pasted in [
            base64.clone(),
            base64.replace('/', "+"),
            base64.replace("Zk3", "Zk3\n"),
            "MC4CAQAwBQYDK2VwBCIEIJ+DYvh6SEqVTm50DFtMDoQikTmiCqirVv9mWG9qfSnF".to_owned(),
            PEM_AS_BASE64.to_owned(),
            base64.repeat(100),
            format!("/{base64}"),
            format!("/{}", "a/".repeat(5_000)),
            certificate.clone(),
            format!("{key}{certificate}"),
            format!("The authority\n{certificate}"),
            certificate.repeat(200),
        ] {
            let variables = [COMPLETE.as_slice(), &[("LARADAR_CA_FILE", &pasted)]].concat();
            assert_eq!(
                read(&variables).err().unwrap().to_string(),
                NOT_A_PATH,
                "{pasted}"
            );
        }
    }

    #[test]
    fn asks_for_the_full_path_when_a_relative_one_leads_nowhere() {
        for relative in ["authority.pem", "./certs/authority.pem", "~/authority.pem"] {
            let variables = [COMPLETE.as_slice(), &[("LARADAR_CA_FILE", relative)]].concat();
            assert_eq!(read(&variables).err().unwrap().to_string(), NOT_A_PATH);
        }
    }

    #[test]
    fn reads_a_relative_path_that_leads_to_a_file() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let relative = Path::new(directory.path().file_name().unwrap()).join("authority.pem");
        fs::write(&relative, block("CERTIFICATE", "Zmlyc3Q=")).unwrap();

        assert!(relative.is_relative());
        assert!(read_authorities(relative).is_ok());
    }

    #[test]
    fn names_what_exists_but_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let unreadable = directory.path().join("authority.pem");
        fs::write(&unreadable, "").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

        let is_superuser = fs::read(&unreadable).is_ok();
        for (path, cause) in [
            (directory.path().to_owned(), "Is a directory (os error 21)"),
            (PathBuf::from("src"), "Is a directory (os error 21)"),
            (unreadable, "Permission denied (os error 13)"),
        ] {
            if is_superuser && cause.starts_with("Permission") {
                continue;
            }
            assert_eq!(
                read_authorities(path.clone()).err().unwrap().to_string(),
                format!(
                    "LARADAR_CA_FILE cannot be used: cannot read {}: {cause}",
                    path.display()
                )
            );
        }
    }

    #[test]
    fn takes_a_path_that_is_not_text() {
        let error = Config::read(|name| match name {
            "LARADAR_PROXY" => None,
            "LARADAR_CA_FILE" => Some(OsString::from_vec(b"/nonexistent/\xff.pem".to_vec())),
            _ => Some("set".into()),
        })
        .err()
        .unwrap();

        assert!(
            matches!(error, Error::UnreadableAuthorities { .. }),
            "{error}"
        );
    }

    /// A PEM block. The parser does not look at what its base64 stands for.
    fn block(label: &str, base64: &str) -> String {
        format!("-----BEGIN {label}-----\n{base64}\n-----END {label}-----\n")
    }

    #[test]
    fn takes_every_certificate_of_a_file_and_nothing_else() {
        let first = block("CERTIFICATE", "Zmlyc3Q=");
        let second = block("CERTIFICATE", "c2Vjb25k");
        let key = block("PRIVATE KEY", "a2V5");
        let cases = [
            (first.clone(), vec!["first"]),
            (
                format!("The first\n{first}\nThe second\n{second}"),
                vec!["first", "second"],
            ),
            (format!("{key}{first}"), vec!["first"]),
            (first.replace('\n', "\r\n"), vec!["first"]),
        ];
        for (pem, expected) in cases {
            let Some(RootCerts::Specific(found)) = certificates(pem.as_bytes()) else {
                panic!("nothing found in {pem}");
            };
            let found: Vec<_> = found.iter().map(Certificate::der).collect();
            let expected: Vec<_> = expected.into_iter().map(str::as_bytes).collect();
            assert_eq!(found, expected, "{pem}");
        }
    }

    #[test]
    fn refuses_what_is_not_a_pem_file_with_certificates() {
        let good = block("CERTIFICATE", "Zmlyc3Q=");
        let damaged = block("CERTIFICATE", "Zm!yc3Q=");
        let cases = [
            String::new(),
            "plain text".to_owned(),
            block("PRIVATE KEY", "a2V5"),
            damaged.clone(),
            good.replace("-----END CERTIFICATE-----\n", ""),
            format!("{good}{damaged}"),
        ];
        for pem in cases {
            assert!(certificates(pem.as_bytes()).is_none(), "{pem}");
        }
        assert!(certificates(b"\x30\x82\x01\xff\x00").is_none(), "DER");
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
