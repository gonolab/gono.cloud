//! What the configuration says about a plugin, whichever table names it (`[payments.<id>]`,
//! and the product tables): where its component is, the hash it is pinned to, the hosts it may
//! call, its keys and its settings. The plugin host (`gono-server-plugins`) loads plugins from
//! these.

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Deserializer, de::Error as _};

/// The prefix of a component embedded in the binary.
pub const BUILTIN_PREFIX: &str = "builtin:";

/// Where a plugin's component is: `plugin = "builtin:<name>"` or `plugin = "<path>"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginRef {
    /// A component embedded in the binary at build time, by its name (D9).
    Builtin(String),
    /// A component file; relative paths are relative to the configuration file.
    File(PathBuf),
}

impl PluginRef {
    /// Reads `builtin:<name>` or a path. `None` for an empty text or an empty builtin name.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(name) = text.strip_prefix(BUILTIN_PREFIX) {
            return (!name.is_empty()).then(|| Self::Builtin(name.to_owned()));
        }
        (!text.is_empty()).then(|| Self::File(PathBuf::from(text)))
    }

    /// Makes a relative file path absolute by joining it onto `base_dir`.
    pub fn resolve(&mut self, base_dir: &std::path::Path) {
        if let Self::File(path) = self
            && path.is_relative()
        {
            *path = base_dir.join(&*path);
        }
    }
}

impl fmt::Display for PluginRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin(name) => write!(f, "{BUILTIN_PREFIX}{name}"),
            Self::File(path) => write!(f, "{}", path.display()),
        }
    }
}

impl<'de> Deserialize<'de> for PluginRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            D::Error::custom("expected `builtin:<name>` or the path of a component file")
        })
    }
}

/// Whether `text` is an id of the kind plugins, channels, products, plans and keys have:
/// 1 to 32 lower-case ASCII letters, digits and `-`, starting with a letter or digit.
pub fn is_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 32
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `text` is a SHA-256 in lower-case hex, as `plugin_sha256` gives it.
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `text` is an entry of `http_hosts`: a lower-case host name (or an IP address), with
/// an optional `:port`; no scheme, path or wildcard.
pub fn is_http_host(text: &str) -> bool {
    let (host, port) = match text.rsplit_once(':') {
        // An IPv6 address in brackets, or a host with a port.
        Some((host, port)) if !host.is_empty() && !port.contains(']') => (host, Some(port)),
        _ => (text, None),
    };
    if let Some(port) = port
        && port.parse::<u16>().map_or(true, |port| port == 0)
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Whether `text` is an ISO 4217 code: three upper-case ASCII letters.
pub fn is_currency(text: &str) -> bool {
    text.len() == 3 && text.bytes().all(|b| b.is_ascii_uppercase())
}

/// A TOML table as JSON, the form plugins get their settings in (`context.settings`). Dates
/// and times become strings in TOML's own notation.
pub fn settings_json(settings: &toml::Table) -> serde_json::Value {
    fn convert(value: &toml::Value) -> serde_json::Value {
        match value {
            toml::Value::String(text) => serde_json::Value::String(text.clone()),
            toml::Value::Integer(number) => serde_json::Value::from(*number),
            toml::Value::Float(number) => serde_json::Number::from_f64(*number)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            toml::Value::Boolean(flag) => serde_json::Value::Bool(*flag),
            toml::Value::Datetime(datetime) => serde_json::Value::String(datetime.to_string()),
            toml::Value::Array(items) => items.iter().map(convert).collect(),
            toml::Value::Table(table) => table
                .iter()
                .map(|(key, value)| (key.clone(), convert(value)))
                .collect(),
        }
    }
    convert(&toml::Value::Table(settings.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_refs_parse() {
        assert_eq!(
            PluginRef::parse("builtin:wechat-pay"),
            Some(PluginRef::Builtin("wechat-pay".to_owned()))
        );
        assert_eq!(
            PluginRef::parse(" plugins/x.wasm "),
            Some(PluginRef::File("plugins/x.wasm".into()))
        );
        assert_eq!(PluginRef::parse("builtin:"), None);
        assert_eq!(PluginRef::parse(""), None);
        let mut file = PluginRef::parse("plugins/x.wasm").unwrap();
        file.resolve(std::path::Path::new("/etc/gono-cloud"));
        assert_eq!(
            file,
            PluginRef::File("/etc/gono-cloud/plugins/x.wasm".into())
        );
        assert_eq!(file.to_string(), "/etc/gono-cloud/plugins/x.wasm");
        let mut builtin = PluginRef::parse("builtin:alipay").unwrap();
        builtin.resolve(std::path::Path::new("/etc"));
        assert_eq!(builtin.to_string(), "builtin:alipay");
    }

    #[test]
    fn ids_hashes_hosts_and_currencies() {
        assert!(is_id("wechat-pay"));
        assert!(is_id("a"));
        assert!(!is_id("WeChat"));
        assert!(!is_id("-x"));
        assert!(!is_id("wechat_pay"));
        assert!(!is_id(&"a".repeat(33)));
        assert!(is_sha256(&"0a".repeat(32)));
        assert!(!is_sha256(&"0A".repeat(32)));
        assert!(!is_sha256("abc"));
        for host in [
            "api.mch.weixin.qq.com",
            "localhost:8443",
            "127.0.0.1",
            "[::1]:443",
            "[2001:db8::1]",
        ] {
            assert!(is_http_host(host), "{host}");
        }
        for host in [
            "",
            "https://api.example.com",
            "API.example.com",
            "*.example.com",
            "api.example.com/x",
            "api.example.com:0",
            "api.example.com:x",
            "a..b",
            "-a.example.com",
        ] {
            assert!(!is_http_host(host), "{host}");
        }
        assert!(is_currency("CNY"));
        assert!(!is_currency("cny"));
        assert!(!is_currency("CN"));
    }

    #[test]
    fn settings_become_json() {
        let settings: toml::Table = toml::from_str(
            "mchid = \"1900000000\"\nlimit = 3\nrate = 0.5\non = true\nwhen = 2027-01-15T00:00:00+08:00\n\
             list = [1, \"a\"]\n[nested]\nx = 1\n",
        )
        .unwrap();
        assert_eq!(
            settings_json(&settings),
            serde_json::json!({
                "mchid": "1900000000",
                "limit": 3,
                "rate": 0.5,
                "on": true,
                "when": "2027-01-15T00:00:00+08:00",
                "list": [1, "a"],
                "nested": {"x": 1},
            })
        );
        assert_eq!(settings_json(&toml::Table::new()), serde_json::json!({}));
    }
}
