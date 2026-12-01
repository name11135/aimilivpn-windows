use crate::{discovery::IpInfo, platform::pin_socket};
use aimili_model::CANDIDATE;
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use hickory_proto::{
    op::{Message, MessageType, Query, ResponseCode},
    rr::{Name, RData, RecordType},
};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, StatusCode, Uri, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream, UdpSocket},
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use tokio_util::sync::CancellationToken;

pub struct BoundTun {
    pub index: u32,
    source: Ipv4Addr,
    dns: Vec<Ipv4Addr>,
    cache: Mutex<HashMap<String, DnsAnswer>>,
    pub closed: CancellationToken,
}

struct DnsAnswer {
    expires: Instant,
    addresses: Vec<Ipv4Addr>,
}

impl BoundTun {
    pub fn new(index: u32, source: Ipv4Addr, dns: Vec<Ipv4Addr>) -> Self {
        Self {
            index,
            source,
            dns,
            cache: Mutex::new(HashMap::new()),
            closed: CancellationToken::new(),
        }
    }

    fn socket(&self, kind: Type, protocol: Protocol) -> Result<Socket> {
        ensure!(
            self.index != 0 && !self.closed.is_cancelled(),
            "VPN 未就绪，已阻止直连"
        );
        let socket = Socket::new(Domain::IPV4, kind, Some(protocol))?;
        pin_socket(&socket, self.index)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::from((self.source, 0)).into())?;
        Ok(socket)
    }

    async fn tcp(&self, ip: Ipv4Addr, port: u16) -> Result<TcpStream> {
        let socket = TcpSocket::from_std_stream(self.socket(Type::STREAM, Protocol::TCP)?.into());
        let stream = socket.connect((ip, port).into()).await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    async fn dns_query(&self, peer: Ipv4Addr, host: &Name) -> Result<DnsAnswer> {
        let mut raw = [0; 2];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let id = u16::from_be_bytes(raw);
        let mut query = Message::new();
        query
            .set_id(id)
            .set_recursion_desired(true)
            .add_query(Query::query(host.clone(), RecordType::A));
        let packet = query.to_vec()?;
        let socket = UdpSocket::from_std(self.socket(Type::DGRAM, Protocol::UDP)?.into())?;
        socket.connect((peer, 53)).await?;
        socket.send(&packet).await?;
        let mut answer = [0; 4096];
        let received = socket.recv(&mut answer).await?;
        let mut response = Message::from_vec(&answer[..received])?;
        if response.truncated() {
            let mut connection = self.tcp(peer, 53).await?;
            connection.write_u16(packet.len() as u16).await?;
            connection.write_all(&packet).await?;
            let length = connection.read_u16().await? as usize;
            let mut buffer = vec![0; length];
            connection.read_exact(&mut buffer).await?;
            response = Message::from_vec(&buffer)?;
        }
        ensure!(
            response.id() == id
                && response.message_type() == MessageType::Response
                && response.response_code() == ResponseCode::NoError
                && response.queries() == query.queries(),
            "隧道 DNS 未返回有效应答"
        );
        let mut ttl = 180;
        let addresses: Vec<_> = response
            .answers()
            .iter()
            .filter_map(|r| {
                if let RData::A(address) = r.data() {
                    ttl = ttl.min(r.ttl());
                    Some(address.0)
                } else {
                    None
                }
            })
            .take(8)
            .collect();
        ensure!(!addresses.is_empty(), "隧道 DNS 没有对应 IPv4 地址");
        Ok(DnsAnswer {
            expires: Instant::now() + Duration::from_secs(ttl as u64),
            addresses,
        })
    }

    async fn resolve(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        if let Ok(address) = host.parse::<Ipv4Addr>() {
            return Ok(vec![address]);
        }
        if let Some(entry) = self
            .cache
            .lock()
            .get(host)
            .filter(|entry| entry.expires > Instant::now())
        {
            return Ok(entry.addresses.clone());
        }
        let mut name = Name::from_ascii(host).context("无效的目标域名")?;
        name.set_fqdn(true);
        let mut last_error = anyhow::anyhow!("隧道 DNS 不可用");
        for &server in &self.dns {
            match timeout(Duration::from_millis(1300), self.dns_query(server, &name)).await {
                Ok(Ok(entry)) => {
                    let addresses = entry.addresses.clone();
                    let mut cache = self.cache.lock();
                    if cache.len() >= 1024 {
                        cache.clear();
                    }
                    cache.insert(host.into(), entry);
                    return Ok(addresses);
                }
                Ok(Err(e)) => last_error = e,
                Err(_) => (),
            }
        }
        Err(last_error).context(format!("无法通过 Aimili 隧道解析 {host}"))
    }

    pub async fn dial(&self, host: &str, port: u16) -> Result<TcpStream> {
        tokio::select! {
            _ = self.closed.cancelled() => bail!("VPN 已切换"),
            result = timeout(Duration::from_secs(9), async {
                let addresses = self.resolve(host).await?;
                let mut attempts = addresses.into_iter().enumerate().map(|(i, address)| async move {
                    if i > 0 { tokio::time::sleep(Duration::from_millis(200 * i as u64)).await; }
                    self.tcp(address, port).await
                }).collect::<FuturesUnordered<_>>();
                let mut last = anyhow::anyhow!("无可用隧道路由");
                while let Some(result) = attempts.next().await {
                    match result { Ok(stream) => return Ok(stream), Err(err) => last = err }
                }
                Err(last)
            }) => result.context("连接目标超时")?,
        }
    }

    async fn get(&self, target: &str, limit: usize) -> Result<(StatusCode, Bytes)> {
        let uri: Uri = target.parse()?;
        let host = uri.host().context("无效出口检测地址")?;
        let secure = uri.scheme_str() == Some("https");
        let stream = self
            .dial(
                host,
                uri.port_u16().unwrap_or(if secure { 443 } else { 80 }),
            )
            .await?;
        let req = Request::builder()
            .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
            .header("Host", host)
            .header("Connection", "close")
            .body(Empty::<Bytes>::new())?;
        if secure {
            let tls = tls_connector()
                .connect(ServerName::try_from(host.to_owned())?, stream)
                .await?;
            request(tls, req, limit).await
        } else {
            request(stream, req, limit).await
        }
    }

    pub async fn public_exit(&self) -> Result<Ipv4Addr> {
        let mut probes = [
            "https://api.ipify.org",
            "https://api4.ipify.org",
            "https://checkip.amazonaws.com",
        ]
        .into_iter()
        .map(|url| async move {
            let (status, bytes) = timeout(Duration::from_secs(8), self.get(url, 256)).await??;
            ensure!(status == StatusCode::OK, "出口服务返回 {status}");
            let address: IpAddr = std::str::from_utf8(&bytes)?.trim().parse()?;
            match address {
                IpAddr::V4(ip) => Ok(ip),
                IpAddr::V6(_) => bail!("出口不是 IPv4"),
            }
        })
        .collect::<FuturesUnordered<_>>();
        let mut last = anyhow::anyhow!("无 IPv4 出口响应");
        while let Some(result) = probes.next().await {
            match result {
                Ok(ip) => return Ok(ip),
                Err(error) => last = error,
            }
        }
        Err(last).context("隧道已建立，出口测试失败")
    }

    pub async fn classify(&self, ip: Ipv4Addr) -> Result<IpInfo> {
        let (status, bytes) = timeout(Duration::from_secs(9), self.get(&format!("http://ip-api.com/json/{ip}?fields=status,query,country,countryCode,isp,org,mobile,hosting"), 8192)).await??;
        ensure!(status == StatusCode::OK, "出口归属服务返回 {status}");
        let meta: IpInfo = serde_json::from_slice(&bytes)?;
        ensure!(
            meta.query == ip.to_string() && meta.classification() == CANDIDATE,
            "出口无法确认为固定宽带候选"
        );
        Ok(meta)
    }

    pub async fn healthy(&self) -> bool {
        let mut probes = [
            "https://www.gstatic.com/generate_204",
            "https://cp.cloudflare.com/generate_204",
        ]
        .into_iter()
        .map(|url| async move {
            matches!(
                timeout(Duration::from_secs(7), self.get(url, 1024)).await,
                Ok(Ok((StatusCode::NO_CONTENT, _)))
            )
        })
        .collect::<FuturesUnordered<_>>();
        while let Some(ok) = probes.next().await {
            if ok {
                return true;
            }
        }
        false
    }
}

fn tls_connector() -> TlsConnector {
    static CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let roots: RootCertStore = webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect();
            TlsConnector::from(Arc::new(
                ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            ))
        })
        .clone()
}

async fn request<I: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
    io: I,
    req: Request<Empty<Bytes>>,
    limit: usize,
) -> Result<(StatusCode, Bytes)> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await?;
    let connection = tokio::spawn(connection);
    let result = async {
        let response = sender.send_request(req).await?;
        let status = response.status();
        let bytes = Limited::new(response.into_body(), limit)
            .collect()
            .await
            .map_err(|err| anyhow::anyhow!(err))?
            .to_bytes();
        Ok((status, bytes))
    }
    .await;
    connection.abort();
    result
}
