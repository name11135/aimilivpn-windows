use crate::storage::Paths;
use aimili_model::{
    MANAGEMENT_PORT, NEVER, Node, NodeUpdates, PROXY_PORT, RESPONSIVE, SUBSCRIPTION_PORT, Settings,
    UPSTREAM,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::Mutex;

const ARCHIVE: &str = "data/nodes-cache.json";
const BACKUP: &str = "data/nodes-cache.json.bak";
const HISTORY_LIMIT: usize = 16_384;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredNode {
    #[serde(flatten)]
    pub view: Node,
    pub config: Arc<str>,
}

#[derive(Default)]
pub struct Catalog {
    pub entries: HashMap<String, StoredNode>,
    pub revision: u64,
    pub candidates: usize,
    pub reachable: usize,
    floor: u64,
    changes: BTreeMap<u64, String>,
}

impl Catalog {
    pub fn restore(paths: &Paths, favorites: &HashSet<String>) -> Result<Self> {
        // A new process must never reuse the revision from another process.
        // Reserve room for local increments while staying exact in browsers.
        let epoch = (Utc::now().timestamp_millis() as u64) << 10;
        let entries: HashMap<_, _> = read_archive(paths)?
            .0
            .into_iter()
            .map(|mut n| {
                n.view.favorite = favorites.contains(&n.view.id);
                (n.view.id.clone(), n)
            })
            .collect();
        let candidates = entries.values().filter(|n| n.view.candidate()).count();
        let reachable = entries
            .values()
            .filter(|n| n.view.candidate() && n.view.status == RESPONSIVE)
            .count();
        let catalog = Self {
            entries,
            revision: epoch,
            candidates,
            reachable,
            floor: epoch,
            changes: BTreeMap::new(),
        };
        Ok(catalog)
    }

    pub fn put(&mut self, mut n: StoredNode) {
        let id = n.view.id.clone();
        let mut changed = true;
        if let Some(old) = self.entries.get(&id) {
            preserve_results(&mut n.view, &old.view);
            n.view.favorite = old.view.favorite;
            changed = n.view != old.view;
            self.candidates -= usize::from(old.view.candidate());
            self.reachable -= usize::from(old.view.candidate() && old.view.status == RESPONSIVE);
        }
        self.candidates += usize::from(n.view.candidate());
        self.reachable += usize::from(n.view.candidate() && n.view.status == RESPONSIVE);
        self.entries.insert(id.clone(), n);
        if changed {
            self.mark(&id);
        }
    }

    fn mark(&mut self, id: &str) {
        self.revision += 1;
        self.changes.insert(self.revision, id.to_owned());
        if self.changes.len() > HISTORY_LIMIT
            && let Some((old, _)) = self.changes.pop_first()
        {
            self.floor = old;
        }
    }

    pub fn check(&mut self, id: &str, status: &str, latency: u64) {
        let Some(n) = self.entries.get_mut(id) else {
            return;
        };
        self.reachable -= usize::from(n.view.candidate() && n.view.status == RESPONSIVE);
        n.view.checked_at = now();
        n.view.status = status.to_owned();
        n.view.latency = latency;
        self.reachable += usize::from(n.view.candidate() && n.view.status == RESPONSIVE);
        self.mark(id);
    }

    pub fn vpn_result(&mut self, id: &str, result: Result<&str, &str>) {
        let Some(n) = self.entries.get_mut(id) else {
            return;
        };
        n.view.vpn_checked_at = now();
        match result {
            Ok(exit) => {
                n.view.vpn_status = "passed".into();
                n.view.verified_exit = exit.into();
                n.view.vpn_error.clear();
                n.view.failures = 0;
                n.view.retry_after = NEVER.into();
            }
            Err(error) => {
                n.view.vpn_status = "failed".into();
                n.view.verified_exit.clear();
                n.view.vpn_error = error.into();
                n.view.failures = n.view.failures.saturating_add(1);
                let delay = chrono::Duration::seconds(i64::from(n.view.failures.min(8)) * 15);
                n.view.retry_after = format_time(Utc::now() + delay);
            }
        }
        self.mark(id);
    }

    pub fn favorite(&mut self, id: &str, value: bool) {
        if let Some(n) = self.entries.get_mut(id)
            && n.view.favorite != value
        {
            n.view.favorite = value;
            self.mark(id);
        }
    }

    pub fn updates(&self, since: Option<u64>) -> NodeUpdates {
        let since = since.filter(|r| (self.floor..=self.revision).contains(r));
        let mut nodes: Vec<_> = match since {
            Some(r) => self
                .changes
                .range((r + 1)..)
                .map(|(_, id)| id)
                .collect::<HashSet<_>>()
                .into_iter()
                .filter_map(|id| self.entries.get(id))
                .map(|n| n.view.clone())
                .collect(),
            None => self.entries.values().map(|n| n.view.clone()).collect(),
        };
        nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        NodeUpdates {
            nodes,
            revision: self.revision,
            partial: since.is_some(),
        }
    }

    pub fn selected(&self, ids: &[String]) -> Result<Vec<StoredNode>> {
        let mut result = Vec::new();
        if ids.is_empty() {
            result.extend(
                self.entries
                    .values()
                    .filter(|n| n.view.selectable())
                    .cloned(),
            );
        } else {
            let mut seen = HashSet::new();
            for id in ids {
                if !seen.insert(id) {
                    continue;
                }
                let n = self
                    .entries
                    .get(id)
                    .filter(|n| n.view.candidate())
                    .context("部分所选节点已移除或不是宽带候选，请更新列表")?;
                if n.view.selectable() {
                    result.push(n.clone());
                }
            }
        }
        ensure!(!result.is_empty(), "所选范围里没有可检查的 TCP 宽带候选");
        result.sort_unstable_by(|a, b| a.view.id.cmp(&b.view.id));
        Ok(result)
    }

    pub fn pool(&self, settings: &Settings, preferred: &str) -> Vec<StoredNode> {
        let selected: HashSet<_> = settings
            .selected_node_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut pool: Vec<_> = self
            .entries
            .values()
            .filter(|entry| {
                let n = &entry.view;
                n.selectable()
                    && (n.id == preferred
                        || match settings.routing_mode.as_str() {
                            "auto" => {
                                settings.force_country.is_empty()
                                    || n.code == settings.force_country
                            }
                            "fixed_region" => n.code == settings.force_country,
                            "fixed_ip" => n.id == settings.fixed_node_id,
                            "selected" => selected.contains(n.id.as_str()),
                            "favorites" => n.favorite,
                            _ => false,
                        })
            })
            .cloned()
            .collect();
        rank(&mut pool);
        if let Some(i) = pool.iter().position(|n| n.view.id == preferred) {
            pool.swap(0, i);
        }
        pool
    }
}

fn read_archive(paths: &Paths) -> Result<(Vec<StoredNode>, Option<Vec<u8>>)> {
    let primary = paths.at(ARCHIVE);
    let backup = paths.at(BACKUP);
    if !primary.try_exists()? && !backup.try_exists()? {
        return Ok((Vec::new(), None));
    }
    if let Ok(raw) = std::fs::read(&primary)
        && let Ok(nodes) = serde_json::from_slice(&raw)
    {
        return Ok((nodes, Some(raw)));
    }
    Ok((
        paths
            .read_json(BACKUP)
            .context("节点库和备份均无法读取，已保留原文件")?,
        None,
    ))
}

pub async fn save(paths: Paths, catalog: Arc<RwLock<Catalog>>, lock: Arc<Mutex<()>>) -> Result<()> {
    let guard = lock.lock_owned().await;
    let nodes: Vec<_> = catalog.read().entries.values().cloned().collect();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let (_, old) = read_archive(&paths)?;
        if let Some(bytes) = old {
            paths.write(BACKUP, &bytes)?;
        }
        paths.write_json(ARCHIVE, &nodes)
    })
    .await?
}

fn preserve_results(new: &mut Node, old: &Node) {
    if parsed(&new.checked_at) < parsed(&old.checked_at) {
        new.checked_at.clone_from(&old.checked_at);
        new.status.clone_from(&old.status);
        new.latency = old.latency;
    }
    if parsed(&new.vpn_checked_at) < parsed(&old.vpn_checked_at) {
        new.vpn_checked_at.clone_from(&old.vpn_checked_at);
        new.vpn_status.clone_from(&old.vpn_status);
        new.vpn_error.clone_from(&old.vpn_error);
        new.verified_exit.clone_from(&old.verified_exit);
        new.retry_after.clone_from(&old.retry_after);
        new.failures = old.failures;
    }
}

pub fn normalize(s: &mut Settings) {
    s.management_port = MANAGEMENT_PORT;
    s.proxy_port = PROXY_PORT;
    s.subscription_port = SUBSCRIPTION_PORT;
    s.tunnel_proxy = UPSTREAM.into();
    if s.routing_mode.is_empty() {
        s.routing_mode = "auto".into();
    }
    if !(500..=10000).contains(&s.check_timeout_ms) {
        s.check_timeout_ms = 2500;
    }
    if !(1..=120).contains(&s.refresh_minutes) {
        s.refresh_minutes = 60;
    }
    if !(10..=300).contains(&s.health_seconds) {
        s.health_seconds = 15;
    }
    if !(1..=10).contains(&s.failure_threshold) {
        s.failure_threshold = 2;
    }
}

pub fn validate(s: &mut Settings) -> Result<()> {
    ensure!(
        s.tunnel_proxy.is_empty() || s.tunnel_proxy == UPSTREAM,
        "Aimili 只允许使用内置 Mihomo {UPSTREAM}"
    );
    ensure!(
        (500..=10000).contains(&s.check_timeout_ms),
        "检查超时必须在 500–10000 毫秒"
    );
    ensure!(
        (1..=120).contains(&s.refresh_minutes),
        "更新间隔必须在 1–120 分钟"
    );
    ensure!(
        (10..=300).contains(&s.health_seconds) && (1..=10).contains(&s.failure_threshold),
        "探活间隔或失败阈值超出范围"
    );
    s.force_country = s.force_country.trim().to_ascii_uppercase();
    match s.routing_mode.as_str() {
        "auto" | "favorites" => (),
        "selected" => ensure!(!s.selected_node_ids.is_empty(), "请先勾选切换池节点"),
        "fixed_region" => ensure!(country_code(&s.force_country), "固定国家模式需要选择国家"),
        "fixed_ip" => ensure!(!s.fixed_node_id.is_empty(), "请先选择固定节点"),
        _ => bail!("未知连接策略"),
    }
    for code in &mut s.discovery_countries {
        *code = code.trim().to_ascii_uppercase();
        ensure!(
            country_code(code),
            "发现国家需为两位国家代码，例如 US,JP,KR"
        );
    }
    s.discovery_countries.sort_unstable();
    s.discovery_countries.dedup();
    normalize(s);
    Ok(())
}

pub fn country_code(code: &str) -> bool {
    code.len() == 2 && code.bytes().all(|c| c.is_ascii_uppercase())
}
pub fn parsed(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|v| v.to_utc())
}
pub fn format_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub fn now() -> String {
    format_time(Utc::now())
}
pub fn cooling(n: &Node) -> bool {
    parsed(&n.retry_after).is_some_and(|v| v > Utc::now())
}

pub fn rank(pool: &mut [StoredNode]) {
    let now = Utc::now();
    let fresh = |value: &str, hours| {
        parsed(value).is_some_and(|t| t > now - chrono::Duration::hours(hours))
    };
    pool.sort_by_cached_key(|entry| {
        let n = &entry.view;
        let key = if parsed(&n.retry_after).is_some_and(|t| t > now) {
            6
        } else if n.vpn_status == "passed" && fresh(&n.vpn_checked_at, 24) {
            0
        } else if n.vpn_status == "failed"
            && parsed(&n.vpn_checked_at).is_some_and(|t| t > now - chrono::Duration::minutes(5))
        {
            4
        } else if n.status == RESPONSIVE {
            1
        } else if n.status == "tcp-timeout" {
            3
        } else {
            2
        };
        (
            key,
            !fresh(&n.last_seen, 2),
            if n.latency == 0 { u64::MAX } else { n.latency },
            n.id.clone(),
        )
    });
}
