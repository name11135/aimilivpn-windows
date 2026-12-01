use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub struct Paths(pub PathBuf);

impl Paths {
    pub fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn prepare(&self) -> Result<()> {
        for dir in ["config", "data", "runtime/state", "logs"] {
            fs::create_dir_all(self.at(dir))?;
        }
        Ok(())
    }

    pub fn read_json<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let path = self.at(name);
        serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("无法读取 {}", path.display()))
    }

    pub fn json_or_default<T: Default + DeserializeOwned>(&self, name: &str) -> Result<T> {
        if !self.at(name).try_exists()? {
            return Ok(T::default());
        }
        self.read_json(name)
    }

    pub fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        self.write(name, &serde_json::to_vec(value)?)
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let path = self.at(name);
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().context("missing parent path")?)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

// Read a bounded suffix even when OpenVPN has been running for days.
pub fn tail(path: &Path, max_bytes: usize, limit: usize) -> Vec<String> {
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let start = size.saturating_sub(max_bytes as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity((size - start) as usize);
    if file.take(size - start).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<_> = text.lines().rev().take(limit).map(str::to_owned).collect();
    lines.reverse();
    lines
}
