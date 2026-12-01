use crate::{
    App,
    catalog::{StoredNode, now, parsed},
    storage::Paths,
};
use aimili_model::{CANDIDATE, NEVER, Node, UPSTREAM};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{StreamExt, stream::FuturesOrdered};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
    time::Duration,
};

const FEEDS: &[&str] = &[
    "https://www.vpngate.net/api/iphone/",
    "http://www.vpngate.net/api/iphone/",
    "https://baoweise-bot.github.io/aimili-vpngate/vpngate.csv",
    "https://raw.githubusercontent.com/baoweise-bot/aimili-vpngate/main/mirror/vpngate.csv",
];

pub fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("http://{UPSTREAM}"))?)
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(2))
        .build()?)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IpInfo {
    pub status: String,
    pub query: String,
    pub isp: String,
    pub org: String,
    pub mobile: Option<bool>,
    pub hosting: Option<bool>,
    pub country: String,
    pub country_code: String,
    pub checked: String,
}

impl IpInfo {
    pub fn classification(&self) -> &'static str {
        if self.status != "success" || self.mobile.is_none() || self.hosting.is_none() {
            return "unknown";
        }
        let about = format!("{} {}", self.isp, self.org).to_ascii_lowercase();
        if self.mobile == Some(true)
            || self.hosting == Some(true)
            || [
                "university",
                "academic",
                "tsukuba",
                "softether",
                "hosting",
                "datacenter",
                "data center",
                "cloud",
                "amazon",
                "microsoft",
                "digitalocean",
                "ovh",
                "vultr",
                "research",
            ]
            .iter()
            .any(|word| about.contains(word))
        {
            "excluded"
        } else {
            CANDIDATE
        }
    }
}

fn eligible(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && a != 0
        && a < 224
        && !(a == 100 && (64..=127).contains(&b))
}

pub fn sanitize(raw: &str) -> Result<(Ipv4Addr, u16, String, String)> {
    ensure!(
        raw.len() <= 64 * 1024 && !raw.as_bytes().contains(&0),
        "节点配置过长或无效"
    );
    let mut remote = None;
    let mut protocol = "tcp";
    let mut block = None;
    let mut has_ca = false;
    let mut config = String::new();
    for line in raw.lines().map(str::trim) {
        if let Some(tag) = block {
            if line == format!("</{tag}>") {
                block = None;
            } else if line.contains(['<', '>']) {
                bail!("无效的证书块");
            }
            config.push_str(line);
            config.push('\n');
            continue;
        }
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(tag) = line.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
            ensure!(
                ["ca", "cert", "key", "tls-auth", "tls-crypt"].contains(&tag),
                "不支持的证书块"
            );
            has_ca |= tag == "ca";
            block = Some(tag);
            config.push_str(line);
            config.push('\n');
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        match fields.next().unwrap_or_default() {
            "remote" if remote.is_none() => {
                let ip: Ipv4Addr = fields.next().context("节点地址缺失")?.parse()?;
                let port: u16 = fields.next().context("节点端口缺失")?.parse()?;
                ensure!(eligible(ip) && port > 0, "节点地址无效");
                remote = Some((ip, port));
            }
            "proto" => {
                protocol = match fields.next() {
                    Some("tcp" | "tcp-client") => "tcp",
                    Some("udp") => "udp",
                    _ => bail!("不支持的 VPN 协议"),
                }
            }
            "client"
            | "nobind"
            | "persist-key"
            | "persist-tun"
            | "cipher"
            | "auth"
            | "data-ciphers"
            | "data-ciphers-fallback"
            | "remote-cert-tls"
            | "verify-x509-name"
            | "key-direction"
            | "tls-version-min"
            | "tls-cipher" => {
                config.push_str(line);
                config.push('\n');
            }
            _ => (),
        }
    }
    ensure!(block.is_none() && has_ca, "证书块不完整");
    let (ip, port) = remote.context("VPN 地址缺失")?;
    let proto = if protocol == "tcp" {
        "tcp-client"
    } else {
        "udp"
    };
    config.push_str(&format!(
        "remote {ip} {port}\nproto {proto}\ndev-type tun\nresolv-retry 3\nauth-nocache\n"
    ));
    Ok((ip, port, protocol.into(), config))
}

fn parse_feed(bytes: &[u8], seen: &mut HashSet<String>, official: bool) -> Vec<StoredNode> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes);
    let timestamp = if official { now() } else { NEVER.to_owned() };
    reader
        .records()
        .flatten()
        .filter_map(|row| {
            if row.len() != 15 || row[14].len() > 90_000 {
                return None;
            }
            let raw = STANDARD.decode(&row[14]).ok()?;
            let (ip, port, protocol, config) = sanitize(std::str::from_utf8(&raw).ok()?).ok()?;
            if row.get(1)? != ip.to_string() {
                return None;
            }
            let id = format!("{ip}:{port}/{protocol}");
            if !seen.insert(id.clone()) {
                return None;
            }
            let view = Node {
                id,
                country: row[5].into(),
                code: row[6].into(),
                ip: ip.to_string(),
                port,
                protocol,
                last_seen: timestamp.clone(),
                classification: "unknown".into(),
                status: "untested".into(),
                ..Node::default()
            };
            Some(StoredNode {
                view,
                config: config.into(),
            })
        })
        .collect()
}

async fn body(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut stream = response.error_for_status()?.bytes_stream();
    let mut all = Vec::new();
    while let Some(bytes) = stream.next().await {
        let bytes = bytes?;
        ensure!(all.len() + bytes.len() <= limit, "节点源响应超出大小限制");
        all.extend_from_slice(&bytes);
    }
    Ok(all)
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    body(client.get(url).send().await?, 12 * 1024 * 1024).await
}

const LOOKUP: &str =
    "http://ip-api.com/batch?fields=status,query,country,countryCode,isp,org,mobile,hosting";

pub async fn update(app: &App) -> Result<usize> {
    let allowed: HashSet<_> = app
        .state
        .read()
        .settings
        .discovery_countries
        .iter()
        .cloned()
        .collect();
    let mut requests = FEEDS
        .iter()
        .map(|&url| async move { (url, fetch(&app.feed, url).await) })
        .collect::<FuturesOrdered<_>>();
    let mut fresh = Vec::new();
    let mut seen = HashSet::new();
    let mut primary = None;
    while let Some((url, result)) = requests.next().await {
        match result {
            Ok(bytes) => {
                let mut records = parse_feed(&bytes, &mut seen, url.contains("www.vpngate.net/"));
                if !records.is_empty() {
                    app.log(&format!("节点源 {url} 返回 {} 条配置", records.len()));
                    if primary.is_none() {
                        primary = Some(bytes);
                    }
                    fresh.append(&mut records);
                }
            }
            Err(err) => app.log(&format!("节点源 {url} 失败: {err}")),
        }
    }
    if fresh.is_empty()
        && app.catalog.read().entries.is_empty()
        && let Ok(bytes) = std::fs::read(app.paths.at("data/source.csv"))
    {
        fresh = parse_feed(&bytes, &mut seen, false);
    }
    if let Some(csv) = primary {
        app.paths.write("data/source.csv", &csv)?;
    }
    let meta_path = "data/ip-info.json";
    let mut meta: HashMap<String, IpInfo> = app.paths.read_json(meta_path).unwrap_or_default();
    fresh.retain(|row| allowed.is_empty() || allowed.contains(&row.view.code));
    {
        let catalog = app.catalog.read();
        for row in &mut fresh {
            if let Some(old) = catalog.entries.get(&row.view.id) {
                if parsed(&row.view.last_seen) < parsed(&old.view.last_seen) {
                    row.view.last_seen.clone_from(&old.view.last_seen);
                }
                row.view.classification.clone_from(&old.view.classification);
                row.view.isp.clone_from(&old.view.isp);
            }
            if let Some(info) = meta.get(&row.view.ip) {
                apply_info(&mut row.view, info);
            }
        }
    }
    let count = fresh.len();
    if count > 0 {
        let mut catalog = app.catalog.write();
        for entry in fresh {
            catalog.put(entry);
        }
        drop(catalog);
        app.publish();
    }
    // Preserve new configurations before waiting on classification or rate limits.
    if count > 0 {
        app.save_nodes().await?;
    }
    let cutoff = Utc::now() - ChronoDuration::hours(24);
    let mut pending: Vec<_> = app
        .catalog
        .read()
        .entries
        .values()
        .filter(|row| allowed.is_empty() || allowed.contains(&row.view.code))
        .filter(|row| {
            meta.get(&row.view.ip)
                .and_then(|m| parsed(&m.checked))
                .is_none_or(|checked| checked < cutoff)
        })
        .map(|row| row.view.ip.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    pending.sort_unstable();
    let mut touched = HashSet::new();
    for (i, addresses) in pending.chunks(100).enumerate() {
        if i != 0 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let response = match app.feed.post(LOOKUP).json(addresses).send().await {
            Ok(response) if response.status().is_success() => response,
            _ => break,
        };
        let updates: Vec<IpInfo> = serde_json::from_slice(&body(response, 1024 * 1024).await?)?;
        for mut info in updates {
            if info.status != "success" || !addresses.contains(&info.query) {
                continue;
            }
            info.checked = now();
            touched.insert(info.query.clone());
            meta.insert(info.query.clone(), info);
        }
    }
    if !touched.is_empty() {
        let paths: Paths = app.paths.clone();
        let changed: Vec<_> = app
            .catalog
            .read()
            .entries
            .values()
            .filter(|n| touched.contains(&n.view.ip))
            .cloned()
            .collect();
        {
            let mut catalog = app.catalog.write();
            for mut n in changed {
                let info = &meta[&n.view.ip];
                apply_info(&mut n.view, info);
                catalog.put(n);
            }
        }
        app.publish();
        tokio::task::spawn_blocking(move || paths.write_json(meta_path, &meta)).await??;
        app.save_nodes().await?;
    }
    ensure!(
        count != 0 || !app.catalog.read().entries.is_empty(),
        "节点源暂时没有有效记录"
    );
    Ok(count)
}

fn apply_info(n: &mut Node, info: &IpInfo) {
    let class = info.classification();
    if class == "unknown" {
        return;
    }
    n.classification = class.to_owned();
    n.isp.clone_from(&info.isp);
    if !info.country.is_empty() {
        n.country.clone_from(&info.country);
        n.code.clone_from(&info.country_code);
    }
}
