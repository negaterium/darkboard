//! Platform-neutral Home Lab inventory and probe result contract.
//!
//! Network probing is intentionally a later worker phase. This module keeps
//! configuration, bounded results, and explicit reachability states independent
//! from any HTTP/TCP implementation.

use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const MAX_SERVICES: usize = 24;
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

fn valid_authority(authority: &str, port_required: bool) -> bool {
    if authority.is_empty() || authority.contains('@') || authority.chars().any(char::is_whitespace) {
        return false;
    }

    let (host, port, is_ipv6) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        let port = if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        };
        (host, port, true)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return false;
        }
        (host, Some(port), false)
    } else {
        (authority, None, false)
    };

    let valid_host = is_ipv6
        || (!host.is_empty()
            && host.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
            })
            && !host.starts_with('.')
            && !host.ends_with('.')
            && !host.contains(".."));
    let valid_port = port.is_none_or(|port| {
        port.parse::<u16>().is_ok_and(|port| port != 0)
    });
    valid_host && valid_port && (!port_required || port.is_some())
}

fn valid_http_target(value: &str) -> bool {
    let Some((scheme, remainder)) = value.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    valid_authority(&remainder[..authority_end], false)
}

fn valid_tcp_target(value: &str) -> bool {
    value
        .strip_prefix("tcp://")
        .is_some_and(|authority| valid_authority(authority, true))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeKind {
    #[default]
    Http,
    Tcp,
    Ollama,
    Manual,
}

impl ProbeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Tcp => "TCP",
            Self::Ollama => "Ollama",
            Self::Manual => "INTERNAL",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "tcp" => Self::Tcp,
            "ollama" => Self::Ollama,
            "manual" | "internal" => Self::Manual,
            _ => Self::Http,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LabServiceFilter {
    #[default]
    All,
    NeedsAttention,
    InternalOnly,
}

impl LabServiceFilter {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "attention" => Self::NeedsAttention,
            "internal" => Self::InternalOnly,
            _ => Self::All,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LabService {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
    pub description: String,
    pub ports: String,
    pub url: String,
    pub health_url: String,
    pub kind: ProbeKind,
    #[serde(default)]
    pub inventory_status: String,
}

impl LabService {
    pub fn new(id: impl Into<String>, name: impl Into<String>, url: impl Into<String>) -> Self {
        let url = url.into();
        Self {
            id: id.into(),
            name: name.into(),
            category: String::new(),
            description: String::new(),
            ports: String::new(),
            health_url: url.clone(),
            url,
            kind: ProbeKind::Http,
            inventory_status: String::new(),
        }
    }

    pub fn target(&self) -> &str {
        if self.health_url.trim().is_empty() {
            &self.url
        } else {
            &self.health_url
        }
    }
}

fn normalize_service_fields(service: &mut LabService) {
    service.id = service.id.trim().to_string();
    service.name = service.name.trim().to_string();
    service.category = service.category.trim().to_string();
    service.description = service.description.trim().to_string();
    service.ports = service.ports.trim().to_string();
    service.url = service.url.trim().to_string();
    service.health_url = service.health_url.trim().to_string();
    service.inventory_status = service.inventory_status.trim().to_string();
}

fn validate_service(service: &LabService) -> Result<(), String> {
    if service.id.is_empty() {
        return Err("A service ID is required.".into());
    }
    if service.name.is_empty() {
        return Err("Enter a service name.".into());
    }
    if !service.url.is_empty()
        && !valid_http_target(&service.url)
        && !(service.kind == ProbeKind::Tcp && valid_tcp_target(&service.url))
    {
        return Err("Service URL must be HTTP/HTTPS, or a TCP endpoint for TCP probes.".into());
    }
    match service.kind {
        ProbeKind::Http | ProbeKind::Ollama if !valid_http_target(service.target()) => {
            return Err("Enter a valid HTTP or HTTPS health URL with a host.".into());
        }
        ProbeKind::Tcp if !valid_tcp_target(service.target()) => {
            return Err("Enter a TCP endpoint as tcp://host:port.".into());
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct LabConfig {
    pub schema_version: u32,
    pub title: String,
    pub subtitle: String,
    pub interval_ms: u64,
    pub services: Vec<LabService>,
}

#[derive(Deserialize)]
struct BundledLabConfig {
    schema_version: Option<u32>,
    title: Option<String>,
    subtitle: Option<String>,
    interval_ms: Option<u64>,
    services: Option<Vec<LabService>>,
}

impl Default for LabConfig {
    fn default() -> Self {
        const DEFAULT_JSON: &str = include_str!("../docs/migration/home-lab-config.example.json");
        let bundled: BundledLabConfig = serde_json::from_str(DEFAULT_JSON)
            .expect("bundled Home Lab inventory must be valid JSON");
        Self {
            schema_version: bundled.schema_version.unwrap_or(CONFIG_SCHEMA_VERSION),
            title: bundled.title.unwrap_or_else(|| "Home Lab".to_string()),
            subtitle: bundled.subtitle.unwrap_or_default(),
            interval_ms: bundled.interval_ms.unwrap_or(300_000),
            services: bundled.services.unwrap_or_default(),
        }
    }
}
impl LabConfig {
    pub fn upsert_service(&mut self, mut service: LabService) -> Result<(), String> {
        normalize_service_fields(&mut service);
        validate_service(&service)?;

        let existing = self.services.iter().position(|current| current.id == service.id);
        if existing.is_none() && self.services.len() >= MAX_SERVICES {
            return Err(format!("Home Lab supports up to {MAX_SERVICES} services."));
        }
        if self
            .services
            .iter()
            .enumerate()
            .any(|(index, current)| current.id == service.id && Some(index) != existing)
        {
            return Err("That service ID is already in use.".into());
        }

        if let Some(index) = existing {
            self.services[index] = service;
        } else {
            self.services.push(service);
        }
        Ok(())
    }

    pub fn remove_service(&mut self, id: &str) -> bool {
        let original_len = self.services.len();
        self.services.retain(|service| service.id != id);
        self.services.len() != original_len
    }

    fn sanitized(mut self) -> Self {
        self.schema_version = CONFIG_SCHEMA_VERSION;
        self.interval_ms = self.interval_ms.clamp(15_000, 600_000);
        self.services.truncate(MAX_SERVICES);
        self.services.retain(|service| {
            !service.id.trim().is_empty()
                && !service.name.trim().is_empty()
                && (service.kind == ProbeKind::Manual || !service.target().trim().is_empty())
        });
        self
    }

    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    /// Read and validate a portable Home Lab configuration before replacing the local copy.
    pub fn read_import(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path)
            .map_err(|error| format!("Could not read the selected file: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Could not inspect the selected file: {error}"))?;
        if !metadata.is_file() {
            return Err("Select a Home Lab JSON file.".into());
        }
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err("The Home Lab configuration is larger than 256 KiB.".into());
        }

        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|_| "The selected file is not valid UTF-8 JSON text.".to_string())?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err("The Home Lab configuration is larger than 256 KiB.".into());
        }
        Self::parse_import(&text)
    }

    /// Parse a portable Home Lab configuration without silently dropping invalid services.
    pub fn parse_import(text: &str) -> Result<Self, String> {
        let mut config: Self = serde_json::from_str(text)
            .map_err(|_| "The selected file is not a valid Home Lab JSON configuration.".to_string())?;
        if config.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(format!(
                "Home Lab schema {} is not supported by this version of Darkboard.",
                config.schema_version
            ));
        }
        if config.services.len() > MAX_SERVICES {
            return Err(format!(
                "Home Lab configuration supports up to {MAX_SERVICES} services."
            ));
        }
        let mut ids = std::collections::HashSet::with_capacity(config.services.len());
        for service in &mut config.services {
            normalize_service_fields(service);
            validate_service(service)?;
            if !ids.insert(service.id.clone()) {
                return Err("The Home Lab file contains duplicate service IDs.".into());
            }
        }
        Ok(config.sanitized())
    }

    pub fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Home Lab config path has no parent",
            ));
        };
        std::fs::create_dir_all(parent)?;
        let temporary_path = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let text = serde_json::to_vec_pretty(&self.clone().sanitized())?;
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary_path)?;
            use std::io::Write;
            file.write_all(&text)?;
            file.write_all(b"\n")?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            match std::fs::rename(&temporary_path, path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::remove_file(path)?;
                    std::fs::rename(&temporary_path, path)
                }
                Err(error) => Err(error),
            }
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary_path);
        }
        result
    }
}

pub fn config_path() -> PathBuf {
    crate::settings::settings_path().with_file_name("home-lab.json")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LabStatus {
    Unconfigured,
    Pending,
    Online,
    Degraded,
    Offline,
    Stale,
    Malformed,
}

impl LabStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Pending => "checking",
            Self::Online => "online",
            Self::Degraded => "degraded",
            Self::Offline => "offline",
            Self::Stale => "stale",
            Self::Malformed => "malformed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabServiceSnapshot {
    pub service: LabService,
    pub status: LabStatus,
    pub detail: String,
    pub latency_ms: Option<u64>,
    pub checked_at_ms: Option<u64>,
}

impl LabServiceSnapshot {
    pub fn row_label(&self) -> String {
        let latency = self
            .latency_ms
            .map_or_else(|| "—".to_string(), |value| format!("{value} ms"));
        format!(
            "{} · {} · {} · {}",
            self.service.name,
            self.status.label(),
            self.detail,
            latency
        )
    }
}

pub fn service_matches_filter(
    service: &LabService,
    result: Option<&LabServiceSnapshot>,
    filter: LabServiceFilter,
    query: &str,
) -> bool {
    let internal = service.kind == ProbeKind::Manual;
    let matches_filter = match filter {
        LabServiceFilter::All => true,
        LabServiceFilter::NeedsAttention => {
            !internal && result.is_none_or(|snapshot| snapshot.status != LabStatus::Online)
        }
        LabServiceFilter::InternalOnly => internal,
    };
    if !matches_filter {
        return false;
    }

    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let status = result.map_or("not checked", |snapshot| snapshot.status.label());
    let detail = result.map_or("", |snapshot| snapshot.detail.as_str());
    let searchable = format!(
        "{} {} {} {} {} {} {} {} {}",
        service.name,
        service.category,
        service.description,
        service.ports,
        service.url,
        service.target(),
        service.kind.label(),
        service.inventory_status,
        format!("{status} {detail}")
    )
    .to_lowercase();
    searchable.contains(&query)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabSnapshot {
    pub status: LabStatus,
    pub summary: String,
    pub checked_at: String,
    pub rows: Vec<String>,
    pub services: Vec<LabServiceSnapshot>,
}

impl LabSnapshot {
    pub fn unconfigured() -> Self {
        Self {
            status: LabStatus::Unconfigured,
            summary: "No services configured".to_string(),
            checked_at: "Add services to the independent Home Lab configuration".to_string(),
            rows: vec!["No Home Lab services configured".to_string()],
            services: Vec::new(),
        }
    }

    pub fn pending(services: &[LabService]) -> Self {
        let endpoint_count = services
            .iter()
            .filter(|service| service.kind != ProbeKind::Manual)
            .count();
        let internal_count = services.len().saturating_sub(endpoint_count);
        let rows = services
            .iter()
            .map(|service| {
                if service.kind == ProbeKind::Manual {
                    format!("{} · internal-only · no remote probe", service.name)
                } else {
                    format!(
                        "{} · checking · {} endpoint",
                        service.name,
                        service.kind.label()
                    )
                }
            })
            .collect();
        Self {
            status: LabStatus::Pending,
            summary: format!(
                "Checking {endpoint_count} endpoints · {internal_count} internal-only"
            ),
            checked_at: "Checks run in the background · no UI-thread network work".to_string(),
            rows,
            services: Vec::new(),
        }
    }

    pub fn from_results(results: Vec<LabServiceSnapshot>, checked_at: impl Into<String>) -> Self {
        let checked = results
            .iter()
            .filter(|result| {
                result.service.kind != ProbeKind::Manual
                    && !matches!(result.status, LabStatus::Unconfigured | LabStatus::Pending)
            })
            .count();
        let online = results
            .iter()
            .filter(|result| matches!(result.status, LabStatus::Online))
            .count();
        let total = results.len();
        let internal = results
            .iter()
            .filter(|result| result.service.kind == ProbeKind::Manual)
            .count();
        let endpoints = total.saturating_sub(internal);
        let pending = results.iter().any(|result| {
            result.service.kind != ProbeKind::Manual && result.status == LabStatus::Pending
        });
        let all_stale = checked > 0
            && results
                .iter()
                .filter(|result| {
                    result.service.kind != ProbeKind::Manual
                        && !matches!(result.status, LabStatus::Unconfigured | LabStatus::Pending)
                })
                .all(|result| matches!(result.status, LabStatus::Stale));
        let status = if endpoints == 0 {
            LabStatus::Unconfigured
        } else if pending || checked == 0 {
            LabStatus::Pending
        } else if all_stale {
            LabStatus::Stale
        } else if online == checked {
            LabStatus::Online
        } else if online == 0 {
            LabStatus::Offline
        } else {
            LabStatus::Degraded
        };
        let rows = results.iter().map(LabServiceSnapshot::row_label).collect();
        Self {
            status,
            summary: format!("{online}/{endpoints} endpoints reachable · {internal} internal-only"),
            checked_at: checked_at.into(),
            rows,
            services: results,
        }
    }

    pub fn merge_update(
        previous: Option<&Self>,
        update: Self,
        configured_services: &[LabService],
    ) -> Self {
        if configured_services.is_empty() {
            return Self::unconfigured();
        }
        let services = configured_services
            .iter()
            .map(|configured| {
                update
                    .services
                    .iter()
                    .find(|result| result.service.id == configured.id)
                    .or_else(|| {
                        previous.and_then(|snapshot| {
                            snapshot
                                .services
                                .iter()
                                .find(|result| result.service.id == configured.id)
                        })
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        let internal = configured.kind == ProbeKind::Manual;
                        LabServiceSnapshot {
                            service: configured.clone(),
                            status: if internal {
                                LabStatus::Unconfigured
                            } else {
                                LabStatus::Pending
                            },
                            detail: if internal {
                                "Internal-only · no remote probe".to_string()
                            } else {
                                "Not checked yet".to_string()
                            },
                            latency_ms: None,
                            checked_at_ms: None,
                        }
                    })
            })
            .collect();
        Self::from_results(services, update.checked_at)
    }

    pub fn stale_if_older(&self, now_ms: u64, max_age_ms: u64) -> Self {
        let mut changed = false;
        let services = self
            .services
            .iter()
            .cloned()
            .map(|mut service| {
                let expired = service
                    .checked_at_ms
                    .is_some_and(|checked_at| now_ms.saturating_sub(checked_at) > max_age_ms);
                if expired && !matches!(service.status, LabStatus::Stale) {
                    service.status = LabStatus::Stale;
                    service.detail = format!("stale · {}", service.detail);
                    changed = true;
                }
                service
            })
            .collect::<Vec<_>>();
        if changed {
            let mut snapshot = Self::from_results(services, self.checked_at.clone());
            snapshot.checked_at = "Last endpoint check is stale".to_string();
            snapshot
        } else {
            self.clone()
        }
    }

    pub fn status_label(&self) -> String {
        format!("Home Lab · {}", self.status.label())
    }
}

#[cfg(test)]
mod tests {
    use super::{LabConfig, LabService, LabServiceSnapshot, LabSnapshot, LabStatus, ProbeKind};

    #[test]
    fn bundled_inventory_is_safe_and_uses_a_conservative_cadence() {
        let config = LabConfig::default();
        assert_eq!(config.interval_ms, 300_000);
        assert!(config.services.is_empty());
    }

    #[test]
    fn internal_only_services_do_not_reduce_the_endpoint_reachability_ratio() {
        let mut manual = LabService::new("internal", "Internal", "");
        manual.kind = ProbeKind::Manual;
        let endpoint = LabService::new("endpoint", "Endpoint", "http://localhost/");
        let snapshot = LabSnapshot::from_results(
            vec![
                LabServiceSnapshot {
                    service: endpoint,
                    status: LabStatus::Online,
                    detail: "HTTP 200".to_string(),
                    latency_ms: Some(3),
                    checked_at_ms: Some(10),
                },
                LabServiceSnapshot {
                    service: manual,
                    status: LabStatus::Unconfigured,
                    detail: "internal-only".to_string(),
                    latency_ms: None,
                    checked_at_ms: None,
                },
            ],
            "now",
        );
        assert_eq!(snapshot.status, LabStatus::Online);
        assert_eq!(
            snapshot.summary,
            "1/1 endpoints reachable · 1 internal-only"
        );
    }

    #[test]
    fn unconfigured_state_is_explicit() {
        let snapshot = LabSnapshot::unconfigured();
        assert_eq!(snapshot.status, LabStatus::Unconfigured);
        assert_eq!(snapshot.rows, vec!["No Home Lab services configured"]);
    }

    #[test]
    fn result_summary_distinguishes_online_degraded_and_offline() {
        let mut first = LabService::new("one", "One", "http://one/");
        first.kind = ProbeKind::Http;
        let second = LabService::new("two", "Two", "tcp://two:22");
        let make = |service: LabService, status: LabStatus| LabServiceSnapshot {
            service,
            status,
            detail: "reachable".to_string(),
            latency_ms: Some(4),
            checked_at_ms: Some(1),
        };
        assert_eq!(
            LabSnapshot::from_results(vec![make(first.clone(), LabStatus::Online)], "now").status,
            LabStatus::Online
        );
        assert_eq!(
            LabSnapshot::from_results(
                vec![
                    make(first, LabStatus::Online),
                    make(second.clone(), LabStatus::Offline),
                ],
                "now"
            )
            .status,
            LabStatus::Degraded
        );
        assert_eq!(
            LabSnapshot::from_results(vec![make(second, LabStatus::Offline)], "now").status,
            LabStatus::Offline
        );
    }

    #[test]
    fn stale_results_are_explicit_without_becoming_offline() {
        let service = LabService::new("one", "One", "http://one/");
        let snapshot = LabSnapshot::from_results(
            vec![LabServiceSnapshot {
                service,
                status: LabStatus::Online,
                detail: "HTTP 200 · reachable".to_string(),
                latency_ms: Some(3),
                checked_at_ms: Some(1_000),
            }],
            "Updated at 1000 ms",
        );
        let stale = snapshot.stale_if_older(2_001, 1_000);
        assert_eq!(stale.status, LabStatus::Stale);
        assert!(stale.rows[0].contains("stale"));
    }

    #[test]
    fn service_filters_find_attention_internal_and_search_matches() {
        use super::{LabServiceFilter, service_matches_filter};

        let online = LabService::new("online", "Home Assistant", "http://home.test/");
        let mut offline = LabService::new("offline", "Vaultwarden", "http://vault.test:7777/");
        offline.category = "Security".to_string();
        offline.ports = "7777 → 80".to_string();
        let manual = LabService {
            id: "internal".to_string(),
            name: "Docker network service".to_string(),
            category: "Infrastructure".to_string(),
            description: String::new(),
            ports: "internal".to_string(),
            url: String::new(),
            health_url: String::new(),
            kind: ProbeKind::Manual,
            inventory_status: String::new(),
        };
        let result = LabServiceSnapshot {
            service: offline.clone(),
            status: LabStatus::Offline,
            detail: "connection timed out".to_string(),
            latency_ms: Some(1_500),
            checked_at_ms: Some(1),
        };
        let online_result = LabServiceSnapshot {
            service: online.clone(),
            status: LabStatus::Online,
            detail: "HTTP 200".to_string(),
            latency_ms: Some(2),
            checked_at_ms: Some(1),
        };

        assert!(service_matches_filter(
            &offline,
            Some(&result),
            LabServiceFilter::NeedsAttention,
            ""
        ));
        assert!(!service_matches_filter(
            &online,
            Some(&online_result),
            LabServiceFilter::NeedsAttention,
            ""
        ));
        assert!(service_matches_filter(
            &manual,
            None,
            LabServiceFilter::InternalOnly,
            "docker network"
        ));
        assert!(service_matches_filter(
            &offline,
            Some(&result),
            LabServiceFilter::All,
            "7777"
        ));
        assert!(!service_matches_filter(
            &offline,
            Some(&result),
            LabServiceFilter::InternalOnly,
            "vaultwarden"
        ));
    }

    #[test]
    fn partial_service_update_preserves_other_results_and_marks_unchecked() {
        let one = LabService::new("one", "One", "http://one/");
        let two = LabService::new("two", "Two", "http://two/");
        let manual = LabService {
            id: "internal".to_string(),
            name: "Internal".to_string(),
            category: String::new(),
            description: String::new(),
            ports: String::new(),
            url: String::new(),
            health_url: String::new(),
            kind: ProbeKind::Manual,
            inventory_status: String::new(),
        };
        let previous = LabSnapshot::from_results(
            vec![
                LabServiceSnapshot {
                    service: one.clone(),
                    status: LabStatus::Online,
                    detail: "HTTP 200".to_string(),
                    latency_ms: Some(4),
                    checked_at_ms: Some(10),
                },
                LabServiceSnapshot {
                    service: two.clone(),
                    status: LabStatus::Offline,
                    detail: "timeout".to_string(),
                    latency_ms: Some(1_500),
                    checked_at_ms: Some(10),
                },
                LabServiceSnapshot {
                    service: manual.clone(),
                    status: LabStatus::Unconfigured,
                    detail: "manual".to_string(),
                    latency_ms: None,
                    checked_at_ms: None,
                },
            ],
            "previous check",
        );
        let update = LabSnapshot::from_results(
            vec![LabServiceSnapshot {
                service: two.clone(),
                status: LabStatus::Online,
                detail: "HTTP 200".to_string(),
                latency_ms: Some(7),
                checked_at_ms: Some(20),
            }],
            "selected service checked",
        );

        let merged = LabSnapshot::merge_update(
            Some(&previous),
            update,
            &[one, two, manual],
        );
        assert_eq!(merged.status, LabStatus::Online);
        assert_eq!(merged.services.len(), 3);
        assert_eq!(merged.services[0].status, LabStatus::Online);
        assert_eq!(merged.services[1].status, LabStatus::Online);
        assert_eq!(merged.services[1].checked_at_ms, Some(20));
        assert!(merged.summary.starts_with("2/2 endpoints reachable"));
    }

    #[test]
    fn probe_kind_parse_is_safe() {
        assert_eq!(ProbeKind::parse("ollama"), ProbeKind::Ollama);
        assert_eq!(ProbeKind::parse("tcp"), ProbeKind::Tcp);
        assert_eq!(ProbeKind::parse("unknown"), ProbeKind::Http);
    }

    #[test]
    fn config_round_trip_sanitizes_bounds_and_is_atomic() {
        let root = std::env::temp_dir().join(format!("darkboard-lab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("home-lab.json");
        let mut config = super::LabConfig {
            interval_ms: 1,
            ..Default::default()
        };
        config.services.clear();
        config
            .services
            .push(LabService::new("one", "One", "http://one/"));
        config.save_atomic(&path).unwrap();
        let loaded = super::LabConfig::load_from(&path);
        assert_eq!(loaded.interval_ms, 15_000);
        assert_eq!(loaded.services.len(), 1);
        assert_eq!(loaded.services[0].target(), "http://one/");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
