use std::path::{Path, PathBuf};

use clap::Parser;
use serde_json::Value;

use crate::error::{JoplinError, Result};

pub const DEFAULT_PORT: u16 = 41184;
pub const MAX_FALLBACK_PORT: u16 = 41194;

/// Fast, standalone MCP server for Joplin's Data API.
#[derive(Debug, Clone, Parser)]
#[command(name = "joplin-mcp", version, about)]
pub struct Cli {
    /// Joplin Web Clipper API base URL (overrides --host and --port).
    #[arg(long, env = "JOPLIN_URL")]
    pub url: Option<String>,

    /// Joplin Web Clipper host.
    #[arg(long, env = "JOPLIN_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Joplin Web Clipper port (overrides auto-detected api.port).
    #[arg(long, env = "JOPLIN_PORT")]
    pub port: Option<u16>,

    /// Joplin Web Clipper API token (auto-detected from Joplin settings if omitted).
    #[arg(long, env = "JOPLIN_TOKEN")]
    pub token: Option<String>,

    /// Shell command whose stdout provides the Joplin API token (e.g. Keychain lookup).
    #[arg(long, env = "JOPLIN_TOKEN_CMD")]
    pub token_cmd: Option<String>,

    /// Enable destructive delete tools (`delete_note`, `delete_notebook`, `delete_tag`).
    #[arg(long, env = "JOPLIN_ALLOW_DELETE", default_value_t = false)]
    pub allow_delete: bool,

    /// Request timeout in seconds.
    #[arg(long, env = "JOPLIN_TIMEOUT", default_value_t = 30)]
    pub timeout: u64,
}

/// A discovered local Joplin profile (Desktop or CLI) and candidate base URLs to probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileCandidate {
    pub label: &'static str,
    pub base_urls: Vec<String>,
    pub checked_target: String,
    pub token: String,
}

impl ProfileCandidate {
    #[must_use]
    pub fn from_ports(
        label: &'static str,
        host: &str,
        settings_port: Option<u16>,
        port_override: Option<u16>,
        token: String,
    ) -> Self {
        let ports = candidate_ports(settings_port, port_override);
        let base_urls = ports
            .iter()
            .map(|port| format!("http://{host}:{port}"))
            .collect();
        let checked_target = if let [port] = ports.as_slice() {
            format!("http://{host}:{port}")
        } else if let Some(sp) = settings_port
            && !(DEFAULT_PORT..=MAX_FALLBACK_PORT).contains(&sp)
        {
            format!("http://{host}:{sp}, {DEFAULT_PORT}..={MAX_FALLBACK_PORT}")
        } else {
            format!("http://{host}:{DEFAULT_PORT}..={MAX_FALLBACK_PORT}")
        };

        Self {
            label,
            base_urls,
            checked_target,
            token,
        }
    }
}

/// Build the ordered, deduplicated list of candidate ports to probe.
///
/// When `port_override` is set, only that port is returned. Otherwise,
/// `settings_port` (if present) is tried first, followed by `41184..=41194`.
#[must_use]
pub fn candidate_ports(settings_port: Option<u16>, port_override: Option<u16>) -> Vec<u16> {
    if let Some(port) = port_override {
        return vec![port];
    }

    let mut ports = Vec::with_capacity(usize::from(MAX_FALLBACK_PORT - DEFAULT_PORT) + 2);
    if let Some(port) = settings_port {
        ports.push(port);
    }
    for port in DEFAULT_PORT..=MAX_FALLBACK_PORT {
        if Some(port) != settings_port {
            ports.push(port);
        }
    }
    ports
}

/// Resolved runtime configuration for `JoplinClient`.
#[derive(Debug, Clone)]
pub struct Config {
    pub url_override: Option<String>,
    pub host: String,
    pub port_override: Option<u16>,
    pub base_url: String,
    pub token: Option<String>,
    pub allow_delete: bool,
    pub timeout_secs: u64,
}

impl Config {
    /// Build configuration from CLI flags and environment variables.
    ///
    /// Also checks `JOPLIN_API_TOKEN` as a fallback if `JOPLIN_TOKEN` is unset.
    /// When no token is provided, `JoplinClient` auto-discovers Joplin Desktop
    /// first, then `joplin-cli`.
    ///
    /// # Errors
    ///
    /// Returns [`JoplinError::Config`] if `timeout` is zero.
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        if cli.timeout == 0 {
            return Err(JoplinError::Config(
                "Timeout must be greater than 0 seconds".to_string(),
            ));
        }

        let url_override = cli
            .url
            .as_deref()
            .map(|u| u.trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());

        let base_url = match &url_override {
            Some(url) => url.clone(),
            None => format!("http://{}:{}", cli.host, cli.port.unwrap_or(DEFAULT_PORT)),
        };

        let explicit_token = cli
            .token
            .clone()
            .or_else(|| std::env::var("JOPLIN_API_TOKEN").ok())
            .filter(|t| !t.trim().is_empty());

        let token = match explicit_token {
            Some(tok) => Some(tok),
            None => match cli
                .token_cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(cmd) => Some(run_token_cmd(cmd)?),
                None => None,
            },
        };

        Ok(Self {
            url_override,
            host: cli.host.clone(),
            port_override: cli.port,
            base_url,
            token,
            allow_delete: cli.allow_delete,
            timeout_secs: cli.timeout,
        })
    }

    /// Return whether an explicit URL or port was configured.
    #[must_use]
    pub fn has_pinned_endpoint(&self) -> bool {
        self.url_override.is_some() || self.port_override.is_some()
    }

    /// Build a candidate probing `41184..=41194` for an explicitly configured token.
    #[must_use]
    pub fn configured_candidate(&self, token: String) -> ProfileCandidate {
        ProfileCandidate::from_ports("configured", &self.host, None, self.port_override, token)
    }

    /// Discover local Joplin profiles in priority order: Joplin Desktop first, then `joplin-cli`.
    #[must_use]
    pub fn discover_profiles(&self) -> Vec<ProfileCandidate> {
        let mut out = Vec::new();
        for (label, path) in candidate_settings_paths() {
            if let Some(candidate) = self.read_profile_file(label, &path) {
                out.push(candidate);
            }
        }
        out
    }

    fn read_profile_file(&self, label: &'static str, path: &Path) -> Option<ProfileCandidate> {
        let content = std::fs::read_to_string(path).ok()?;
        let json: Value = serde_json::from_str(&content).ok()?;
        parse_profile_json(
            label,
            &json,
            self.url_override.as_deref(),
            &self.host,
            self.port_override,
        )
    }
}

fn parse_profile_json(
    label: &'static str,
    json: &Value,
    url_override: Option<&str>,
    host: &str,
    port_override: Option<u16>,
) -> Option<ProfileCandidate> {
    let token = json
        .get("api.token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    if let Some(url) = url_override {
        return Some(ProfileCandidate {
            label,
            base_urls: vec![url.to_string()],
            checked_target: url.to_string(),
            token,
        });
    }

    let settings_port = json
        .get("api.port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok());

    Some(ProfileCandidate::from_ports(
        label,
        host,
        settings_port,
        port_override,
        token,
    ))
}

fn candidate_settings_paths() -> Vec<(&'static str, PathBuf)> {
    let mut paths = Vec::new();

    if let Some(home) = home_dir() {
        // Joplin Desktop first (faster sync via webclipper)
        paths.push((
            "joplin-desktop",
            home.join(".config/joplin-desktop/settings.json"),
        ));
        paths.push((
            "joplin-desktop",
            home.join("Library/Application Support/joplin-desktop/settings.json"),
        ));
        if let Some(appdata) = std::env::var_os("APPDATA") {
            paths.push((
                "joplin-desktop",
                PathBuf::from(appdata).join("Joplin/settings.json"),
            ));
        }

        // Joplin CLI fallback
        paths.push(("joplin-cli", home.join(".config/joplin/settings.json")));
    }

    paths
}

fn run_token_cmd(cmd: &str) -> Result<String> {
    let output = if cfg!(target_os = "windows") {
        std::process::Command::new("cmd").args(["/C", cmd]).output()
    } else {
        std::process::Command::new("sh").args(["-c", cmd]).output()
    }
    .map_err(|e| JoplinError::Config(format!("Failed to execute --token-cmd: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(JoplinError::Config(format!(
            "--token-cmd exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if token.is_empty() {
        return Err(JoplinError::Config(
            "--token-cmd produced empty output".to_string(),
        ));
    }

    Ok(token)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_builds_default_base_url() {
        let cli = Cli {
            url: None,
            host: "127.0.0.1".to_string(),
            port: None,
            token: Some("secret".to_string()),
            token_cmd: None,
            allow_delete: false,
            timeout: 30,
        };
        let cfg = Config::from_cli(&cli);
        assert!(cfg.is_ok());
        if let Ok(cfg) = cfg {
            assert_eq!(cfg.base_url, "http://127.0.0.1:41184");
            assert_eq!(cfg.token.as_deref(), Some("secret"));
            assert!(!cfg.allow_delete);
        }
    }

    #[test]
    fn config_trims_trailing_slash_on_url() {
        let cli = Cli {
            url: Some("http://localhost:41184/".to_string()),
            host: "127.0.0.1".to_string(),
            port: None,
            token: None,
            token_cmd: None,
            allow_delete: true,
            timeout: 15,
        };
        let cfg = Config::from_cli(&cli);
        assert!(cfg.is_ok());
        if let Ok(cfg) = cfg {
            assert_eq!(cfg.base_url, "http://localhost:41184");
            assert!(cfg.allow_delete);
        }
    }

    #[test]
    fn config_rejects_zero_timeout() {
        let cli = Cli {
            url: None,
            host: "127.0.0.1".to_string(),
            port: None,
            token: None,
            token_cmd: None,
            allow_delete: false,
            timeout: 0,
        };
        assert!(Config::from_cli(&cli).is_err());
    }

    #[test]
    fn token_cmd_reads_stdout() {
        let cli = Cli {
            url: None,
            host: "127.0.0.1".to_string(),
            port: None,
            token: None,
            token_cmd: Some("echo my-secret-token".to_string()),
            allow_delete: false,
            timeout: 30,
        };
        let cfg = Config::from_cli(&cli);
        assert!(cfg.is_ok());
        if let Ok(cfg) = cfg {
            assert_eq!(cfg.token.as_deref(), Some("my-secret-token"));
        }
    }

    #[test]
    fn parses_profile_json_with_custom_port_and_fallbacks() {
        let json = serde_json::json!({
            "api.token": "tok123",
            "api.port": 41185
        });
        let parsed = parse_profile_json("joplin-cli", &json, None, "127.0.0.1", None);
        let expected_urls: Vec<String> = [
            41185_u16, 41184, 41186, 41187, 41188, 41189, 41190, 41191, 41192, 41193, 41194,
        ]
        .into_iter()
        .map(|p| format!("http://127.0.0.1:{p}"))
        .collect();
        assert_eq!(
            parsed,
            Some(ProfileCandidate {
                label: "joplin-cli",
                base_urls: expected_urls,
                checked_target: "http://127.0.0.1:41184..=41194".to_string(),
                token: "tok123".to_string(),
            })
        );
    }

    #[test]
    fn port_override_pins_single_port() {
        let json = serde_json::json!({
            "api.token": "tok123",
            "api.port": 41185
        });
        let parsed = parse_profile_json("joplin-desktop", &json, None, "127.0.0.1", Some(41190));
        assert_eq!(
            parsed,
            Some(ProfileCandidate {
                label: "joplin-desktop",
                base_urls: vec!["http://127.0.0.1:41190".to_string()],
                checked_target: "http://127.0.0.1:41190".to_string(),
                token: "tok123".to_string(),
            })
        );
    }

    #[test]
    fn url_override_pins_single_url() {
        let json = serde_json::json!({
            "api.token": "tok123",
            "api.port": 41185
        });
        let parsed = parse_profile_json(
            "joplin-desktop",
            &json,
            Some("http://localhost:49999"),
            "127.0.0.1",
            None,
        );
        assert_eq!(
            parsed,
            Some(ProfileCandidate {
                label: "joplin-desktop",
                base_urls: vec!["http://localhost:49999".to_string()],
                checked_target: "http://localhost:49999".to_string(),
                token: "tok123".to_string(),
            })
        );
    }

    #[test]
    fn candidate_ports_handles_out_of_range_settings_port() {
        let ports = candidate_ports(Some(42000), None);
        assert_eq!(
            ports,
            vec![
                42000, 41184, 41185, 41186, 41187, 41188, 41189, 41190, 41191, 41192, 41193, 41194,
            ]
        );
        let candidate = ProfileCandidate::from_ports(
            "joplin-desktop",
            "127.0.0.1",
            Some(42000),
            None,
            "t".into(),
        );
        assert_eq!(
            candidate.checked_target,
            "http://127.0.0.1:42000, 41184..=41194"
        );
    }

    #[test]
    fn candidate_paths_put_desktop_before_cli() {
        let paths = candidate_settings_paths();
        let desktop_idx = paths.iter().position(|(l, _)| *l == "joplin-desktop");
        let cli_idx = paths.iter().position(|(l, _)| *l == "joplin-cli");
        assert!(desktop_idx.is_some());
        assert!(cli_idx.is_some());
        assert!(desktop_idx < cli_idx);
    }
}
