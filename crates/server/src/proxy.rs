use crate::{App, bound::BoundTun};
use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Uri, Version,
    body::{Bytes, Incoming},
    client, header, server,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

const HANDSHAKE: Duration = Duration::from_secs(15);
type ResponseBody = UnsyncBoxBody<Bytes, hyper::Error>;

pub async fn serve(app: Arc<App>, listener: TcpListener) {
    let slots = Arc::new(Semaphore::new(256));
    loop {
        let accepted = tokio::select! { _ = app.stop.cancelled() => break, result = listener.accept() => result };
        let Ok((stream, _)) = accepted else { break };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            tokio::select! { _ = app.stop.cancelled() => (), _ = handle(&app, stream, Arc::new(permit)) => () }
        });
    }
}

async fn handle(
    app: &Arc<App>,
    mut stream: TcpStream,
    slot: Arc<OwnedSemaphorePermit>,
) -> Result<()> {
    let mut first = [0];
    ensure!(
        timeout(HANDSHAKE, stream.peek(&mut first)).await?? == 1,
        "连接未提供数据"
    );
    if first[0] == 5 {
        let (route, mut remote) = timeout(HANDSHAKE, socks(app, &mut stream)).await??;
        tokio::select! { _ = route.closed.cancelled() => (), _ = copy_bidirectional(&mut stream, &mut remote) => () }
    } else {
        let service = service_fn(move |req| {
            let app = app.clone();
            let slot = slot.clone();
            async move {
                let response = match http_request(&app, req, slot).await {
                    Ok(res) => res,
                    Err(err) => error(&err),
                };
                Ok::<_, Infallible>(response)
            }
        });
        server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HANDSHAKE)
            .max_buf_size(32 * 1024)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await?;
    }
    Ok(())
}

async fn socks(app: &App, input: &mut TcpStream) -> Result<(Arc<BoundTun>, TcpStream)> {
    let version = input.read_u8().await?;
    let n = input.read_u8().await?;
    ensure!(version == 5 && n != 0, "无效 SOCKS5 握手");
    let mut methods = vec![0; n.into()];
    input.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        input.write_all(&[5, 255]).await?;
        anyhow::bail!("没有支持的 SOCKS5 认证方式");
    }
    input.write_all(&[5, 0]).await?;
    let mut header = [0; 4];
    input.read_exact(&mut header).await?;
    ensure!(header[0] == 5 && header[2] == 0, "无效 SOCKS5 请求");
    if header[1] != 1 {
        socks_result(input, 7).await?;
        anyhow::bail!("仅支持 SOCKS5 TCP CONNECT");
    }
    let host = match header[3] {
        1 => {
            let mut ip = [0; 4];
            input.read_exact(&mut ip).await?;
            Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let len = input.read_u8().await?;
            let mut name = vec![0; len.into()];
            input.read_exact(&mut name).await?;
            String::from_utf8(name)?
        }
        _ => {
            socks_result(input, 8).await?;
            anyhow::bail!("仅支持 IPv4 或域名");
        }
    };
    let port = input.read_u16().await?;
    if port == 0 || host.is_empty() {
        socks_result(input, 1).await?;
        anyhow::bail!("无效目标端口或域名");
    }
    let result = dial(app, &host, port).await;
    socks_result(input, if result.is_ok() { 0 } else { 5 }).await?;
    result
}

async fn socks_result(stream: &mut TcpStream, status: u8) -> Result<()> {
    stream
        .write_all(&[5, status, 0, 1, 0, 0, 0, 0, 0, 0])
        .await?;
    Ok(())
}

async fn dial(app: &App, host: &str, port: u16) -> Result<(Arc<BoundTun>, TcpStream)> {
    let route = app.route.read().clone().context("VPN 未就绪，已阻止直连")?;
    let stream = route.dial(host, port).await?;
    ensure!(!route.closed.is_cancelled(), "VPN 已切换");
    Ok((route, stream))
}

async fn http_request(
    app: &App,
    mut req: Request<Incoming>,
    slot: Arc<OwnedSemaphorePermit>,
) -> Result<Response<ResponseBody>> {
    let connect = req.method() == Method::CONNECT;
    let authority = req.uri().authority().cloned().context("需要代理目标地址")?;
    ensure!(
        connect || req.uri().scheme_str() == Some("http"),
        "普通 HTTP 请求需要完整 URL"
    );
    let port = if connect {
        authority.port_u16().context("CONNECT 需要端口")?
    } else {
        authority.port_u16().unwrap_or(80)
    };
    ensure!(port != 0, "无效目标端口");
    let (route, remote) = dial(app, authority.host(), port).await?;
    if connect {
        let upgrade = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            let _slot = slot;
            let mut remote = remote;
            tokio::select! {
                _ = route.closed.cancelled() => (),
                _ = async {
                    if let Ok(Ok(upgraded)) = timeout(HANDSHAKE, upgrade).await {
                        let _ = copy_bidirectional(&mut TokioIo::new(upgraded), &mut remote).await;
                    }
                } => (),
            }
        });
        return Ok(Response::new(body(Bytes::new())));
    }
    let uri: Uri = req
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .parse()?;
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    strip_headers(req.headers_mut());
    req.headers_mut()
        .insert(header::HOST, authority.as_str().parse()?);
    req.headers_mut().insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
    let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(remote)).await?;
    let closed = route.closed.clone();
    let task = tokio::spawn(async move {
        tokio::select! { _ = closed.cancelled() => (), _ = connection => () }
    });
    let mut response = match timeout(Duration::from_secs(20), sender.send_request(req)).await {
        Ok(Ok(response)) => response,
        other => {
            task.abort();
            return Err(other.err().map_or_else(
                || anyhow::anyhow!("目标 HTTP 连接失败"),
                |e| anyhow::anyhow!(e),
            ));
        }
    };
    strip_headers(response.headers_mut());
    Ok(response.map(BodyExt::boxed_unsync))
}

fn strip_headers(headers: &mut header::HeaderMap) {
    let names: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|v| header::HeaderName::from_bytes(v.trim().as_bytes()).ok())
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "proxy-authorization",
        "proxy-authenticate",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn body(bytes: Bytes) -> ResponseBody {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}
fn error(err: &anyhow::Error) -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(body(Bytes::from(format!("Aimili 代理不可用: {err}\n"))))
        .expect("static HTTP response")
}
