use crate::{
    Active, App,
    api::ApiError,
    bound::BoundTun,
    catalog::{StoredNode, cooling, now, rank},
    discovery::sanitize,
    platform, preflight,
    storage::tail,
};
use aimili_model::{UPSTREAM, Verification};
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::join_all;
use std::{
    collections::HashSet,
    fs::File,
    net::{Ipv4Addr, SocketAddr},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const PREFLIGHT: Duration = Duration::from_secs(4);
const BATCH: usize = 4;

pub async fn connect(app: Arc<App>, id: &str) -> Result<(), ApiError> {
    app.platform.executable().map_err(ApiError::unavailable)?;
    let guard = app.command.lock().await;
    if app.state.read().verification.running {
        return Err(ApiError::busy("请先结束 VPN 验证"));
    }
    let pool = pool(&app, id);
    let best = pool
        .first()
        .ok_or_else(|| ApiError::unavailable("暂无可连接的固定宽带候选"))?;
    let manual = if id.is_empty() {
        None
    } else {
        if best.view.id != id {
            return Err(ApiError::bad("该节点不是可连接的 TCP 宽带候选"));
        }
        match check(&app, best).await {
            true => Some(best.clone()),
            false => {
                return Err(ApiError::busy(
                    "目标节点未返回 OpenVPN 响应，已保留当前连接",
                ));
            }
        }
    };
    app.stop_connection();
    let cancel = activate(&app, false);
    app.change(|state| {
        state.status = "connecting".into();
        state.message = "正在建立隧道".into();
    });
    drop(guard);
    tokio::spawn(run_pool(app, cancel, manual, String::new()));
    Ok(())
}

fn activate(app: &App, verify: bool) -> CancellationToken {
    let cancel = app.stop.child_token();
    *app.active.write() = Some(Active {
        cancel: cancel.clone(),
        verify,
    });
    cancel
}

fn pool(app: &App, preferred: &str) -> Vec<StoredNode> {
    let settings = app.state.read().settings.clone();
    app.catalog.read().pool(&settings, preferred)
}

async fn check(app: &App, n: &StoredNode) -> bool {
    let result = preflight::probe(n, PREFLIGHT).await;
    let (status, latency) = result.as_ref().copied().unwrap_or(("tcp-timeout", 0));
    app.catalog.write().check(&n.view.id, status, latency);
    app.publish();
    result.is_ok()
}

async fn responsive(
    app: &App,
    nodes: &[StoredNode],
    cancel: &CancellationToken,
) -> Vec<StoredNode> {
    let checks = nodes.iter().map(|n| async move {
        if check(app, n).await {
            Some(n.clone())
        } else {
            None
        }
    });
    tokio::select! {
        _ = cancel.cancelled() => Vec::new(),
        tested = join_all(checks) => tested.into_iter().flatten().collect(),
    }
}

async fn candidate(
    app: &App,
    cancel: &CancellationToken,
    attempted: &HashSet<String>,
    preferred: &str,
) -> Option<StoredNode> {
    let nodes: Vec<_> = pool(app, preferred)
        .into_iter()
        .filter(|n| !attempted.contains(&n.view.id) && !cooling(&n.view))
        .collect();
    for batch in nodes.chunks(BATCH) {
        let mut ready = responsive(app, batch, cancel).await;
        if cancel.is_cancelled() {
            break;
        }
        if let Some(index) = ready.iter().position(|n| n.view.id == preferred) {
            return Some(ready.swap_remove(index));
        }
        rank(&mut ready);
        if !ready.is_empty() {
            return Some(ready.remove(0));
        }
    }
    None
}

async fn run_pool(
    app: Arc<App>,
    cancel: CancellationToken,
    mut next: Option<StoredNode>,
    mut preferred: String,
) {
    let _lifecycle = app.lifecycle.lock().await;
    let mut attempted = HashSet::new();
    let mut retried = HashSet::new();
    while !cancel.is_cancelled() {
        let item = match next.take() {
            Some(n) => Some(n),
            None => candidate(&app, &cancel, &attempted, &preferred).await,
        };
        preferred.clear();
        if cancel.is_cancelled() {
            break;
        }
        let Some(node) = item else {
            if !app.state.read().settings.auto_switch {
                app.change(|s| {
                    s.status = "idle".into();
                    s.active.clear();
                    s.message = "当前范围内没有响应的节点".into();
                });
                break;
            }
            app.change(|s| {
                s.status = "waiting".into();
                s.active.clear();
                s.message = "当前候选未响应或冷却中，5 秒后再检查".into();
            });
            tokio::select! { _ = cancel.cancelled() => break, _ = sleep(Duration::from_secs(5)) => () }
            attempted.clear();
            continue;
        };
        let id = &node.view.id;
        attempted.insert(id.clone());
        app.change(|s| {
            s.active.clone_from(id);
            s.status = "connecting".into();
            s.message = format!("正在连接 {} {}", node.view.country, node.view.ip);
        });
        let result = run_session(&app, &node, &cancel, false).await;
        if cancel.is_cancelled() {
            break;
        }
        let failure = result
            .err()
            .map_or_else(|| "VPN 隧道已关闭".into(), |err| format!("{err:#}"));
        app.log(&format!("VPN {id}: {failure}"));
        let (was_ready, auto_switch) = {
            let state = app.state.read();
            (state.status == "connected", state.settings.auto_switch)
        };
        if was_ready && auto_switch && retried.insert(id.clone()) {
            app.change(|s| {
                s.status = "reconnecting".into();
                s.message = format!("原节点断开，正在重试 {}", node.view.ip);
            });
            tokio::select! { _ = cancel.cancelled() => break, _ = sleep(Duration::from_secs(2)) => () }
            if check(&app, &node).await {
                next = Some(node);
                continue;
            }
        }
        app.catalog.write().vpn_result(id, Err(&failure));
        app.change(|s| {
            s.status = if auto_switch { "switching" } else { "idle" }.into();
            s.active.clear();
            s.message = format!("{} 连接失败: {failure}", node.view.ip);
        });
        if let Err(err) = app.save_nodes().await {
            app.log(&format!("保存失败记录失败: {err:#}"));
        }
        if !auto_switch {
            break;
        }
    }
}

pub async fn verify(app: Arc<App>, ids: &[String]) -> Result<usize, ApiError> {
    app.platform.executable().map_err(ApiError::unavailable)?;
    if ids.is_empty() {
        return Err(ApiError::bad("请先勾选需要验证的节点"));
    }
    let guard = app.command.lock().await;
    let previous = {
        let state = app.state.read();
        if state.verification.running || state.checking || state.refreshing {
            return Err(ApiError::busy("已有节点操作，请等待完成"));
        }
        state.active.clone()
    };
    let nodes = app.catalog.read().selected(ids).map_err(ApiError::bad)?;
    let count = nodes.len();
    app.stop_connection();
    let cancel = activate(&app, true);
    app.change(|s| {
        s.status = "verifying".into();
        s.message = "逐个验证 VPN 出口，结束后恢复先前连接".into();
        s.verification = Verification {
            running: true,
            total: count,
            started: now(),
            ..Verification::default()
        };
    });
    drop(guard);
    tokio::spawn(run_verify(app, nodes, cancel, previous));
    Ok(count)
}

async fn run_verify(
    app: Arc<App>,
    nodes: Vec<StoredNode>,
    cancel: CancellationToken,
    previous: String,
) {
    {
        let _lifecycle = app.lifecycle.lock().await;
        for batch in nodes.chunks(BATCH) {
            if cancel.is_cancelled() {
                break;
            }
            let eligible: HashSet<_> = responsive(&app, batch, &cancel)
                .await
                .into_iter()
                .map(|n| n.view.id)
                .collect();
            for node in batch {
                if cancel.is_cancelled() {
                    break;
                }
                let id = &node.view.id;
                app.change(|s| s.verification.current.clone_from(id));
                let result = if eligible.contains(id) {
                    run_session(&app, node, &cancel, true).await
                } else {
                    Err(anyhow::anyhow!("目标端口未返回 OpenVPN 响应"))
                };
                if cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = &result {
                    app.catalog.write().vpn_result(id, Err(&format!("{err:#}")));
                }
                app.change(|s| {
                    s.verification.done += 1;
                    s.verification.passed += usize::from(result.is_ok());
                });
            }
            if let Err(err) = app.save_nodes().await {
                app.log(&format!("保存验证结果失败: {err:#}"));
            }
        }
    }
    let _command = app.command.lock().await;
    let restore = app.active.read().as_ref().is_some_and(|v| v.verify) && !app.stop.is_cancelled();
    app.change(|s| {
        s.verification.running = false;
        s.verification.current.clear();
        s.verification.cancelled = cancel.is_cancelled();
        s.verification.finished = now();
        if restore {
            s.status = "idle".into();
            s.message = format!(
                "验证结束，成功 {}/{}",
                s.verification.passed, s.verification.total
            );
        }
    });
    if restore && !previous.is_empty() {
        let token = activate(&app, false);
        app.change(|s| {
            s.status = "connecting".into();
            s.message = "验证结束，正在恢复原连接".into();
        });
        tokio::spawn(run_pool(app.clone(), token, None, previous));
    } else if restore {
        app.active.write().take();
    }
}

async fn run_session(
    app: &App,
    node: &StoredNode,
    cancel: &CancellationToken,
    verify_only: bool,
) -> Result<()> {
    let exe = app.platform.executable()?;
    let (ip, port, protocol, mut config) = sanitize(&node.config)?;
    ensure!(
        protocol == "tcp" && ip.to_string() == node.view.ip && port == node.view.port,
        "节点归档与配置不一致"
    );
    tokio::select! { _ = cancel.cancelled() => bail!("已取消"), result = platform::ensure_adapter(exe, app.platform.adapter) => result? }
    platform::clear_routes(app.platform.adapter).await;
    if cancel.is_cancelled() {
        bail!("已取消");
    }
    let gateway: SocketAddr = UPSTREAM.parse()?;
    config.push_str(&format!("\ndev tun\ndev-node {}\nwindows-driver wintun\nroute-nopull\nroute 0.0.0.0 0.0.0.0 vpn_gateway 9999\nroute-metric 9999\nconnect-retry-max 1\nconnect-timeout 12\ntls-timeout 4\nhand-window 60\npull-filter ignore \"ping\"\nping 10\nping-exit 60\nremap-usr1 SIGTERM\nverb 3\nhttp-proxy {} {}\n", app.platform.adapter, gateway.ip(), gateway.port()));
    app.paths
        .write("runtime/state/active.ovpn", config.as_bytes())?;
    app.paths
        .write("runtime/state/vpngate.auth", b"vpn\nvpn\n")?;
    let log_path = app.paths.at("logs/openvpn.log");
    let log = File::create(&log_path)?;
    let mut child = platform::command(exe)
        .arg("--config")
        .arg(app.paths.at("runtime/state/active.ovpn"))
        .arg("--auth-user-pass")
        .arg(app.paths.at("runtime/state/vpngate.auth"))
        .args([
            "--remote-cert-tls",
            "server",
            "--data-ciphers",
            "AES-128-CBC:AES-256-GCM:AES-128-GCM:CHACHA20-POLY1305",
        ])
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    app.log(&format!(
        "启动 OpenVPN {}，前置传输 {UPSTREAM}",
        node.view.id
    ));
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow::anyhow!("已取消")),
        result = run_child(app, node, &mut child, &log_path, cancel, verify_only) => result,
    };
    if !verify_only {
        app.close_route();
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(5), child.wait()).await;
    platform::clear_routes(app.platform.adapter).await;
    if result.is_err() && !cancel.is_cancelled() {
        let logs = tail(&log_path, 128 * 1024, 256).join("\n");
        let _ = app.paths.write(
            &format!("logs/openvpn-{ip}-{port}-tcp.log"),
            logs.as_bytes(),
        );
    }
    result
}

async fn run_child(
    app: &App,
    node: &StoredNode,
    child: &mut Child,
    log: &std::path::Path,
    cancel: &CancellationToken,
    verify_only: bool,
) -> Result<()> {
    let started = Instant::now();
    let mut deadline = started + Duration::from_secs(20);
    let mut progressed = false;
    let tun = loop {
        tokio::select! {
            status = child.wait() => return Err(openvpn_error(log, &format!("OpenVPN 已退出: {}", status?))),
            _ = sleep(Duration::from_millis(400)) => (),
        }
        let text = tail(log, 96 * 1024, 240).join("\n");
        if text.contains("AUTH_FAILED")
            || text.contains("VERIFY ERROR")
            || text.contains("Bad encapsulated packet length")
        {
            return Err(openvpn_error(log, "OpenVPN 握手失败"));
        }
        if !progressed
            && (text.contains("VERIFY OK:") || text.contains("Peer Connection Initiated"))
        {
            progressed = true;
            deadline = started + Duration::from_secs(65);
        }
        if text.contains("Initialization Sequence Completed")
            && let Some((index, ip)) = platform::adapter_address(app.platform.adapter)
        {
            break Arc::new(BoundTun::new(index, ip, dns_servers(&text)));
        }
        ensure!(
            Instant::now() < deadline,
            "OpenVPN 握手或 Windows 隧道地址准备超时"
        );
    };
    let (ip, isp) = tokio::select! {
        status = child.wait() => return Err(openvpn_error(log, &format!("OpenVPN 已退出: {}", status?))),
        result = validate_exit(&tun) => result?,
    };
    ensure!(!cancel.is_cancelled(), "已取消");
    app.catalog
        .write()
        .vpn_result(&node.view.id, Ok(&ip.to_string()));
    if !verify_only {
        let mut route = app.route.write();
        ensure!(!cancel.is_cancelled(), "已取消");
        *route = Some(tun.clone());
        app.change(|s| {
            s.status = "connected".into();
            s.ready = true;
            s.exit_ip = ip.to_string();
            s.interface_index = tun.index;
            s.message = format!("出口已验证 · {isp} · 固定宽带候选");
        });
    }
    if let Err(err) = app.save_nodes().await {
        app.log(&format!("保存通过记录失败: {err:#}"));
    }
    if verify_only {
        return Ok(());
    }
    let mut failed = 0;
    loop {
        let (seconds, threshold) = {
            let s = app.state.read();
            (s.settings.health_seconds, s.settings.failure_threshold)
        };
        tokio::select! { status = child.wait() => return Err(openvpn_error(log, &format!("OpenVPN 已退出: {}", status?))), _ = sleep(Duration::from_secs(seconds)) => () }
        let result = tokio::select! { status = child.wait() => return Err(openvpn_error(log, &format!("OpenVPN 已退出: {}", status?))), result = tun.healthy() => result };
        if result {
            failed = 0;
        } else {
            failed += 1;
        }
        ensure!(failed < threshold, "连续 {failed} 次探活失败");
    }
}

async fn validate_exit(tun: &BoundTun) -> Result<(Ipv4Addr, String)> {
    let first = tun.public_exit().await;
    let ip = match first {
        Ok(ip) => ip,
        Err(_) => {
            sleep(Duration::from_millis(700)).await;
            tun.public_exit().await?
        }
    };
    Ok((
        ip,
        tun.classify(ip).await.context("隧道出口归属验证失败")?.isp,
    ))
}

fn dns_servers(text: &str) -> Vec<Ipv4Addr> {
    let mut values = Vec::new();
    for block in text.split("dhcp-option DNS ").skip(1) {
        let address = block
            .split(|c: char| c.is_ascii_whitespace() || [',', '\'', '\"'].contains(&c))
            .next()
            .and_then(|s| s.parse::<Ipv4Addr>().ok());
        if let Some(ip) = address
            && !ip.is_loopback()
            && !ip.is_unspecified()
            && !values.contains(&ip)
            && values.len() < 2
        {
            values.push(ip);
        }
    }
    for ip in [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)] {
        if !values.contains(&ip) {
            values.push(ip);
        }
    }
    values
}

fn openvpn_error(path: &std::path::Path, fallback: &str) -> anyhow::Error {
    let logs = tail(path, 96 * 1024, 240).join("\n");
    for (needle, reason) in [
        ("AUTH_FAILED", "节点拒绝 VPN 登录"),
        ("VERIFY ERROR", "节点证书校验失败"),
        (
            "No reply from server to push requests",
            "TLS 已连接，但节点没有下发隧道配置",
        ),
        (
            "Bad encapsulated packet length",
            "节点没有返回有效的 OpenVPN 数据",
        ),
        ("TLS key negotiation failed", "OpenVPN TLS 握手超时"),
        ("Cannot open TUN/TAP", "无法打开专用 Wintun 网卡"),
        ("Connection reset, restarting", "节点重置了 VPN 连接"),
    ] {
        if logs.contains(needle) {
            return anyhow::anyhow!(reason);
        }
    }
    anyhow::anyhow!("{fallback}，详见 OpenVPN 日志")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negotiated_dns_options_do_not_replace_public_fallbacks() {
        let values = dns_servers("PUSH_REPLY,dhcp-option DNS 10.0.0.53,dhcp-option DNS 127.0.0.1'");
        assert_eq!(
            values,
            [
                Ipv4Addr::new(10, 0, 0, 53),
                Ipv4Addr::new(1, 1, 1, 1),
                Ipv4Addr::new(9, 9, 9, 9)
            ]
        );
    }
}
