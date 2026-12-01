use crate::storage::Paths;
use anyhow::{Context, Result, ensure};
use parking_lot::RwLock;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
};
use subtle::ConstantTimeEq;

const LOGIN: &str = "config/Login.txt";
const REMEMBERED: &str = "data/browser-sessions.json";

pub struct Auth {
    paths: Paths,
    pub control: String,
    inner: RwLock<Sessions>,
}

struct Sessions {
    user: String,
    password: String,
    persistent: BTreeMap<String, Value>,
    temporary: HashSet<String>,
}

pub fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|err| anyhow::anyhow!(err.to_string()))?;
    Ok(hex::encode(bytes))
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

impl Auth {
    pub fn load(paths: &Paths, url: &str) -> Result<Self> {
        if !paths.at(LOGIN).try_exists()? {
            let password = secret()?;
            paths.write(LOGIN, login_text(url, "admin", &password).as_bytes())?;
        }
        let text = fs::read_to_string(paths.at(LOGIN)).context("无法读取管理账号")?;
        let value = |key: &str| {
            text.trim_start_matches('\u{feff}')
                .lines()
                .find_map(|line| line.trim().strip_prefix(key))
                .map(str::trim)
        };
        let user = value("Username:").unwrap_or("admin").to_owned();
        let password = value("Password:")
            .filter(|p| !p.is_empty())
            .context("管理账号缺少密码")?
            .to_owned();
        let persistent = paths.json_or_default(REMEMBERED)?;
        Ok(Self {
            paths: paths.clone(),
            control: secret()?,
            inner: RwLock::new(Sessions {
                user,
                password,
                persistent,
                temporary: HashSet::new(),
            }),
        })
    }

    pub fn username(&self) -> String {
        self.inner.read().user.clone()
    }

    pub fn authorized(&self, token: &str) -> bool {
        if token.len() != 64 {
            return false;
        }
        if token.as_bytes().ct_eq(self.control.as_bytes()).into() {
            return true;
        }
        let digest = digest(token);
        let store = self.inner.read();
        store.temporary.contains(&digest) || store.persistent.contains_key(&digest)
    }

    pub fn login(
        &self,
        user: &str,
        password: &str,
        remember: Option<bool>,
    ) -> Result<Option<String>> {
        let mut store = self.inner.write();
        if user != store.user || !bool::from(password.as_bytes().ct_eq(store.password.as_bytes())) {
            return Ok(None);
        }
        // Old local callers that omit the option still receive the control
        // credential. The web app always opts into per-browser credentials.
        let Some(remember) = remember else {
            return Ok(Some(self.control.clone()));
        };
        let token = secret()?;
        let digest = digest(&token);
        if remember {
            let mut next = store.persistent.clone();
            next.insert(digest, json!({}));
            self.paths.write_json(REMEMBERED, &next)?;
            store.persistent = next;
        } else {
            store.temporary.insert(digest);
        }
        Ok(Some(token))
    }

    pub fn logout(&self, token: &str) -> Result<()> {
        let digest = digest(token);
        let mut store = self.inner.write();
        if store.persistent.contains_key(&digest) {
            let mut next = store.persistent.clone();
            next.remove(&digest);
            self.paths.write_json(REMEMBERED, &next)?;
            store.persistent = next;
        }
        store.temporary.remove(&digest);
        Ok(())
    }

    pub fn change(&self, user: &str, current: &str, password: &str, url: &str) -> Result<bool> {
        let mut store = self.inner.write();
        if !bool::from(current.as_bytes().ct_eq(store.password.as_bytes())) {
            return Ok(false);
        }
        let user = user.trim();
        ensure!(
            !user.is_empty()
                && user.len() <= 64
                && (8..=128).contains(&password.len())
                && !user.contains(['\r', '\n'])
                && !password.contains(['\r', '\n'])
                && password == password.trim(),
            "用户名或新密码格式不正确"
        );
        if !store.persistent.is_empty() {
            self.paths.write_json(REMEMBERED, &json!({}))?;
            store.persistent.clear();
        }
        self.paths
            .write(LOGIN, login_text(url, user, password).as_bytes())?;
        store.temporary.clear();
        store.user = user.into();
        store.password = password.into();
        Ok(true)
    }
}

fn login_text(url: &str, user: &str, password: &str) -> String {
    format!("Management URL: {url}\nUsername: {user}\nPassword: {password}\n")
}
