use crate::{App, catalog, jobs, storage::tail, tunnel};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};

pub struct ApiError(StatusCode, String);
type ApiResult = Result<Json<Value>, ApiError>;

impl ApiError {
    fn from(status: StatusCode, message: impl ToString) -> Self {
        Self(status, message.to_string())
    }
    pub fn bad(error: impl ToString) -> Self {
        Self::from(StatusCode::BAD_REQUEST, error)
    }
    pub fn busy(error: impl ToString) -> Self {
        Self::from(StatusCode::CONFLICT, error)
    }
    pub fn unavailable(error: impl ToString) -> Self {
        Self::from(StatusCode::SERVICE_UNAVAILABLE, error)
    }
    fn internal(error: impl ToString) -> Self {
        Self::from(StatusCode::INTERNAL_SERVER_ERROR, error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.css", get(css))
        .route("/assets/{name}", get(asset))
        .route("/api/status", get(status))
        .route("/api/nodes", get(nodes))
        .route("/api/logs", get(logs))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/account", post(account))
        .route("/api/settings", post(settings))
        .route("/api/favorite", post(favorite))
        .route("/api/refresh", post(refresh))
        .route("/api/check", post(check))
        .route("/api/verify", post(verify))
        .route("/api/verify/cancel", post(cancel_verify))
        .route("/api/connect", post(connect))
        .route("/api/disconnect", post(disconnect))
        .route("/api/shutdown", post(shutdown))
        .route("/clash", get(clash))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

pub fn subscription(app: Arc<App>) -> Router {
    Router::new().route("/clash", get(clash)).with_state(app)
}

fn auth_token(headers: &HeaderMap) -> &str {
    headers
        .get("x-aimili-token")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
}

async fn guard(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let host = app.ports.host();
    let headers = req.headers();
    let received = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|h| h.as_str()));
    if received != Some(host.as_str()) {
        return ApiError::from(StatusCode::FORBIDDEN, "无效管理地址").into_response();
    }
    let path = req.uri().path();
    if req.method() == Method::POST
        && let Some(origin) = headers.get(header::ORIGIN)
        && origin.to_str().ok() != Some(format!("http://{host}").as_str())
    {
        return ApiError::from(StatusCode::FORBIDDEN, "无效的请求来源").into_response();
    }
    if path.starts_with("/api/")
        && path != "/api/login"
        && !app.auth.authorized(auth_token(headers))
    {
        return ApiError::from(StatusCode::UNAUTHORIZED, "请先登录").into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

async fn index(State(app): State<Arc<App>>) -> Response {
    let html = include_str!("../../web/assets/index.html");
    let page = html
        .replace("http://127.0.0.1:7929/clash", &app.ports.subscription_url())
        .replace("127.0.0.1:7928", &format!("127.0.0.1:{}", app.ports.proxy))
        .replace("端口为 7928", &format!("端口为 {}", app.ports.proxy));
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response()
}

async fn css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../../web/assets/app.css"),
    )
        .into_response()
}

async fn asset(State(app): State<Arc<App>>, Path(name): Path<String>) -> Response {
    let content_type = match name.as_str() {
        "boot.js" | "aimili_web.js" => "text/javascript; charset=utf-8",
        "aimili_web_bg.wasm" => "application/wasm",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let path = app.assets.join(name);
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => {
            ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct StatusQuery {
    after: Option<u64>,
}
async fn status(
    State(app): State<Arc<App>>,
    Query(query): Query<StatusQuery>,
) -> impl IntoResponse {
    let mut updates = app.changed.subscribe();
    if query.after == Some(*updates.borrow_and_update()) {
        tokio::select! {
            _ = updates.changed() => (),
            _ = app.stop.cancelled() => (),
            _ = tokio::time::sleep(Duration::from_secs(20)) => (),
        }
    }
    Json(app.snapshot())
}

#[derive(Deserialize)]
struct NodesQuery {
    since: Option<String>,
}
async fn nodes(State(app): State<Arc<App>>, Query(params): Query<NodesQuery>) -> impl IntoResponse {
    let rev = params.since.as_deref().and_then(|n| n.parse().ok());
    Json(app.catalog.read().updates(rev))
}

async fn logs(State(app): State<Arc<App>>) -> ApiResult {
    let (status, message, active, ready) = {
        let s = app.state.read();
        (
            s.status.clone(),
            s.message.clone(),
            s.active.clone(),
            s.ready,
        )
    };
    let paths = app.paths.clone();
    let (service, openvpn) = tokio::task::spawn_blocking(move || {
        (
            tail(&paths.at("logs/service.log"), 128 * 1024, 160),
            tail(&paths.at("logs/openvpn.log"), 128 * 1024, 160),
        )
    })
    .await
    .map_err(ApiError::internal)?;
    Ok(Json(
        json!({"status": status, "message": message, "active": active, "ready": ready, "service": service, "openvpn": openvpn}),
    ))
}

#[derive(Deserialize)]
struct Login {
    #[serde(alias = "Username")]
    username: String,
    #[serde(alias = "Password")]
    password: String,
    #[serde(alias = "Remember")]
    remember: Option<bool>,
}

async fn login(State(app): State<Arc<App>>, Json(form): Json<Login>) -> ApiResult {
    if form.username.len() > 512 || form.password.len() > 1024 {
        return Err(ApiError::bad("用户名或密码过长"));
    }
    let remember = form.remember;
    let token = tokio::task::spawn_blocking(move || {
        app.auth.login(&form.username, &form.password, remember)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::from(StatusCode::UNAUTHORIZED, "用户名或密码错误"))?;
    Ok(Json(
        json!({"ok": true, "token": token, "remembered": remember.unwrap_or(false)}),
    ))
}

async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    let token = auth_token(&headers).to_owned();
    tokio::task::spawn_blocking(move || app.auth.logout(&token))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    username: String,
    current_password: String,
    new_password: String,
}
async fn account(State(app): State<Arc<App>>, Json(form): Json<Account>) -> ApiResult {
    let owner = app.clone();
    let changed = tokio::task::spawn_blocking(move || {
        owner.auth.change(
            &form.username,
            &form.current_password,
            &form.new_password,
            &owner.ports.management_url(),
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad)?;
    if !changed {
        return Err(ApiError::from(StatusCode::FORBIDDEN, "当前密码不正确"));
    }
    app.publish();
    ok()
}

async fn settings(State(app): State<Arc<App>>, Json(patch): Json<Value>) -> ApiResult {
    let guard = app.config.clone().lock_owned().await;
    let mut settings =
        serde_json::to_value(&app.state.read().settings).map_err(ApiError::internal)?;
    let values = patch
        .as_object()
        .ok_or_else(|| ApiError::bad("设置必须为对象"))?;
    settings
        .as_object_mut()
        .expect("settings shape")
        .extend(values.clone());
    let mut next = serde_json::from_value(settings).map_err(ApiError::bad)?;
    catalog::validate(&mut next).map_err(ApiError::bad)?;
    let owner = app.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        owner.paths.write_json("config/settings.json", &next)?;
        owner.change(|state| state.settings = next);
        anyhow::Ok(())
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    let status = app.state.read();
    Ok(Json(
        json!({"ok": true, "settings": status.settings, "lastChecked": status.last_checked,
                   "checkDone": status.check_done, "checkTotal": status.check_total, "verification": status.verification}),
    ))
}

#[derive(Deserialize)]
struct Favorite {
    id: String,
    favorite: Option<bool>,
}
async fn favorite(State(app): State<Arc<App>>, Json(form): Json<Favorite>) -> ApiResult {
    let guard = app.config.clone().lock_owned().await;
    if !app.catalog.read().entries.contains_key(&form.id) {
        return Err(ApiError::bad("找不到该节点"));
    }
    let mut next = app.favorites.read().clone();
    let value = form.favorite.unwrap_or_else(|| !next.contains(&form.id));
    if value {
        next.insert(form.id.clone());
    } else {
        next.remove(&form.id);
    }
    let id = form.id;
    let node_id = id.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let disk: HashMap<_, _> = next.iter().map(|id| (id, true)).collect();
        app.paths.write_json("config/favorites.json", &disk)?;
        *app.favorites.write() = next;
        app.catalog.write().favorite(&node_id, value);
        app.publish();
        anyhow::Ok(())
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    Ok(Json(json!({"ok": true, "id": id, "favorite": value})))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Selection {
    id: String,
    ids: Vec<String>,
}

async fn refresh(State(app): State<Arc<App>>) -> ApiResult {
    running(&app)?;
    jobs::start_refresh(app).map_err(ApiError::busy)?;
    ok()
}
async fn check(State(app): State<Arc<App>>, Json(s): Json<Selection>) -> ApiResult {
    running(&app)?;
    if !s.id.is_empty() {
        let result = jobs::single_check(&app, &s.id)
            .await
            .map_err(ApiError::busy)?;
        return Ok(Json(result));
    }
    let count = jobs::start_checks(app, s.ids).map_err(ApiError::busy)?;
    Ok(Json(json!({"ok": true, "count": count})))
}
async fn connect(State(app): State<Arc<App>>, Json(s): Json<Selection>) -> ApiResult {
    running(&app)?;
    tunnel::connect(app, &s.id).await?;
    ok()
}
async fn disconnect(State(app): State<Arc<App>>) -> ApiResult {
    let _guard = app.command.lock().await;
    app.stop_connection();
    ok()
}
async fn verify(State(app): State<Arc<App>>, Json(mut s): Json<Selection>) -> ApiResult {
    running(&app)?;
    if !s.id.is_empty() {
        s.ids = vec![s.id];
    }
    let count = tunnel::verify(app, &s.ids).await?;
    Ok(Json(json!({"ok": true, "count": count})))
}
async fn cancel_verify(State(app): State<Arc<App>>) -> ApiResult {
    if let Some(active) = app.active.read().as_ref().filter(|active| active.verify) {
        active.cancel.cancel();
    }
    ok()
}
async fn shutdown(State(app): State<Arc<App>>) -> ApiResult {
    app.stop.cancel();
    ok()
}

async fn clash(State(app): State<Arc<App>>) -> Response {
    let text = format!(
        "proxies:\n  - name: AimiliVPN-Live\n    type: socks5\n    server: 127.0.0.1\n    port: {}\n    udp: false\nproxy-groups:\n  - name: AimiliVPN\n    type: select\n    proxies: [AimiliVPN-Live]\nrules:\n  - MATCH,AimiliVPN\n",
        app.ports.proxy
    );
    (
        [
            (header::CONTENT_TYPE, "text/yaml; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=AimiliVPN.yaml",
            ),
        ],
        text,
    )
        .into_response()
}

fn running(app: &App) -> Result<(), ApiError> {
    if app.preview {
        return Err(ApiError::unavailable(
            "独立预览未启用真实节点更新和 VPN 连接",
        ));
    }
    if app.stop.is_cancelled() {
        return Err(ApiError::unavailable("服务正在关闭"));
    }
    Ok(())
}
fn ok() -> ApiResult {
    Ok(Json(json!({"ok": true})))
}
