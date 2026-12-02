//! Configuration loading from `.env` and environment variables, plus IP allowlisting.

use std::{
    env, fs,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
};

pub const DEFAULT_PORT: u16 = 39271;

/// Runtime configuration for the APM server.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind: IpAddr,
    pub port: u16,
    pub db_path: PathBuf,
    pub web_ui: bool,
    pub require_tls: bool,
    pub trust_proxy: bool,
    pub allowed_ips: Option<IpAllowlist>,
    pub allowed_hosts: Vec<String>,
    pub allow_agent_list_projects: bool,
    pub mcp_auth: bool,
}

impl AppConfig {
    /// Load configuration from process environment variables.
    /// Call `load_dotenv` first if `.env` support is desired.
    pub fn from_env() -> Result<Self, String> {
        let bind = match env_nonempty("APM_BIND") {
            Some(value) => value
                .parse::<IpAddr>()
                .map_err(|_| format!("invalid APM_BIND address: {value}"))?,
            None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let port = match env_nonempty("APM_PORT") {
            Some(value) => {
                let parsed = value
                    .parse::<u16>()
                    .map_err(|_| format!("invalid APM_PORT value: {value}"))?;
                if parsed == 0 {
                    return Err("APM_PORT must be between 1 and 65535".to_owned());
                }
                parsed
            }
            None => DEFAULT_PORT,
        };
        let db_path = env_nonempty("APM_DB_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./apm.db"));
        let web_ui = env_bool("APM_WEB_UI", false)?;
        let require_tls = env_bool("APM_REQUIRE_TLS", false)?;
        let trust_proxy = env_bool("APM_TRUST_PROXY", false)?;
        let allow_agent_list_projects = env_bool("APM_ALLOW_AGENT_LIST_PROJECTS", true)?;
        let mcp_auth = env_bool("APM_MCP_AUTH", true)?;
        let allowed_ips = match env_nonempty("APM_ALLOWED_IPS") {
            Some(value) => Some(IpAllowlist::parse(&value)?),
            None => None,
        };
        let allowed_hosts = env_nonempty("APM_ALLOWED_HOSTS")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            bind,
            port,
            db_path,
            web_ui,
            require_tls,
            trust_proxy,
            allowed_ips,
            allowed_hosts,
            allow_agent_list_projects,
            mcp_auth,
        })
    }
}

/// Load key-value pairs from a `.env` file without overwriting already-set variables.
pub fn load_dotenv(path: impl AsRef<Path>) -> Result<(), String> {
    let path = path.as_ref();
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    for (key, value) in parse_dotenv(&content) {
        if env::var_os(&key).is_none() {
            env::set_var(key, value);
        }
    }
    Ok(())
}

/// Parse `.env` file contents into `(key, value)` pairs.
pub fn parse_dotenv(content: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let value = parse_dotenv_value(raw_value.trim());
        entries.push((key.to_owned(), value));
    }
    entries
}

fn parse_dotenv_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].to_owned()
    } else {
        // Strip inline comments preceded by whitespace on unquoted values.
        let mut cut = raw.len();
        let bytes = raw.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] == b'#' && i > 0 && bytes[i - 1].is_ascii_whitespace() {
                cut = i;
                break;
            }
        }
        raw[..cut].trim().to_owned()
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_bool(name: &str, default: bool) -> Result<bool, String> {
    match env_nonempty(name) {
        None => Ok(default),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "invalid boolean for {name}: {value} (expected true or false)"
            )),
        },
    }
}

/// Parsed IP/CIDR allowlist supporting IPv4, IPv6, and IPv4-mapped IPv6 addresses.
#[derive(Debug, Clone)]
pub struct IpAllowlist {
    rules: Vec<IpRule>,
}

#[derive(Debug, Clone, Copy)]
enum IpRule {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpAllowlist {
    /// Parse a comma-separated list of IP addresses and CIDR blocks.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut rules = Vec::new();
        for part in spec.split(',') {
            let entry = part.trim();
            if entry.is_empty() {
                continue;
            }
            rules.push(parse_ip_rule(entry)?);
        }
        if rules.is_empty() {
            return Err("APM_ALLOWED_IPS must contain at least one valid IP or CIDR".to_owned());
        }
        Ok(Self { rules })
    }

    /// Check whether the given client IP is permitted by the allowlist.
    pub fn allows(&self, ip: IpAddr) -> bool {
        let normalized = normalize_ip(ip);
        self.rules.iter().any(|rule| match (*rule, normalized) {
            (IpRule::V4 { network, mask }, IpAddr::V4(addr)) => (u32::from(addr) & mask) == network,
            (IpRule::V6 { network, mask }, IpAddr::V6(addr)) => {
                (u128::from(addr) & mask) == network
            }
            _ => false,
        })
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

fn parse_ip_rule(entry: &str) -> Result<IpRule, String> {
    if let Some((addr_str, prefix_str)) = entry.split_once('/') {
        let addr = addr_str
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| format!("invalid IP in APM_ALLOWED_IPS: {entry}"))?;
        let prefix = prefix_str
            .trim()
            .parse::<u32>()
            .map_err(|_| format!("invalid CIDR prefix in APM_ALLOWED_IPS: {entry}"))?;
        match normalize_ip(addr) {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    return Err(format!("IPv4 CIDR prefix out of range: {entry}"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    !0u32 << (32 - prefix)
                };
                Ok(IpRule::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    return Err(format!("IPv6 CIDR prefix out of range: {entry}"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    !0u128 << (128 - prefix)
                };
                Ok(IpRule::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    } else {
        let addr = entry
            .parse::<IpAddr>()
            .map_err(|_| format!("invalid IP in APM_ALLOWED_IPS: {entry}"))?;
        match normalize_ip(addr) {
            IpAddr::V4(v4) => Ok(IpRule::V4 {
                network: u32::from(v4),
                mask: !0u32,
            }),
            IpAddr::V6(v6) => Ok(IpRule::V6 {
                network: u128::from(v6),
                mask: !0u128,
            }),
        }
    }
}

/// Helper for converting an IPv4 address into its IPv4-mapped IPv6 form (for tests).
#[cfg(test)]
fn ipv4_mapped(v4: Ipv4Addr) -> IpAddr {
    IpAddr::V6(std::net::Ipv6Addr::from(v4.to_ipv6_mapped()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_parser_handles_comments_quotes_and_exports() {
        let input = r#"
            # Comment line
            APM_PORT=40000
            export APM_WEB_UI=true
            APM_ALLOWED_IPS="127.0.0.1,192.0.2.0/24"
            APM_DB_PATH='/data/apm.db'
            APM_REQUIRE_TLS=true # inline comment
        "#;
        let parsed = parse_dotenv(input);
        assert_eq!(
            parsed,
            vec![
                ("APM_PORT".to_owned(), "40000".to_owned()),
                ("APM_WEB_UI".to_owned(), "true".to_owned()),
                (
                    "APM_ALLOWED_IPS".to_owned(),
                    "127.0.0.1,192.0.2.0/24".to_owned()
                ),
                ("APM_DB_PATH".to_owned(), "/data/apm.db".to_owned()),
                ("APM_REQUIRE_TLS".to_owned(), "true".to_owned()),
            ]
        );
    }

    #[test]
    fn ip_allowlist_matches_v4_v6_cidr_and_mapped() {
        let list = IpAllowlist::parse("127.0.0.1, 192.0.2.0/24, ::1, 2001:db8:1234::/48").unwrap();
        assert!(list.allows("127.0.0.1".parse().unwrap()));
        assert!(list.allows(ipv4_mapped(Ipv4Addr::LOCALHOST)));
        assert!(list.allows("192.0.2.42".parse().unwrap()));
        assert!(!list.allows("192.0.3.42".parse().unwrap()));
        assert!(list.allows("::1".parse().unwrap()));
        assert!(list.allows("2001:db8:1234::1".parse().unwrap()));
        assert!(!list.allows("2001:db8:1235::1".parse().unwrap()));
    }

    #[test]
    fn ip_allowlist_rejects_invalid_entries() {
        assert!(IpAllowlist::parse("not-an-ip").is_err());
        assert!(IpAllowlist::parse("192.0.2.0/33").is_err());
        assert!(IpAllowlist::parse("::1/129").is_err());
        assert!(IpAllowlist::parse("   ,  ").is_err());
    }
}
