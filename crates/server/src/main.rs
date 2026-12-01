mod api;
mod auth;
mod bound;
mod catalog;
mod discovery;
mod jobs;
mod platform;
mod preflight;
mod proxy;
mod storage;
mod tunnel;

use aimili_model::{
    CHECK_INTERVAL, MANAGEMENT_PORT, PROXY_PORT, SUBSCRIPTION_PORT, Settings, Status,
};
use anyhow::{Context, Result, bail};
use auth::Auth;
use bound::BoundTun;
use catalog::Catalog;
use parking_lot::RwLock;
use platform::Platform;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::Write,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};
use storage::Paths;
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
};
use tokio_util::sync::CancellationToken;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Mode {
    Production,
    Preview,
    Trial,
}

impl Mode {
    fn data_dir(self) -> &'static str {
        match self {
            Self::Production => "",
            Self::Preview => "preview-data",
            Self::Trial => "trial-data",
        }
    }
}

#[derive(Copy, Clone)]
struct Ports {
    management: u16,
    proxy: u16,
    subscription: u16,
}
impl Ports {
    fn select(mode: Mode) -> Self {
        let shift = match mode {
            Mode::Production => 0,
            Mode::Preview => 10000,
            Mode::Trial => 20000,
        };
        Self {
            management: MANAGEMENT_PORT + shift,
            proxy: PROXY_PORT + shift,
            subscription: SUBSCRIPTION_PORT + shift,
        }
    }
    fn host(self) -> String {
        format!("127.0.0.1:{}", self.management)
    }
    fn management_url(self) -> String {
        format!("http://{}/", self.host())
    }
    fn subscription_url(self) -> String {
        format!("http://127.0.0.1:{}/clash", self.subscription)
    }
}

struct Active {
    cancel: CancellationToken,
    verify: bool,
}

struct App {
    paths: Paths,
    assets: PathBuf,
    preview: bool,
    ports: Ports,
    auth: Auth,
    platform: Platform,
    feed: reqwest::Client,
    catalog: Arc<RwLock<Catalog>>,
    state: RwLock<Status>,
    favorites: RwLock<HashSet<String>>,
    route: RwLock<Option<Arc<BoundTun>>>,
    active: RwLock<Option<Active>>,
    check_slots: tokio::sync::Semaphore,
    command: Mutex<()>,
    lifecycle: Mutex<()>,
    config: Arc<Mutex<()>>,
    archive: Arc<Mutex<()>>,
    changed: watch::Sender<u64>,
    stop: CancellationToken,
    log_file: parking_lot::Mutex<File>,
}

impl App {
    fn open(paths: Paths, assets: PathBuf, mode: Mode, ports: Ports) -> Result<Arc<Self>> {
        paths.prepare()?;
        let favorite_map: HashMap<String, bool> = paths.json_or_default("config/favorites.json")?;
        let favorites = favorite_map
            .into_iter()
            .filter_map(|(id, value)| value.then_some(id))
            .collect();
        let catalog = Catalog::restore(&paths, &favorites)?;
        let mut settings: Settings = paths.json_or_default("config/settings.json")?;
        catalog::normalize(&mut settings);
        let platform = Platform::detect(
            &paths,
            if mode == Mode::Trial {
                "AimiliVPN-Rust-Trial"
            } else {
                platform::ADAPTER
            },
        );
        let preview = mode == Mode::Preview;
        let auth = Auth::load(&paths, &ports.management_url())?;
        let last_checked = paths.json_or_default("data/last-check.json")?;
        let state = Status {
            settings,
            status: "idle".into(),
            last_checked,
            message: if preview {
                "Rust 预览 · 使用独立数据目录"
            } else {
                "请选择宽带候选并连接"
            }
            .into(),
            ..Status::default()
        };
        let log_file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(paths.at("logs/service.log"))?;
        let (changed, _) = watch::channel(catalog.revision);
        Ok(Arc::new(Self {
            paths,
            assets,
            preview,
            ports,
            auth,
            platform,
            feed: discovery::client()?,
            catalog: Arc::new(RwLock::new(catalog)),
            state: RwLock::new(state),
            favorites: RwLock::new(favorites),
            route: RwLock::new(None),
            active: RwLock::new(None),
            check_slots: tokio::sync::Semaphore::new(2),
            command: Mutex::new(()),
            lifecycle: Mutex::new(()),
            config: Arc::new(Mutex::new(())),
            archive: Arc::new(Mutex::new(())),
            changed,
            stop: CancellationToken::new(),
            log_file: log_file.into(),
        }))
    }

    fn log(&self, message: &str) {
        let _ = writeln!(
            self.log_file.lock(),
            "{} {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            message
        );
    }

    fn publish(&self) {
        self.changed
            .send_modify(|frame| *frame = frame.wrapping_add(1));
    }

    fn change(&self, update: impl FnOnce(&mut Status)) {
        update(&mut self.state.write());
        self.publish();
    }

    fn snapshot(&self) -> Status {
        let frame = *self.changed.borrow();
        let mut status = self.state.read().clone();
        let catalog = self.catalog.read();
        status.nodes = catalog.entries.len();
        status.candidates = catalog.candidates;
        status.reachable = catalog.reachable;
        status.revision = catalog.revision;
        drop(catalog);
        status.frame = frame;
        status.favorites = self.favorites.read().len();
        status.username = self.auth.username();
        status.administrator = !self.preview && self.platform.admin;
        status.openvpn = self.platform.openvpn.is_some();
        status.wintun = self.platform.wintun;
        status.status_interval_seconds = CHECK_INTERVAL;
        status.management = self.ports.management_url();
        status.proxy = format!("127.0.0.1:{}", self.ports.proxy);
        status.subscription = self.ports.subscription_url();
        status
    }

    async fn save_nodes(&self) -> Result<()> {
        catalog::save(
            self.paths.clone(),
            self.catalog.clone(),
            self.archive.clone(),
        )
        .await
    }

    fn close_route(&self) {
        if let Some(route) = self.route.write().take() {
            route.closed.cancel();
        }
        self.change(|state| {
            state.ready = false;
            state.exit_ip.clear();
            state.interface_index = 0;
        });
    }

    fn stop_connection(&self) {
        if let Some(active) = self.active.write().take() {
            active.cancel.cancel();
        }
        self.close_route();
        self.change(|state| {
            state.status = "idle".into();
            state.active.clear();
            state.message = "已断开，代理端口保持监听".into();
        });
    }
}

fn configuration() -> Result<(Paths, PathBuf, Mode)> {
    let mut mode = Mode::Production;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--preview" => mode = Mode::Preview,
            "--trial" => mode = Mode::Trial,
            "--version" => {
                println!("AimiliVPN Rust {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => bail!("未知启动参数: {arg}"),
        }
    }
    let exe = std::env::current_exe()?;
    let parent = exe.parent().context("找不到安装目录")?;
    let root = if parent.file_name().is_some_and(|s| s == "bin") {
        parent.parent().context("找不到安装目录")?
    } else {
        parent
    };
    let assets = std::env::var_os("AIMILI_ASSETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("dist"));
    let data = std::env::var_os("AIMILI_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(mode.data_dir()));
    if mode != Mode::Production
        && ["runtime/openvpn26", "config/mihomo"]
            .iter()
            .any(|name| data.join(name).exists())
    {
        bail!("预览请使用单独的数据目录");
    }
    for name in [
        "index.html",
        "app.css",
        "boot.js",
        "aimili_web.js",
        "aimili_web_bg.wasm",
    ] {
        anyhow::ensure!(assets.join(name).is_file(), "缺少前端构建产物 {name}");
    }
    Ok((Paths(data), assets, mode))
}

async fn listener(port: u16) -> Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .with_context(|| format!("本机端口 {port} 无法监听"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (paths, assets, mode) = configuration()?;
    let ports = Ports::select(mode);
    let (web, proxy, subscription) = tokio::try_join!(
        listener(ports.management),
        listener(ports.proxy),
        listener(ports.subscription)
    )?;
    let app = App::open(paths, assets, mode, ports)?;
    app.paths
        .write("runtime/state/control.token", app.auth.control.as_bytes())?;
    app.paths.write(
        "runtime/state/service.pid",
        std::process::id().to_string().as_bytes(),
    )?;
    app.log(&format!("AimiliVPN Rust ready: {}", ports.management_url()));
    if mode == Mode::Production {
        jobs::schedule(app.clone());
    }
    let signal = app.stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let proxy_task = tokio::spawn(proxy::serve(app.clone(), proxy));
    let token = app.stop.clone();
    let sub_routes = api::subscription(app.clone());
    let sub_task = tokio::spawn(async move {
        axum::serve(subscription, sub_routes)
            .with_graceful_shutdown(token.cancelled_owned())
            .await
    });
    let web_task = tokio::spawn(
        axum::serve(web, api::router(app.clone()))
            .with_graceful_shutdown(app.stop.clone().cancelled_owned())
            .into_future(),
    );
    app.stop.cancelled().await;
    app.stop_connection();
    // The child is reaped and the adapter route cleared before releasing the PID.
    let _guard = app.lifecycle.lock().await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), web_task).await;
    let _ = sub_task.await;
    let _ = proxy_task.await;
    for name in ["runtime/state/control.token", "runtime/state/service.pid"] {
        let _ = fs::remove_file(app.paths.at(name));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
