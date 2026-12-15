//! The process's explicit settings for opening HTTP media.
use ddb_core::config::Preferences;
use ddb_plugin_api::Media;
use ddb_vfs::Vfs;
use std::{io, sync::OnceLock, time::Duration};

enum Network {
    Ready(Vfs),
    Unavailable(String),
}

static NETWORK: OnceLock<Network> = OnceLock::new();

fn base() -> Vfs {
    Vfs::new(Duration::from_secs(3))
}

fn configured(agent: Option<&str>, proxy: bool, endpoint: Option<&str>) -> io::Result<Vfs> {
    if proxy && endpoint.is_none() {
        return Err(io::Error::other(
            "An enabled HTTP proxy requires an endpoint",
        ));
    }
    base()
        .with_user_agent(agent)?
        .with_http_proxy(if proxy { endpoint } else { None })
}

#[cfg(feature = "gtk4")]
pub(crate) fn validate(agent: Option<&str>, proxy: bool, endpoint: Option<&str>) -> io::Result<()> {
    configured(agent, proxy, endpoint).map(|_| ())
}

impl Network {
    fn from_preferences(prefs: &Preferences) -> Self {
        let settings = prefs.components.get("network");
        let text = |key| {
            settings
                .and_then(|s| s.get(key))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let proxy = settings
            .and_then(|s| s.get("proxy_enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let agent = text("user_agent");
        let endpoint = text("proxy_endpoint");
        match configured(agent, proxy, endpoint) {
            Ok(vfs) => Self::Ready(vfs),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        match self {
            Self::Ready(vfs) => vfs.open(uri),
            Self::Unavailable(reason) => {
                let (scheme, _) = uri.split_once(':').unwrap_or_default();
                if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                    Err(io::Error::other(format!(
                        "Network media is disabled: {reason}"
                    )))
                } else {
                    base().open(uri)
                }
            }
        }
    }
}

pub fn configure(prefs: &Preferences) {
    let _ = NETWORK.set(Network::from_preferences(prefs));
}

pub fn open(uri: &str) -> io::Result<Box<dyn Media>> {
    NETWORK.get_or_init(|| Network::Ready(base())).open(uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn an_invalid_proxy_never_turns_into_a_direct_network_connection() -> io::Result<()> {
        let mut prefs = Preferences::default();
        prefs.set(Some("network"), "proxy_enabled", true.into());
        let setup = Network::from_preferences(&prefs);
        let result = setup.open("https://example.invalid/audio");
        assert!(matches!(result, Err(error) if error.to_string().contains("requires an endpoint")));
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("local");
        std::fs::write(&path, b"local media")?;
        let mut bytes = Vec::new();
        setup
            .open(path.to_str().unwrap())?
            .read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"local media");
        Ok(())
    }
}
