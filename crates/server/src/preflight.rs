use crate::catalog::StoredNode;
use aimili_model::{RESPONSIVE, UPSTREAM};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

pub async fn probe(node: &StoredNode, limit: Duration) -> Result<(&'static str, u64)> {
    timeout(limit, exchange(node, UPSTREAM)).await?
}

async fn exchange(node: &StoredNode, upstream: &str) -> Result<(&'static str, u64)> {
    use std::net::Ipv4Addr;
    ensure!(node.view.protocol == "tcp", "前置传输仅支持 TCP VPN");
    let ip: Ipv4Addr = node.view.ip.parse()?;
    let target = format!("{ip}:{}", node.view.port);
    let started = Instant::now();
    let mut stream = BufReader::new(TcpStream::connect(upstream).await?);
    stream
        .get_mut()
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await?;
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        ensure!(header.len() < 16 * 1024, "前置代理返回的头过长");
        header.push(stream.read_u8().await?);
    }
    let status = std::str::from_utf8(&header)?
        .split_ascii_whitespace()
        .nth(1);
    ensure!(status == Some("200"), "内置 Mihomo CONNECT 失败");
    if node.config.contains("<tls-auth>") || node.config.contains("<tls-crypt>") {
        return Ok(("transport-accepted", 0));
    }
    let mut request = [0; 16];
    request[1] = 14;
    request[2] = 7 << 3;
    getrandom::fill(&mut request[3..11]).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    stream.get_mut().write_all(&request).await?;
    let length = stream.read_u16().await? as usize;
    ensure!(
        (26..=2048).contains(&length),
        "远端未返回有效 OpenVPN 控制响应"
    );
    let mut reply = vec![0; length];
    stream.read_exact(&mut reply).await?;
    let offset = 10 + 4 * usize::from(reply[9]);
    ensure!(
        reply[0] >> 3 == 8
            && reply[9] > 0
            && length >= offset + 12
            && reply[offset..offset + 8] == request[3..11],
        "远端 OpenVPN 响应未确认本次检查"
    );
    Ok((RESPONSIVE, started.elapsed().as_millis() as u64 + 1))
}
