use aimili_model::{Node, NodeUpdates, RESPONSIVE, Status};
use js_sys::{Array, Function, Object, Reflect};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, HtmlButtonElement, HtmlDialogElement, HtmlElement, HtmlInputElement,
    HtmlProgressElement, HtmlSelectElement, HtmlTemplateElement, Window,
};

const PAGE_SIZE: usize = 50;

pub fn win() -> Window {
    web_sys::window().expect("browser window")
}
pub fn doc() -> Document {
    win().document().expect("browser document")
}
pub fn by(id: &str) -> Element {
    doc()
        .get_element_by_id(id)
        .unwrap_or_else(|| panic!("Missing element: {id}"))
}
pub fn input(id: &str) -> HtmlInputElement {
    by(id).unchecked_into()
}
pub fn select(id: &str) -> HtmlSelectElement {
    by(id).unchecked_into()
}
pub fn dialog(id: &str) -> HtmlDialogElement {
    by(id).unchecked_into()
}
pub fn button(id: &str) -> HtmlButtonElement {
    by(id).unchecked_into()
}
pub fn hide(id: &str, value: bool) {
    by(id).unchecked_into::<HtmlElement>().set_hidden(value);
}
pub fn text(id: &str, value: &str) {
    set_text(&by(id), value);
}
pub fn disable(id: &str, value: bool) {
    button(id).set_disabled(value);
}
fn attr(el: &Element, key: &str, value: &str) {
    if el.get_attribute(key).as_deref() != Some(value) {
        let _ = el.set_attribute(key, value);
    }
}
fn class(el: &Element, name: &str, value: bool) {
    if el.class_list().contains(name) != value {
        let _ = el.class_list().toggle_with_force(name, value);
    }
}
fn set_text(el: &Element, value: &str) {
    if el.text_content().as_deref() != Some(value) {
        el.set_text_content(Some(value));
    }
}
fn field(el: &Element, query: &str) -> Element {
    el.query_selector(query)
        .expect("valid selector")
        .expect("row field")
}

#[derive(Default)]
pub struct View {
    pub nodes: HashMap<String, Rc<Node>>,
    countries: HashMap<String, String>,
    search_text: HashMap<String, String>,
    rows: HashMap<String, Row>,
    filtered: Vec<String>,
    pub selected: HashSet<String>,
    pub pending: HashSet<String>,
    page: usize,
    sort_dirty: bool,
    pub revision: Option<u64>,
    pub status: Status,
    dismissed: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct RowState {
    active: bool,
    ready: bool,
    has_active: bool,
    busy: bool,
    can_connect: bool,
    checking: bool,
    connecting: bool,
    starring: bool,
}

struct Row {
    el: Element,
    select: HtmlInputElement,
    star: HtmlButtonElement,
    country: Element,
    address: Element,
    isp: Element,
    state: Element,
    time: Element,
    check: HtmlButtonElement,
    connect: HtmlButtonElement,
    previous: Option<Rc<Node>>,
    flags: RowState,
}

impl Row {
    fn new(id: &str) -> Self {
        let template: HtmlTemplateElement = by("nodeRow").unchecked_into();
        let template = template.content().first_element_child().expect("node row");
        let el: Element = template
            .clone_node_with_deep(true)
            .expect("clone row")
            .unchecked_into();
        attr(&el, "data-id", id);
        Self {
            select: field(&el, "[data-action=select]").unchecked_into(),
            star: field(&el, ".star").unchecked_into(),
            country: field(&el, "[data-country]"),
            address: field(&el, "[data-address]"),
            isp: field(&el, "[data-isp]"),
            state: field(&el, "[data-state]"),
            time: field(&el, "[data-time]"),
            check: field(&el, "[data-action=check]").unchecked_into(),
            connect: field(&el, "[data-action=connect]").unchecked_into(),
            el,
            previous: None,
            flags: RowState::default(),
        }
    }

    fn paint(&mut self, node: Rc<Node>, country: &str, selected: bool, flags: RowState) {
        if self.select.checked() != selected {
            self.select.set_checked(selected);
        }
        class(&self.el, "is-selected", selected);
        if self.flags == flags && self.previous.as_ref().is_some_and(|n| Rc::ptr_eq(n, &node)) {
            return;
        }
        self.flags = flags;
        self.previous = Some(node.clone());
        let active = flags.active;
        let ready = flags.ready;
        class(&self.el, "active", active);
        attr(&self.select, "aria-label", &format!("选择 {}", node.ip));
        set_text(
            &field(&self.star, "span"),
            if node.favorite {
                "\u{e735}"
            } else {
                "\u{e734}"
            },
        );
        attr(
            &self.star,
            "aria-pressed",
            if node.favorite { "true" } else { "false" },
        );
        let favorite = if node.favorite {
            "取消收藏"
        } else {
            "收藏节点"
        };
        attr(&self.star, "title", favorite);
        attr(&self.star, "aria-label", &format!("{favorite} {}", node.ip));
        self.star.set_disabled(flags.starring);
        set_text(&self.country, country);
        attr(&self.country, "title", country);
        let address = format!("{}:{}", node.ip, node.port);
        set_text(&self.address, &address);
        attr(&self.address, "title", &address);
        let isp = if node.isp.is_empty() {
            "未识别"
        } else {
            &node.isp
        };
        set_text(&self.isp, isp);
        attr(&self.isp, "title", isp);
        let (transport, tone) = port_status(&node);
        let (label, tone) = if active {
            if ready {
                ("当前已连接".into(), "ok")
            } else {
                ("正在连接".into(), "wait")
            }
        } else if node.vpn_status == "passed" {
            ("VPN 已验证".into(), "ok")
        } else if node.vpn_status == "failed" {
            ("VPN 验证失败".into(), "bad")
        } else {
            (transport.clone(), tone)
        };
        set_text(&self.state, &label);
        attr(&self.state, "class", &format!("pill {tone}"));
        let last = if has_date(&node.vpn_checked_at) {
            format!("验证 {}", time_of(&node.vpn_checked_at))
        } else if has_date(&node.checked_at) {
            format!("检查 {}", time_of(&node.checked_at))
        } else {
            String::new()
        };
        let exit = if node.vpn_status == "passed" && !node.verified_exit.is_empty() {
            format!("出口 {}", node.verified_exit)
        } else {
            String::new()
        };
        let details = [exit.as_str(), last.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        set_text(&self.time, &details);
        let title = [
            label.as_str(),
            transport.as_str(),
            details.as_str(),
            node.vpn_error.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        attr(&self.state, "title", &title);
        attr(&self.time, "title", &title);
        self.check
            .set_disabled(!node.selectable() || (flags.busy || flags.checking));
        set_text(
            &self.check,
            if flags.checking {
                "检查中"
            } else {
                "检查"
            },
        );
        self.connect
            .set_disabled(!node.selectable() || active || !flags.can_connect || flags.connecting);
        set_text(
            &self.connect,
            if active {
                "当前节点"
            } else if flags.has_active {
                "切换"
            } else {
                "连接"
            },
        );
    }
}

fn port_status(node: &Node) -> (String, &'static str) {
    if node.protocol == "udp" {
        return ("UDP · 不支持端口检查".into(), "");
    }
    match node.status.as_str() {
        "tcp-timeout" => ("VPN 端口未响应".into(), "bad"),
        RESPONSIVE => (format!("端口已响应 · {} ms", node.latency), "info"),
        "transport-accepted" => ("需要实际 VPN 验证".into(), "wait"),
        "tcp-reachable" => ("旧端口记录 · 待复查".into(), ""),
        _ => ("端口未检查".into(), ""),
    }
}

thread_local! { static REGIONS: RefCell<Option<Object>> = RefCell::new(display_names()); }
fn display_names() -> Option<Object> {
    let intl = Reflect::get(&js_sys::global(), &"Intl".into()).ok()?;
    let ctor: Function = Reflect::get(&intl, &"DisplayNames".into())
        .ok()?
        .dyn_into()
        .ok()?;
    let options = Object::new();
    Reflect::set(&options, &"type".into(), &"region".into()).ok()?;
    Reflect::construct(&ctor, &Array::of2(&Array::of1(&"zh-CN".into()), &options))
        .ok()?
        .dyn_into()
        .ok()
}

fn region(code: &str, fallback: &str) -> String {
    let translated = REGIONS.with(|cache| {
        let cache = cache.borrow();
        let lookup = cache.as_ref()?;
        let call: Function = Reflect::get(lookup, &"of".into()).ok()?.dyn_into().ok()?;
        call.call1(lookup, &code.into()).ok()?.as_string()
    });
    let translated = translated
        .as_deref()
        .filter(|s| !s.is_empty() && *s != code);
    translated
        .unwrap_or({
            if fallback.is_empty() {
                "未知"
            } else {
                fallback
            }
        })
        .into()
}

fn has_date(value: &str) -> bool {
    !value.is_empty() && !value.starts_with("0001-")
}
fn time_of(value: &str) -> String {
    let date = js_sys::Date::new(&JsValue::from_str(value));
    if date.get_time().is_finite() {
        format!(
            "{:02}:{:02}:{:02}",
            date.get_hours(),
            date.get_minutes(),
            date.get_seconds()
        )
    } else {
        "—".into()
    }
}
fn count(value: usize) -> String {
    if value < 1000 {
        return value.to_string();
    }
    format!("{},{:03}", count(value / 1000), value % 1000)
}

impl View {
    pub fn update(&mut self, status: Status, delta: Option<NodeUpdates>) {
        let state_changed = self.status.active != status.active
            || self.status.ready != status.ready
            || self.status.administrator != status.administrator
            || self.status.verification.running != status.verification.running
            || self.status.checking != status.checking
            || self.status.refreshing != status.refreshing;
        self.status = status;
        let changed = delta.is_some();
        let mut membership = false;
        let favorite_filter = input("onlyFav").checked();
        if let Some(mut data) = delta {
            self.revision = Some(data.revision);
            if !data.partial {
                self.nodes.clear();
                self.search_text.clear();
                membership = true;
            }
            for mut node in data.nodes.drain(..) {
                if !node.candidate() {
                    membership |= self.nodes.remove(&node.id).is_some();
                    self.search_text.remove(&node.id);
                    continue;
                }
                let name = self
                    .countries
                    .entry(node.code.clone())
                    .or_insert_with(|| region(&node.code, &node.country));
                if node.country.is_empty() {
                    node.country.clone_from(name);
                }
                let old = self.nodes.get(&node.id);
                let text_changed = old.is_none_or(|old| {
                    old.code != node.code || old.country != node.country || old.isp != node.isp
                });
                membership |= text_changed
                    || (favorite_filter && old.is_some_and(|old| old.favorite != node.favorite));
                if let Some(old) = old {
                    self.sort_dirty |= old.latency != node.latency
                        || old.status != node.status
                        || old.favorite != node.favorite;
                    if **old == node {
                        continue;
                    }
                }
                if text_changed {
                    let text = format!(
                        "{} {} {} {} {}",
                        node.id, node.country, node.code, node.isp, name
                    );
                    self.search_text
                        .insert(node.id.clone(), text.to_lowercase());
                }
                self.nodes.insert(node.id.clone(), Rc::new(node));
            }
            self.selected.retain(|id| self.nodes.contains_key(id));
            if membership {
                let chosen = select("country").value();
                self.fill_countries("country", &chosen);
            }
        }
        self.render_status();
        if membership || self.sort_dirty && !self.status.checking {
            self.filter(false);
        } else if changed || state_changed {
            self.render_page();
        } else {
            self.render_selection();
        }
    }

    pub fn fill_countries(&self, id: &str, chosen: &str) {
        let mut values: Vec<_> = self
            .nodes
            .values()
            .filter(|n| !n.code.is_empty())
            .map(|n| n.code.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !chosen.is_empty() && id == "forceCountry" && !values.iter().any(|c| c == chosen) {
            values.push(chosen.into());
        }
        values.sort_by_cached_key(|code| {
            self.countries
                .get(code)
                .cloned()
                .unwrap_or_else(|| code.clone())
        });
        let el = select(id);
        el.set_text_content(None);
        append_option(&el, "", "全部国家");
        for code in values {
            append_option(
                &el,
                &code,
                self.countries
                    .get(&code)
                    .map_or(code.as_str(), String::as_str),
            );
        }
        el.set_value(chosen);
        if el.selected_index() < 0 {
            el.set_selected_index(0);
        }
    }

    pub fn filter(&mut self, reset: bool) {
        if reset {
            self.page = 0;
        }
        let query = input("search").value().trim().to_lowercase();
        let country = select("country").value();
        let order = select("sort").value();
        let favorites = input("onlyFav").checked();
        let mut nodes: Vec<_> = self
            .nodes
            .values()
            .filter(|node| {
                (country.is_empty() || node.code == country)
                    && (!favorites || node.favorite)
                    && (query.is_empty()
                        || self
                            .search_text
                            .get(&node.id)
                            .is_some_and(|text| text.contains(&query)))
            })
            .collect();
        nodes.sort_by(|a, b| {
            let delay = |n: &Node| {
                if n.status == RESPONSIVE && n.latency > 0 {
                    n.latency
                } else {
                    u64::MAX
                }
            };
            let result = match order.as_str() {
                "country" => self
                    .countries
                    .get(&a.code)
                    .cmp(&self.countries.get(&b.code)),
                "favorite" => b
                    .favorite
                    .cmp(&a.favorite)
                    .then_with(|| delay(a).cmp(&delay(b))),
                _ => delay(a).cmp(&delay(b)),
            };
            result.then_with(|| a.id.cmp(&b.id))
        });
        self.filtered = nodes.into_iter().map(|n| n.id.clone()).collect();
        self.page = self.page.min(self.pages() - 1);
        self.sort_dirty = false;
        text(
            "poolTitle",
            if favorites {
                "我的收藏"
            } else {
                "节点管理"
            },
        );
        for (id, active) in [("poolTab", !favorites), ("favoriteTab", favorites)] {
            if active {
                attr(&by(id), "aria-current", "page");
            } else {
                let _ = by(id).remove_attribute("aria-current");
            }
        }
        self.render_page();
        if reset {
            scroll_top();
        }
    }

    fn pages(&self) -> usize {
        self.filtered.len().div_ceil(PAGE_SIZE).max(1)
    }
    fn page_ids(&self) -> impl Iterator<Item = &String> {
        self.filtered
            .iter()
            .skip(self.page * PAGE_SIZE)
            .take(PAGE_SIZE)
    }
    fn busy(&self) -> bool {
        self.status.checking || self.status.refreshing || self.status.verification.running
    }

    pub fn turn_page(&mut self, forward: bool) {
        self.page = if forward {
            (self.page + 1).min(self.pages() - 1)
        } else {
            self.page.saturating_sub(1)
        };
        self.render_page();
        scroll_top();
    }

    pub fn choose(&mut self, mode: &str, checked: bool) {
        match mode {
            "selectAll" => self.selected.extend(self.nodes.keys().cloned()),
            "selectFiltered" => self.selected.extend(self.filtered.iter().cloned()),
            "clearSelection" => self.selected.clear(),
            "selectPage" => {
                let page: Vec<_> = self.page_ids().cloned().collect();
                if checked {
                    self.selected.extend(page);
                } else {
                    for id in &page {
                        self.selected.remove(id);
                    }
                }
            }
            id => {
                if checked {
                    self.selected.insert(id.into());
                } else {
                    self.selected.remove(id);
                }
            }
        }
        self.render_page();
    }

    pub fn render_page(&mut self) {
        let wanted: Vec<_> = self.page_ids().cloned().collect();
        let keep: HashSet<_> = wanted.iter().map(String::as_str).collect();
        self.rows.retain(|id, row| {
            let save = keep.contains(id.as_str());
            if !save {
                row.el.remove();
            }
            save
        });
        let body = by("rows");
        let busy = self.busy();
        let base_state = RowState {
            ready: self.status.ready,
            has_active: !self.status.active.is_empty(),
            busy,
            can_connect: self.status.administrator && !self.status.verification.running,
            ..RowState::default()
        };
        let mut cursor = body.first_element_child();
        for id in wanted {
            let n = self.nodes[&id].clone();
            let country = self.countries.get(&n.code).unwrap_or(&n.country);
            let flags = RowState {
                active: self.status.active == id,
                checking: self.pending.contains(&format!("check/{id}")),
                connecting: self.pending.contains(&format!("connect/{id}")),
                starring: self.pending.contains(&format!("favorite/{id}")),
                ..base_state
            };
            let row = self.rows.entry(id.clone()).or_insert_with(|| Row::new(&id));
            row.paint(n.clone(), country, self.selected.contains(&id), flags);
            if cursor.as_ref() != Some(&row.el) {
                let _ = body.insert_before(&row.el, cursor.as_deref());
            }
            cursor = row.el.next_element_sibling();
        }
        hide("empty", !self.filtered.is_empty());
        text(
            "empty",
            if !self.nodes.is_empty() {
                "没有符合当前筛选条件的节点"
            } else if self.status.refreshing {
                "正在更新节点…"
            } else {
                "暂无宽带候选，可点击「更新节点」"
            },
        );
        text(
            "pageInfo",
            &format!(
                "共 {} 个 · 第 {} / {} 页",
                count(self.filtered.len()),
                self.page + 1,
                self.pages()
            ),
        );
        disable("prev", self.page == 0);
        disable("next", self.page + 1 >= self.pages());
        self.render_selection();
    }

    fn render_selection(&self) {
        let page = self.page_ids();
        let (size, picked) = page.fold((0, 0), |(size, picked), id| {
            (size + 1, picked + usize::from(self.selected.contains(id)))
        });
        let box_ = input("selectPage");
        box_.set_checked(size > 0 && picked == size);
        box_.set_indeterminate(picked > 0 && picked < size);
        box_.set_disabled(size == 0);
        let selected = !self.selected.is_empty();
        text(
            "selectedCount",
            &format!("已选 {} 个", count(self.selected.len())),
        );
        attr(
            &by("selection"),
            "data-picked",
            if selected { "true" } else { "false" },
        );
        hide("selectedActions", !selected);
        hide("clearSelection", !selected);
        disable("selectAll", self.nodes.len() == self.selected.len());
        disable("selectFiltered", self.filtered.is_empty());
        let tcp = self
            .selected
            .iter()
            .any(|id| self.nodes.get(id).is_some_and(|node| node.selectable()));
        disable("checkSelected", !tcp || self.busy());
        disable(
            "verifySelected",
            !tcp || self.busy() || !self.status.administrator,
        );
    }

    pub fn dismiss_verify(&mut self) {
        self.dismissed
            .clone_from(&self.status.verification.finished);
        self.render_status();
        let _ = button("checkAll").focus();
    }

    fn render_status(&self) {
        let s = &self.status;
        hide("startup", true);
        hide("loginScreen", true);
        hide("app", false);
        text("total", &count(s.nodes));
        text("count", &count(s.candidates));
        text("reachable", &count(s.reachable));
        text("favCount", &format!("收藏 {}", count(s.favorites)));
        let can_copy = s.ready && !s.exit_ip.is_empty();
        text("exit", if can_copy { &s.exit_ip } else { "—" });
        hide("copyExit", !can_copy);
        let state = status_label(&s.status);
        text("state", state);
        let message = if !s.administrator && !s.management.contains(":18686/") {
            "请通过 Start.cmd 启动并允许管理员权限"
        } else if s.message == state {
            ""
        } else {
            &s.message
        };
        text("message", message);
        let dot = if s.ready {
            "dot on"
        } else if matches!(
            s.status.as_str(),
            "connecting" | "switching" | "reconnecting" | "waiting" | "verifying"
        ) {
            "dot busy"
        } else {
            "dot"
        };
        attr(&by("dot"), "class", dot);
        let setting = &s.settings;
        let policy = match setting.routing_mode.as_str() {
            "fixed_region" => "固定国家",
            "selected" => "节点切换池",
            "favorites" => "仅用收藏",
            "fixed_ip" => "固定节点",
            _ => "自动选择",
        };
        let range = if matches!(setting.routing_mode.as_str(), "fixed_region" | "auto")
            && !setting.force_country.is_empty()
        {
            format!(
                " · {}",
                region(&setting.force_country, &setting.force_country)
            )
        } else {
            String::new()
        };
        text("routingShortcut", &format!("{policy}{range}"));
        hide("routingShortcut", false);
        text(
            "deps",
            if s.openvpn && s.wintun {
                "OpenVPN 和 Wintun 已就绪。"
            } else {
                "OpenVPN 或 Wintun 未配置。"
            },
        );
        disable(
            "auto",
            !s.administrator || s.candidates == 0 || s.verification.running,
        );
        disable("disconnect", s.status == "idle" && !s.verification.running);
        disable("refresh", s.refreshing);
        text(
            "refresh",
            if s.refreshing {
                "正在更新…"
            } else {
                "更新节点"
            },
        );
        disable("checkAll", self.busy() || s.candidates == 0);
        text(
            "checkAll",
            if s.checking {
                "正在检查…"
            } else {
                "检查全部端口"
            },
        );
        let minutes = s.status_interval_seconds / 60;
        let check = if s.checking {
            format!("正在检查端口 · {} / {}", s.check_done, s.check_total)
        } else if has_date(&s.last_checked) {
            format!("上次全量检查 {}", time_of(&s.last_checked))
        } else {
            format!("自动检查间隔 {minutes} 分钟")
        };
        text("checkProgress", &check);
        text(
            "checkPolicy",
            &format!(
                "全量端口检查完成后至少间隔 {minutes} 分钟再检查。发现国家范围在下次更新时生效。"
            ),
        );
        hide("checkMeter", !s.checking);
        if s.checking {
            let meter: HtmlProgressElement = by("checkMeter").unchecked_into();
            meter.set_max(s.check_total.max(1) as f64);
            meter.set_value(s.check_done as f64);
        }
        let v = &s.verification;
        let completed = has_date(&v.finished) && v.finished != self.dismissed;
        hide("verifyProgress", !v.running && !completed);
        hide("cancelVerify", !v.running);
        hide("dismissVerify", v.running || !completed);
        if v.running || completed {
            let title = if v.running {
                "正在验证 VPN"
            } else if v.cancelled {
                "已取消验证"
            } else {
                "VPN 验证完成"
            };
            let active = if v.current.is_empty() {
                String::new()
            } else {
                format!(" · {}", v.current)
            };
            text(
                "verifySummary",
                &format!(
                    "{title} · {} / {}，成功 {}{active}",
                    v.done, v.total, v.passed
                ),
            );
        }
    }

    pub fn clear(&mut self) {
        by("rows").set_text_content(None);
        *self = Self::default();
    }
}

pub fn status_label(status: &str) -> &str {
    match status {
        "idle" => "未连接",
        "connecting" => "正在建立隧道",
        "connected" => "出口已验证连通",
        "switching" => "正在切换节点",
        "reconnecting" => "正在重连原节点",
        "waiting" => "等待重试",
        "verifying" => "正在验证 VPN",
        _ => status,
    }
}

pub fn append_option(select: &HtmlSelectElement, value: &str, label: &str) {
    let option = doc().create_element("option").expect("option");
    attr(&option, "value", value);
    option.set_text_content(Some(label));
    let _ = select.append_child(&option);
}

fn scroll_top() {
    if let Ok(Some(table)) = doc().query_selector(".tablebox") {
        table.set_scroll_top(0);
    }
}
