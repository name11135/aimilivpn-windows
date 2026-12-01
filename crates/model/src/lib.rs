use serde::{Deserialize, Serialize};

pub const MANAGEMENT_PORT: u16 = 8686;
pub const PROXY_PORT: u16 = 7928;
pub const SUBSCRIPTION_PORT: u16 = 7929;
pub const UPSTREAM: &str = "127.0.0.1:17890";
pub const CHECK_INTERVAL: u64 = 600;
pub const CANDIDATE: &str = "broadband-candidate";
pub const RESPONSIVE: &str = "openvpn-responsive";
pub const NEVER: &str = "0001-01-01T00:00:00Z";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Node {
    pub id: String,
    pub country: String,
    pub code: String,
    pub ip: String,
    pub port: u16,
    pub protocol: String,
    pub isp: String,
    pub classification: String,
    pub status: String,
    pub latency: u64,
    pub favorite: bool,
    pub checked_at: String,
    pub vpn_checked_at: String,
    pub vpn_status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub vpn_error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verified_exit: String,
    pub last_seen: String,
    pub retry_after: String,
    pub failures: u32,
}

impl Node {
    pub fn candidate(&self) -> bool {
        self.classification == CANDIDATE
    }

    pub fn selectable(&self) -> bool {
        self.candidate() && self.protocol == "tcp"
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub management_port: u16,
    pub proxy_port: u16,
    pub subscription_port: u16,
    pub auto_switch: bool,
    pub check_timeout_ms: u64,
    pub routing_mode: String,
    pub force_country: String,
    pub fixed_node_id: String,
    #[serde(deserialize_with = "vec_or_null")]
    pub selected_node_ids: Vec<String>,
    #[serde(deserialize_with = "vec_or_null")]
    pub discovery_countries: Vec<String>,
    pub refresh_minutes: u64,
    pub health_seconds: u64,
    pub failure_threshold: u32,
    pub tunnel_proxy: String,
}

fn vec_or_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(Option::<Vec<String>>::deserialize(d)?.unwrap_or_default())
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            management_port: MANAGEMENT_PORT,
            proxy_port: PROXY_PORT,
            subscription_port: SUBSCRIPTION_PORT,
            auto_switch: true,
            check_timeout_ms: 2500,
            routing_mode: "auto".into(),
            force_country: String::new(),
            fixed_node_id: String::new(),
            selected_node_ids: Vec::new(),
            discovery_countries: Vec::new(),
            refresh_minutes: 60,
            health_seconds: 15,
            failure_threshold: 2,
            tunnel_proxy: UPSTREAM.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Verification {
    pub running: bool,
    pub total: usize,
    pub done: usize,
    pub passed: usize,
    pub current: String,
    pub cancelled: bool,
    pub started: String,
    pub finished: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Status {
    pub status: String,
    pub message: String,
    pub ready: bool,
    pub active: String,
    #[serde(rename = "exitIP")]
    pub exit_ip: String,
    pub interface_index: u32,
    pub nodes: usize,
    pub candidates: usize,
    pub reachable: usize,
    pub favorites: usize,
    pub refreshing: bool,
    pub checking: bool,
    pub updated: String,
    pub revision: u64,
    pub frame: u64,
    pub settings: Settings,
    pub last_checked: String,
    pub check_done: usize,
    pub check_total: usize,
    pub status_interval_seconds: u64,
    pub verification: Verification,
    pub username: String,
    pub administrator: bool,
    pub openvpn: bool,
    pub wintun: bool,
    pub proxy: String,
    pub management: String,
    pub subscription: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NodeUpdates {
    pub nodes: Vec<Node>,
    pub revision: u64,
    pub partial: bool,
}
