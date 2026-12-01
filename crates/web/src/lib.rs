mod view;

use aimili_model::{NodeUpdates, Status};
use gloo_net::http::Request;
use gloo_timers::{callback::Timeout, future::TimeoutFuture};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::cell::RefCell;
use view::{
    View, append_option, button, by, dialog, disable, doc, hide, input, select, status_label, text,
    win,
};
use wasm_bindgen::{JsCast, JsValue, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Element, Event, HtmlFormElement, HtmlInputElement, Storage};

const SESSION: &str = "aimiliToken";
const REMEMBERED: &str = "aimiliRememberedLogin";

#[derive(Default)]
struct Browser {
    view: View,
    token: String,
    generation: u64,
    frame: Option<u64>,
    search: Option<Timeout>,
    toast: Option<Timeout>,
    verify: Vec<String>,
    log_type: bool,
    log_job: u64,
    log_cache: [String; 2],
}

thread_local! { static APP: RefCell<Browser> = RefCell::new(Browser::default()); }

fn storage(remembered: bool) -> Option<Storage> {
    (if remembered {
        win().local_storage()
    } else {
        win().session_storage()
    })
    .ok()?
}

fn key(remembered: bool) -> &'static str {
    if remembered { REMEMBERED } else { SESSION }
}
fn read_token(remembered: bool) -> Option<String> {
    storage(remembered)?.get_item(key(remembered)).ok()?
}
fn write_token(token: &str, remembered: bool) -> bool {
    storage(remembered).is_some_and(|store| store.set_item(key(remembered), token).is_ok())
}
fn remove_token(token: &str, remembered: bool) {
    if let Some(store) = storage(remembered)
        && store.get_item(key(remembered)).ok().flatten().as_deref() == Some(token)
    {
        let _ = store.remove_item(key(remembered));
    }
}

fn login_screen(notice: &str) {
    APP.with_borrow_mut(|app| {
        remove_token(&app.token, false);
        remove_token(&app.token, true);
        app.token.clear();
        app.frame = None;
        app.generation += 1;
        app.view.clear();
    });
    for id in [
        "settingsDialog",
        "verifyDialog",
        "helpDialog",
        "accountDialog",
        "logsDialog",
    ] {
        if dialog(id).open() {
            dialog(id).close();
        }
    }
    hide("app", true);
    hide("startup", true);
    hide("loginScreen", false);
    input("loginPass").set_value("");
    text("loginError", "");
    text("loginNotice", notice);
}

#[derive(Debug)]
struct Failure {
    code: u16,
    message: String,
}

async fn api<T: DeserializeOwned>(
    path: &str,
    token: &str,
    body: Option<Value>,
) -> Result<T, Failure> {
    let url = format!("/api/{path}");
    let error = |message: String| Failure { code: 0, message };
    let result = match body {
        Some(data) => {
            Request::post(&url)
                .header("X-Aimili-Token", token)
                .json(&data)
                .map_err(|e| error(e.to_string()))?
                .send()
                .await
        }
        None => {
            Request::get(&url)
                .header("X-Aimili-Token", token)
                .send()
                .await
        }
    }
    .map_err(|_| error("管理服务暂未响应".into()))?;
    let code = result.status();
    if !result.ok() {
        let message = result
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| format!("请求失败（HTTP {code}）"));
        return Err(Failure { code, message });
    }
    result.json().await.map_err(|e| error(e.to_string()))
}

async fn sync(immediate: bool) {
    let (token, frame, generation) = APP.with_borrow_mut(|app| {
        if immediate {
            app.generation += 1;
        }
        (app.token.clone(), app.frame, app.generation)
    });
    if token.is_empty() {
        return;
    }
    let request = if immediate {
        "status".into()
    } else {
        frame.map_or_else(|| "status".into(), |frame| format!("status?after={frame}"))
    };
    let latest = || APP.with_borrow(|app| app.token == token && app.generation == generation);
    let result = async {
        let status = api::<Status>(&request, &token, None).await?;
        if !latest() {
            return Ok(None);
        }
        let current = APP.with_borrow(|app| app.view.revision);
        let nodes = if current == Some(status.revision) {
            None
        } else {
            let request =
                current.map_or_else(|| "nodes".into(), |rev| format!("nodes?since={rev}"));
            Some(api::<NodeUpdates>(&request, &token, None).await?)
        };
        Ok(Some((status, nodes)))
    }
    .await;
    if !latest() {
        return;
    }
    match result {
        Ok(Some((status, nodes))) => APP.with_borrow_mut(|app| {
            app.frame = Some(status.frame);
            app.view.update(status, nodes);
        }),
        Ok(None) => (),
        Err(Failure { code: 401, .. }) => login_screen(""),
        Err(error) => {
            if let Ok(Some(progress)) = by("startup").query_selector("p") {
                progress.set_text_content(Some("管理服务暂未响应，正在重试…"));
            }
            text("state", "服务连接失败");
            text("message", &error.message);
            text("exit", "—");
            hide("copyExit", true);
            let _ = by("dot").set_attribute("class", "dot issue");
        }
    }
}

async fn poll() {
    loop {
        let active = !doc().hidden() && APP.with_borrow(|app| !app.token.is_empty());
        if active {
            sync(false).await;
        }
        let checking = APP.with_borrow(|app| app.view.status.checking);
        let delay = if !active {
            1200
        } else if checking {
            1500
        } else {
            500
        };
        TimeoutFuture::new(delay).await;
    }
}

fn toast(message: &str) {
    text("toast", message);
    hide("toast", false);
    APP.with_borrow_mut(|app| app.toast = Some(Timeout::new(4000, || hide("toast", true))));
}

async fn command(path: String, body: Value, action_key: String) {
    let token = APP.with_borrow_mut(|app| {
        if !app.view.pending.insert(action_key.clone()) || app.token.is_empty() {
            return None;
        }
        app.view.render_page();
        Some(app.token.clone())
    });
    let Some(token) = token else { return };
    let result = api::<Value>(&path, &token, Some(body.clone())).await;
    if !APP.with_borrow(|app| app.token == token) {
        return;
    }
    APP.with_borrow_mut(|app| {
        app.view.pending.remove(&action_key);
        app.view.render_page();
    });
    match result {
        Ok(result) => match path.as_str() {
            "check" if body.get("id").is_some() => {
                if result["ok"] == false {
                    toast("VPN 端口未响应");
                } else if result["status"] == "transport-accepted" {
                    toast("此节点需要实际 VPN 验证");
                } else {
                    toast(&format!("端口已响应 · {} ms", result["latency"]));
                }
            }
            "check" => toast(&format!("已开始检查 {} 个节点", result["count"])),
            "refresh" => toast("已开始更新节点"),
            "settings" if body["routingMode"] == "selected" => {
                toast("已保存切换池，可点击「自动连接」使用")
            }
            _ => (),
        },
        Err(Failure { code: 401, .. }) => {
            login_screen("");
            return;
        }
        Err(error) if path == "disconnect" && error.code == 0 => {
            // Windows can reset the local HTTP request during adapter teardown.
            // Re-read the state before reporting the disconnect as failed.
            sync(true).await;
            if APP.with_borrow(|app| app.view.status.status == "idle") {
                return;
            }
            toast(&error.message);
        }
        Err(error) => toast(&error.message),
    }
    sync(true).await;
}

fn run(path: &str, id: &str, body: Value) {
    spawn_local(command(path.to_owned(), body, format!("{path}/{id}")));
}

fn event_target(event: &Event) -> Option<Element> {
    event.target()?.dyn_into().ok()
}
fn listen(name: &str, handler: fn(Event)) -> Result<(), JsValue> {
    let cb = Closure::<dyn FnMut(Event)>::new(handler);
    doc().add_event_listener_with_callback(name, cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

fn on_click(event: Event) {
    let Some(el) = event_target(&event).and_then(|e| e.closest("button").ok().flatten()) else {
        return;
    };
    if let Some(target) = el.get_attribute("data-close") {
        dialog(&target).close();
        return;
    }
    if let Some(source) = el.get_attribute("data-copy") {
        spawn_local(copy(el, source));
        return;
    }
    if let Some(action) = el.get_attribute("data-action") {
        let Some(id) = el
            .closest("tr")
            .ok()
            .flatten()
            .and_then(|n| n.get_attribute("data-id"))
        else {
            return;
        };
        let value = if action == "favorite" {
            let next = APP.with_borrow(|app| app.view.nodes.get(&id).is_some_and(|n| !n.favorite));
            json!({"id": id, "favorite": next})
        } else {
            json!({"id": id})
        };
        run(&action, &id, value);
        return;
    }
    match el.id().as_str() {
        "auto" => run("connect", "", json!({})),
        "disconnect" => run("disconnect", "", json!({})),
        "refresh" => run("refresh", "", json!({})),
        "checkAll" => run("check", "", json!({})),
        "prev" | "next" => APP.with_borrow_mut(|app| app.view.turn_page(el.id() == "next")),
        "poolTab" | "favoriteTab" => {
            input("onlyFav").set_checked(el.id() == "favoriteTab");
            APP.with_borrow_mut(|app| app.view.filter(true));
        }
        "selectAll" | "selectFiltered" | "clearSelection" => {
            APP.with_borrow_mut(|app| app.view.choose(&el.id(), true));
            if el.id() == "clearSelection" {
                let _ = button("selectAll").focus();
            }
        }
        "useSelected" | "checkSelected" | "verifySelected" => use_selection(&el.id()),
        "confirmVerify" => {
            dialog("verifyDialog").close();
            let ids = APP.with_borrow(|app| app.verify.clone());
            if !ids.is_empty() {
                run("verify", "", json!({"ids": ids}));
            }
        }
        "cancelVerify" => run("verify/cancel", "", json!({})),
        "dismissVerify" => APP.with_borrow_mut(|app| app.view.dismiss_verify()),
        "help" => {
            let _ = dialog("helpDialog").show_modal();
        }
        "settings" | "routingShortcut" => open_settings(),
        "account" => {
            form("accountForm").reset();
            text("accountError", "");
            input("accountUser")
                .set_value(&APP.with_borrow(|app| app.view.status.username.clone()));
            let _ = dialog("accountDialog").show_modal();
        }
        "logout" => spawn_local(logout()),
        "logs" => {
            let _ = dialog("logsDialog").show_modal();
            let job = APP.with_borrow_mut(|app| {
                app.log_job += 1;
                app.log_job
            });
            spawn_local(logs(job));
        }
        "serviceLogTab" | "openvpnLogTab" => switch_log(el.id() == "openvpnLogTab"),
        _ => (),
    }
}

fn on_change(event: Event) {
    let Some(el) = event_target(&event) else {
        return;
    };
    match el.id().as_str() {
        "country" | "sort" | "onlyFav" => APP.with_borrow_mut(|app| app.view.filter(true)),
        "selectPage" => {
            APP.with_borrow_mut(|app| app.view.choose("selectPage", input("selectPage").checked()))
        }
        "routingMode" => routing_fields(),
        _ if el.get_attribute("data-action").as_deref() == Some("select") => {
            if let Some(id) = el
                .closest("tr")
                .ok()
                .flatten()
                .and_then(|n| n.get_attribute("data-id"))
            {
                let checked = el.unchecked_into::<HtmlInputElement>().checked();
                APP.with_borrow_mut(|app| app.view.choose(&id, checked));
            }
        }
        _ => (),
    }
}

fn on_input(event: Event) {
    if event_target(&event).is_some_and(|e| e.id() == "search") {
        APP.with_borrow_mut(|app| {
            app.search = Some(Timeout::new(90, || {
                APP.with_borrow_mut(|app| app.view.filter(true))
            }))
        });
    }
}

fn form(id: &str) -> HtmlFormElement {
    by(id).unchecked_into()
}
fn on_submit(event: Event) {
    let Some(el) = event_target(&event) else {
        return;
    };
    match el.id().as_str() {
        "loginForm" => {
            event.prevent_default();
            spawn_local(login());
        }
        "settingsForm" => {
            event.prevent_default();
            spawn_local(save_settings());
        }
        "accountForm" => {
            event.prevent_default();
            spawn_local(save_account());
        }
        _ => (),
    }
}

async fn login() {
    if button("loginSubmit").disabled() {
        return;
    }
    disable("loginSubmit", true);
    text("loginError", "");
    let want = input("rememberLogin").checked();
    let credentials = json!({"username": input("loginUser").value(), "password": input("loginPass").value(), "remember": want});
    match api::<Value>("login", "", Some(credentials)).await {
        Ok(response) => {
            if let Some(token) = response["token"].as_str() {
                let persisted = response["remembered"] == true;
                if !write_token(token, persisted) && persisted {
                    let _ = write_token(token, false);
                }
                APP.with_borrow_mut(|app| {
                    app.token = token.into();
                    app.frame = None;
                });
                input("loginPass").set_value("");
                sync(true).await;
            }
        }
        Err(error) => text("loginError", &error.message),
    }
    disable("loginSubmit", false);
}

async fn logout() {
    if button("logout").disabled() {
        return;
    }
    disable("logout", true);
    let token = APP.with_borrow(|app| app.token.clone());
    match api::<Value>("logout", &token, Some(json!({}))).await {
        Ok(_) | Err(Failure { code: 401, .. }) => login_screen(""),
        Err(error) => text("accountError", &error.message),
    }
    disable("logout", false);
}

fn use_selection(action: &str) {
    let (mut ids, mut tcp) = APP.with_borrow(|app| {
        let ids: Vec<_> = app.view.selected.iter().cloned().collect();
        let tcp: Vec<_> = ids
            .iter()
            .filter(|id| app.view.nodes.get(*id).is_some_and(|n| n.selectable()))
            .cloned()
            .collect();
        (ids, tcp)
    });
    if ids.is_empty() {
        return;
    }
    ids.sort_unstable();
    tcp.sort_unstable();
    match action {
        "useSelected" => run(
            "settings",
            "",
            json!({"routingMode":"selected", "selectedNodeIds":ids, "autoSwitch":true}),
        ),
        "checkSelected" => run("check", "", json!({"ids": ids})),
        _ => {
            let skipped = if tcp.len() < ids.len() {
                "已跳过不支持的 UDP 节点。"
            } else {
                ""
            };
            text(
                "verifyConfirmText",
                &format!("即将验证 {} 个 TCP 节点。{skipped}", tcp.len()),
            );
            APP.with_borrow_mut(|app| app.verify = tcp);
            let _ = dialog("verifyDialog").show_modal();
        }
    }
}

fn open_settings() {
    APP.with_borrow(|app| {
        let s = &app.view.status.settings;
        select("routingMode").set_value(&s.routing_mode);
        app.view.fill_countries("forceCountry", &s.force_country);
        select("fixedNode").set_text_content(None);
        input("autoSwitch").set_checked(s.auto_switch);
        input("checkTimeout").set_value(&s.check_timeout_ms.to_string());
        input("healthSeconds").set_value(&s.health_seconds.to_string());
        input("failureThreshold").set_value(&s.failure_threshold.to_string());
        input("refreshMinutes").set_value(&s.refresh_minutes.to_string());
        input("discoveryCountries").set_value(&s.discovery_countries.join(","));
    });
    routing_fields();
    text("settingsError", "");
    let _ = dialog("settingsDialog").show_modal();
}

fn routing_fields() {
    let mode = select("routingMode").value();
    hide(
        "countryField",
        !matches!(mode.as_str(), "auto" | "fixed_region"),
    );
    select("forceCountry").set_required(mode == "fixed_region");
    let fixed = select("fixedNode");
    hide("fixedField", mode != "fixed_ip");
    fixed.set_required(mode == "fixed_ip");
    if mode != "fixed_ip" || fixed.length() > 0 {
        return;
    }
    append_option(&fixed, "", "选择节点");
    APP.with_borrow(|app| {
        let mut choices: Vec<_> = app.view.nodes.values().filter(|n| n.selectable()).collect();
        choices.sort_by(|a, b| a.code.cmp(&b.code).then_with(|| a.id.cmp(&b.id)));
        let chosen = &app.view.status.settings.fixed_node_id;
        if !chosen.is_empty() && !choices.iter().any(|n| &n.id == chosen) {
            append_option(&fixed, chosen, chosen);
        }
        for n in choices {
            append_option(
                &fixed,
                &n.id,
                &format!("{}:{} · {}", n.ip, n.port, n.country),
            );
        }
        fixed.set_value(chosen);
    });
}

async fn save_settings() {
    let number = |id| input(id).value().parse::<u64>().unwrap_or(0);
    let list: Vec<_> = input("discoveryCountries")
        .value()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let mut form = json!({"routingMode": select("routingMode").value(), "forceCountry": select("forceCountry").value(),
        "autoSwitch": input("autoSwitch").checked(), "checkTimeoutMs": number("checkTimeout"), "healthSeconds": number("healthSeconds"),
        "failureThreshold": number("failureThreshold"), "refreshMinutes": number("refreshMinutes"), "discoveryCountries": list});
    if select("fixedNode").length() != 0 {
        form["fixedNodeId"] = json!(select("fixedNode").value());
    }
    let token = APP.with_borrow(|app| app.token.clone());
    match api::<Value>("settings", &token, Some(form)).await {
        Ok(_) => {
            dialog("settingsDialog").close();
            toast("设置已保存");
            sync(true).await;
        }
        Err(Failure { code: 401, .. }) => login_screen(""),
        Err(error) => text("settingsError", &error.message),
    }
}

async fn save_account() {
    let new = input("newPass").value();
    if new != input("confirmPass").value() {
        text("accountError", "两次新密码不一致");
        return;
    }
    let user = input("accountUser").value();
    let data = json!({"username": user, "currentPassword": input("currentPass").value(), "newPassword": new});
    let token = APP.with_borrow(|app| app.token.clone());
    match api::<Value>("account", &token, Some(data)).await {
        Ok(_) => {
            form("accountForm").reset();
            input("loginUser").set_value(user.trim());
            login_screen("账号已保存，请重新登录。");
        }
        Err(Failure { code: 401, .. }) => login_screen(""),
        Err(error) => text("accountError", &error.message),
    }
}

async fn copy(button: Element, source: String) {
    let field = by(&source);
    let value = field
        .dyn_ref::<HtmlInputElement>()
        .map(HtmlInputElement::value)
        .or_else(|| field.text_content())
        .unwrap_or_default();
    let ok = JsFuture::from(win().navigator().clipboard().write_text(&value))
        .await
        .is_ok();
    if !ok && let Some(input) = field.dyn_ref::<HtmlInputElement>() {
        input.select();
    }
    button.set_text_content(Some(if ok { "已复制" } else { "请手动复制" }));
    TimeoutFuture::new(1500).await;
    button.set_text_content(Some("复制"));
}

fn logs_output(force_tail: bool) {
    let output = by("logsOutput");
    let old = output.text_content().unwrap_or_default();
    let text = APP.with_borrow(|app| app.log_cache[usize::from(app.log_type)].clone());
    if old == text {
        return;
    }
    let keep =
        force_tail || output.scroll_height() - output.scroll_top() - output.client_height() < 12;
    output.set_text_content(Some(&text));
    if keep {
        output.set_scroll_top(output.scroll_height());
    }
}

fn switch_log(openvpn: bool) {
    APP.with_borrow_mut(|app| app.log_type = openvpn);
    let _ =
        by("serviceLogTab").set_attribute("aria-pressed", if openvpn { "false" } else { "true" });
    let _ =
        by("openvpnLogTab").set_attribute("aria-pressed", if openvpn { "true" } else { "false" });
    logs_output(true);
}

async fn logs(job: u64) {
    let current = || dialog("logsDialog").open() && APP.with_borrow(|app| app.log_job == job);
    while current() {
        if !doc().hidden() {
            let token = APP.with_borrow(|app| app.token.clone());
            let result = api::<Value>("logs", &token, None).await;
            if !current() {
                break;
            }
            match result {
                Ok(data) => {
                    APP.with_borrow_mut(|app| {
                        for (i, key) in ["service", "openvpn"].into_iter().enumerate() {
                            let lines: Vec<_> = data[key]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .collect();
                            app.log_cache[i] = if lines.is_empty() {
                                "暂无日志".into()
                            } else {
                                lines.join("\n")
                            };
                        }
                    });
                    let status = status_label(data["status"].as_str().unwrap_or(""));
                    let summary = [
                        status,
                        data["active"].as_str().unwrap_or(""),
                        data["message"].as_str().unwrap_or(""),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                    text("logsSummary", &summary);
                    logs_output(false);
                }
                Err(Failure { code: 401, .. }) => {
                    login_screen("");
                    break;
                }
                Err(error) => text("logsOutput", &error.message),
            }
        }
        TimeoutFuture::new(2500).await;
    }
}

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    listen("click", on_click)?;
    listen("change", on_change)?;
    listen("input", on_input)?;
    listen("submit", on_submit)?;
    listen("visibilitychange", |_| {
        if !doc().hidden() && APP.with_borrow(|app| !app.token.is_empty()) {
            spawn_local(sync(true));
        }
    })?;
    if let Some(token) = read_token(false).or_else(|| read_token(true)) {
        APP.with_borrow_mut(|app| app.token = token);
    } else {
        login_screen("");
    }
    spawn_local(poll());
    Ok(())
}
