//! Settings for the gateway, read from the MyNVR config file.
//!
//! The Windows counterpart of
//! docker/main/rootfs/usr/local/nginx/get_nginx_settings.py.

use std::env;
use std::path::Path;

use serde_yaml::Value;

use crate::paths::paths;

pub const DEFAULT_INTERNAL_PORT: u16 = 5000;
pub const DEFAULT_EXTERNAL_PORT: u16 = 8971;

/// The config file, like frigate.util.config.find_config_file.
pub fn find_config_file() -> String {
    let path = env::var("CONFIG_FILE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{}/config.yml", paths().config_dir));

    if Path::new(&path).is_file() {
        path
    } else {
        path.replace("yml", "yaml")
    }
}

/// Read the MyNVR config file without validating it. Errors give an empty
/// config, MyNVR reports them itself and the defaults keep the UI reachable
/// so the config can be fixed in the editor.
pub fn load_config() -> Value {
    let path = find_config_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Value::Mapping(Default::default());
    };

    let parsed = if path.ends_with(".yaml") || path.ends_with(".yml") {
        serde_yaml::from_str::<Value>(&text).map_err(|e| e.to_string())
    } else if path.ends_with(".json") {
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
    } else {
        Ok(Value::Null)
    };

    match parsed {
        Ok(value @ Value::Mapping(_)) => value,
        Ok(_) => Value::Mapping(Default::default()),
        Err(e) => {
            println!("[WARNING] Unable to parse {path}, using default settings: {e}");
            Value::Mapping(Default::default())
        }
    }
}

/// A value in nested mappings, None for a missing or null value.
pub fn lookup<'a>(config: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let mut value = config;

    for key in keys {
        value = value.get(*key)?;
    }

    if value.is_null() { None } else { Some(value) }
}

fn truthy(value: Option<&Value>, default: bool) -> bool {
    match value {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) => false,
        Some(_) => true,
    }
}

/// A port the gateway serves, with the addresses it binds.
#[derive(Debug, Clone, PartialEq)]
pub struct Listener {
    pub port: u16,
    pub hosts: Vec<String>,
    pub tls: bool,
    pub internal: bool,
}

#[derive(Debug, Clone)]
pub struct GatewaySettings {
    pub tls_enabled: bool,
    pub internal_port: u16,
    pub external_port: u16,
    pub listeners: Vec<Listener>,
    pub base_path: String,
    pub web_dir: String,
    pub cert_dir: String,
    pub acme_dir: String,
}

impl GatewaySettings {
    /// The address of the web UI on this computer.
    pub fn web_ui_url(&self) -> String {
        let scheme = if self.tls_enabled { "https" } else { "http" };
        format!(
            "{scheme}://localhost:{}{}",
            self.external_port, self.base_path
        )
    }

    pub fn internal(&self) -> &Listener {
        self.listeners
            .iter()
            .find(|l| l.internal)
            .expect("the settings always have an internal listener")
    }
}

/// Split a listen setting, a port or an "ip:port" string.
fn split_listen(value: Option<&Value>, default_port: u16) -> (Option<String>, u16) {
    match value {
        None | Some(Value::Bool(_)) => (None, default_port),
        Some(Value::Number(n)) => (
            None,
            n.as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(default_port),
        ),
        Some(Value::String(text)) => {
            let text = text.trim();

            match text.rsplit_once(':') {
                None => (None, text.parse().unwrap_or(default_port)),
                Some((host, port)) => {
                    let host = host.trim_matches(|c| c == '[' || c == ']');
                    let host = (!host.is_empty()).then(|| host.to_string());
                    (host, port.parse().unwrap_or(default_port))
                }
            }
        }
        Some(_) => (None, default_port),
    }
}

pub fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.starts_with("127.") || host == "::1"
}

pub fn read_gateway_settings() -> GatewaySettings {
    gateway_settings(&load_config())
}

pub fn gateway_settings(config: &Value) -> GatewaySettings {
    let tls_enabled = truthy(lookup(config, &["tls", "enabled"]), true);
    let ipv6_enabled = truthy(lookup(config, &["networking", "ipv6", "enabled"]), false);
    let (internal_host, internal_port) = split_listen(
        lookup(config, &["networking", "listen", "internal"]),
        DEFAULT_INTERNAL_PORT,
    );
    let (external_host, external_port) = split_listen(
        lookup(config, &["networking", "listen", "external"]),
        DEFAULT_EXTERNAL_PORT,
    );

    // In Docker the unauthenticated internal port is only reachable when it
    // is published, so here it is bound to loopback unless an address is given
    let mut internal_hosts = vec![internal_host.unwrap_or_else(|| "127.0.0.1".into())];
    let mut external_hosts = vec![external_host.unwrap_or_else(|| "0.0.0.0".into())];

    if ipv6_enabled {
        let v6 = |first: &str| if is_loopback(first) { "::1" } else { "::" }.to_string();
        internal_hosts.push(v6(&internal_hosts[0]));
        external_hosts.push(v6(&external_hosts[0]));
    }

    let p = paths();
    let cert_dir = env::var("FRIGATE_CERT_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{}/certs", p.data_dir))
        .replace('\\', "/");
    let web_dir = env::var("FRIGATE_WEB_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{}/web/dist", p.install_dir))
        .replace('\\', "/");

    GatewaySettings {
        tls_enabled,
        internal_port,
        external_port,
        listeners: vec![
            Listener {
                port: internal_port,
                hosts: internal_hosts,
                tls: false,
                internal: true,
            },
            Listener {
                port: external_port,
                hosts: external_hosts,
                tls: tls_enabled,
                internal: false,
            },
        ],
        base_path: env::var("FRIGATE_BASE_PATH")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string(),
        web_dir,
        acme_dir: format!("{cert_dir}/www"),
        cert_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(yaml: &str) -> GatewaySettings {
        gateway_settings(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn defaults() {
        let s = settings("{}");
        assert!(s.tls_enabled);
        assert_eq!(s.listeners[0].hosts, ["127.0.0.1"]);
        assert_eq!(s.listeners[0].port, 5000);
        assert_eq!(s.listeners[1].hosts, ["0.0.0.0"]);
        assert_eq!(s.listeners[1].port, 8971);
        assert!(s.listeners[1].tls);
    }

    #[test]
    fn listen_addresses_and_ipv6() {
        let s = settings(
            "tls: {enabled: false}\nnetworking:\n  ipv6: {enabled: true}\n  listen:\n    internal: 192.168.1.10:5005\n    external: 9000\n",
        );
        assert!(!s.tls_enabled);
        assert_eq!(s.listeners[0].hosts, ["192.168.1.10", "::"]);
        assert_eq!(s.listeners[0].port, 5005);
        assert_eq!(s.listeners[1].hosts, ["0.0.0.0", "::"]);
        assert_eq!(s.listeners[1].port, 9000);
        assert_eq!(s.web_ui_url(), "http://localhost:9000");
    }

    #[test]
    fn loopback_ipv6() {
        let s = settings("networking: {ipv6: {enabled: true}}");
        assert_eq!(s.listeners[0].hosts, ["127.0.0.1", "::1"]);
    }
}
