use crate::{
    App,
    catalog::{now, parsed},
    discovery, preflight,
};
use aimili_model::CHECK_INTERVAL;
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};

pub fn start_refresh(app: Arc<App>) -> Result<()> {
    {
        let mut state = app.state.write();
        ensure!(
            !state.refreshing && !state.verification.running,
            "节点更新或 VPN 验证正在进行"
        );
        state.refreshing = true;
    }
    app.publish();
    tokio::spawn(async move {
        let result = tokio::select! {
            result = discovery::update(&app) => result,
            _ = app.stop.cancelled() => anyhow::bail!("服务已停止"),
        };
        match result {
            Ok(count) => {
                app.log(&format!("节点更新完成，收到 {count} 条配置"));
                app.change(|state| {
                    state.refreshing = false;
                    state.updated = now();
                });
            }
            Err(err) => {
                app.log(&format!("节点更新失败: {err:#}"));
                app.change(|state| {
                    state.refreshing = false;
                    if state.status == "idle" {
                        state.message = format!("节点更新失败: {err}");
                    }
                });
            }
        }
        anyhow::Ok(())
    });
    Ok(())
}

pub async fn single_check(app: &App, id: &str) -> Result<Value> {
    let timeout = {
        let state = app.state.read();
        ensure!(
            !state.checking && !state.refreshing && !state.verification.running,
            "已有检查或更新任务"
        );
        Duration::from_millis(state.settings.check_timeout_ms)
    };
    let node = app.catalog.read().selected(&[id.to_owned()])?.remove(0);
    let _slot = app.check_slots.try_acquire()?;
    let result = preflight::probe(&node, timeout).await;
    let (status, latency) = result.as_ref().copied().unwrap_or(("tcp-timeout", 0));
    app.catalog.write().check(id, status, latency);
    app.publish();
    let value = match result {
        Ok((status, latency)) => json!({"ok": true, "status": status, "latency": latency}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    };
    Ok(value)
}

pub fn start_checks(app: Arc<App>, ids: Vec<String>) -> Result<usize> {
    let nodes = app.catalog.read().selected(&ids)?;
    let timeout = {
        let mut state = app.state.write();
        ensure!(
            !state.checking && !state.refreshing && !state.verification.running,
            "检查、更新或 VPN 验证正在进行"
        );
        state.checking = true;
        state.check_done = 0;
        state.check_total = nodes.len();
        Duration::from_millis(state.settings.check_timeout_ms)
    };
    let count = nodes.len();
    let full = ids.is_empty();
    app.publish();
    tokio::spawn(async move {
        let owner = app.clone();
        let start = tokio::sync::Mutex::new(Instant::now());
        let check_stream = stream::iter(nodes)
            .map(|node| {
                let owner = &owner;
                let start = &start;
                async move {
                    let _slot = owner
                        .check_slots
                        .acquire()
                        .await
                        .expect("semaphore lives with app");
                    {
                        let mut next = start.lock().await;
                        tokio::time::sleep_until(*next).await;
                        *next = Instant::now() + Duration::from_millis(250);
                    }
                    let result = preflight::probe(&node, timeout)
                        .await
                        .unwrap_or(("tcp-timeout", 0));
                    (node.view.id, result)
                }
            })
            .buffer_unordered(2);
        tokio::pin!(check_stream);
        let mut done = 0;
        loop {
            let item = tokio::select! { _ = app.stop.cancelled() => None, next = check_stream.next() => next };
            let Some((id, (status, latency))) = item else {
                break;
            };
            app.catalog.write().check(&id, status, latency);
            done += 1;
            app.change(|state| state.check_done = done);
        }
        if full && done == count {
            let checked = now();
            let paths = app.paths.clone();
            let when = checked.clone();
            let _ = tokio::task::spawn_blocking(move || {
                paths.write_json("data/last-check.json", &when)
            })
            .await;
            app.change(|state| state.last_checked = checked);
        }
        if let Err(err) = app.save_nodes().await {
            app.log(&format!("保存检查结果失败: {err:#}"));
        }
        app.change(|state| state.checking = false);
    });
    Ok(count)
}

pub fn schedule(app: Arc<App>) {
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(20));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut refresh_at = Instant::now();
        let mut last_attempt = Instant::now();
        let _ = start_refresh(app.clone());
        loop {
            tokio::select! { _ = app.stop.cancelled() => return, _ = tick.tick() => () }
            let (refresh, check) = {
                let status = app.state.read();
                let idle = !status.checking && !status.refreshing && !status.verification.running;
                let stale = parsed(&status.last_checked).is_none_or(|when| {
                    chrono::Utc::now() - when >= chrono::Duration::seconds(CHECK_INTERVAL as i64)
                });
                (
                    idle && refresh_at.elapsed()
                        >= Duration::from_secs(60 * status.settings.refresh_minutes),
                    idle && stale && last_attempt.elapsed() >= Duration::from_secs(CHECK_INTERVAL),
                )
            };
            if refresh && start_refresh(app.clone()).is_ok() {
                refresh_at = Instant::now();
            } else if check && start_checks(app.clone(), Vec::new()).is_ok() {
                last_attempt = Instant::now();
            } else if check {
                sleep(Duration::from_secs(1)).await;
            }
        }
    });
}
