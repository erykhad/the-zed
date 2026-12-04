//! The Host's socket on the tailnet address: a thin HTTP and WebSocket
//! adapter in front of [`Host::pair`] and [`Host::connect`].

use anyhow::{Context as _, Result, anyhow, bail};
use async_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, handshake::derive_accept_key, protocol::Role},
};
use futures::{AsyncReadExt as _, AsyncWriteExt as _, SinkExt as _, StreamExt as _, future};
use gpui::{AsyncApp, Context, Task, WeakEntity};
use serde_json::json;
use smol::{
    future::FutureExt as _,
    net::{TcpListener, TcpStream},
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use crate::{
    host::Host,
    pairing::{PairingError, PairingRequest},
};

/// `POST` a [`PairingRequest`] here to exchange a pairing code for a device token.
pub const PAIR_PATH: &str = "/v1/pair";
/// Upgrade to a WebSocket here, with the device token in the `Authorization`
/// header, to speak ACP.
pub const CONNECT_PATH: &str = "/v1/acp";

const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn listen(address: SocketAddr, cx: &mut Context<Host>) -> Task<()> {
    cx.spawn(async move |host, cx| {
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(error) => {
                host.update(cx, |host, cx| {
                    host.listener_failed(address, error.to_string(), cx)
                })
                .ok();
                return;
            }
        };
        let local_address = listener.local_addr().unwrap_or(address);
        if host
            .update(cx, |host, cx| host.listener_started(local_address, cx))
            .is_err()
        {
            return;
        }
        log::info!("Listening for Paired Devices on {local_address}");

        loop {
            let (stream, peer_address) = match listener.accept().await {
                Ok(accepted) => accepted,
                // A peer that gave up during the handshake doesn't make the socket unusable,
                // and stopping here would refuse every device until the next Tailscale poll.
                Err(error) if is_per_connection_error(&error) => {
                    log::debug!("Paired Devices listener skipped a connection: {error}");
                    continue;
                }
                Err(error) => {
                    host.update(cx, |host, cx| {
                        host.listener_failed(local_address, error.to_string(), cx)
                    })
                    .ok();
                    return;
                }
            };
            cx.spawn({
                let host = host.clone();
                async move |cx| {
                    if let Err(error) = handle_stream(stream, peer_address.ip(), host, cx).await {
                        log::debug!("Paired Devices request failed: {error:#}");
                    }
                }
            })
            .detach();
        }
    })
}

fn is_per_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    )
}

struct RequestHead {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    /// Bytes read after the end of the head.
    rest: Vec<u8>,
}

impl RequestHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn header_has_token(&self, name: &str, token: &str) -> bool {
        self.header(name).is_some_and(|value| {
            value
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(token))
        })
    }
}

async fn handle_stream(
    mut stream: TcpStream,
    peer_address: IpAddr,
    host: WeakEntity<Host>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let timeout = {
        let executor = cx.background_executor().clone();
        async move {
            executor.timer(REQUEST_TIMEOUT).await;
            Err(anyhow!("the request took too long"))
        }
    };
    let head = match read_head(&mut stream).or(timeout).await {
        Ok(head) => head,
        Err(error) => {
            write_error(&mut stream, 400, "bad_request", &format!("{error:#}"))
                .await
                .ok();
            return Err(error);
        }
    };

    match (head.method.as_str(), head.path.as_str()) {
        ("POST", PAIR_PATH) => handle_pairing(stream, head, peer_address, host, cx).await,
        ("GET", CONNECT_PATH) => handle_connection(stream, head, host, cx).await,
        (_, PAIR_PATH | CONNECT_PATH) => {
            write_error(
                &mut stream,
                405,
                "method_not_allowed",
                "Method not allowed.",
            )
            .await
        }
        _ => write_error(&mut stream, 404, "not_found", "Not found.").await,
    }
}

async fn read_head(stream: &mut TcpStream) -> Result<RequestHead> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let head_length = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            bail!("the connection closed before the request was complete");
        }
        buffer.extend_from_slice(&chunk[..read]);

        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&buffer)? {
            httparse::Status::Complete(head_length) => break head_length,
            httparse::Status::Partial if buffer.len() > MAX_HEAD_BYTES => {
                bail!("the request head is too large")
            }
            httparse::Status::Partial => {}
        }
    };

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&buffer[..head_length])?;
    let method = request.method.unwrap_or_default().to_string();
    let path = request.path.unwrap_or_default().to_string();
    let headers = request
        .headers
        .iter()
        .map(|header| {
            Ok((
                header.name.to_string(),
                std::str::from_utf8(header.value)
                    .context("a header isn't valid UTF-8")?
                    .to_string(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RequestHead {
        method,
        path,
        headers,
        rest: buffer.split_off(head_length),
    })
}

async fn handle_pairing(
    mut stream: TcpStream,
    head: RequestHead,
    peer_address: IpAddr,
    host: WeakEntity<Host>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let content_length = match head
        .header("Content-Length")
        .map(|value| value.trim().parse::<usize>())
    {
        Some(Ok(content_length)) if content_length <= MAX_BODY_BYTES => content_length,
        Some(Ok(_)) => {
            return write_error(
                &mut stream,
                413,
                "request_too_large",
                "The body is too large.",
            )
            .await;
        }
        _ => {
            return write_error(
                &mut stream,
                411,
                "length_required",
                "The request needs a Content-Length header.",
            )
            .await;
        }
    };

    let mut body = head.rest;
    if body.len() < content_length {
        let already_read = body.len();
        body.resize(content_length, 0);
        let executor = cx.background_executor().clone();
        stream
            .read_exact(&mut body[already_read..])
            .or(async move {
                executor.timer(REQUEST_TIMEOUT).await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the body took too long",
                ))
            })
            .await?;
    }
    body.truncate(content_length);

    let request = match serde_json::from_slice::<PairingRequest>(&body) {
        Ok(request) => request,
        Err(error) => {
            return write_error(
                &mut stream,
                400,
                "invalid_request",
                &format!("The body isn't a valid Pairing request: {error}"),
            )
            .await;
        }
    };

    let pairing = host.update(cx, |host, cx| {
        host.pair_from(request, Some(peer_address), cx)
    })?;
    match pairing.await {
        Ok(response) => write_json(&mut stream, 200, &serde_json::to_value(response)?).await,
        Err(error) => {
            let status = match &error {
                PairingError::InvalidCode => 403,
                PairingError::InvalidRequest(_) => 400,
                PairingError::Internal(_) => 500,
            };
            write_error(&mut stream, status, error.code(), &error.to_string()).await
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    head: RequestHead,
    host: WeakEntity<Host>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let is_websocket_upgrade = head.header_has_token("Connection", "upgrade")
        && head.header_has_token("Upgrade", "websocket")
        && head.header("Sec-WebSocket-Version").map(str::trim) == Some("13");
    let Some(key) = head
        .header("Sec-WebSocket-Key")
        .filter(|_| is_websocket_upgrade)
    else {
        return write_error(
            &mut stream,
            400,
            "websocket_upgrade_required",
            "Connect with a WebSocket upgrade.",
        )
        .await;
    };
    let accept_key = derive_accept_key(key.trim().as_bytes());

    // Check the token before upgrading so that a rejected device gets an
    // HTTP error it can show, rather than a closed WebSocket.
    let authorization = head.header("Authorization").map(str::to_string);
    let authenticated =
        host.read_with(cx, |host, _| host.authenticate(authorization.as_deref()))?;
    if let Err(rejection) = authenticated {
        return write_error(&mut stream, 401, "unauthorized", &rejection.to_string()).await;
    }

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept_key}\r\n\r\n"
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;

    let websocket =
        WebSocketStream::from_partially_read(stream, head.rest, Role::Server, None).await;
    let (sink, messages) = websocket.split();
    let outgoing = sink
        .sink_map_err(io::Error::other)
        .with(|line: String| future::ready(Ok::<_, io::Error>(Message::text(line))));
    let incoming = messages.filter_map(|message| {
        future::ready(match message {
            Ok(Message::Text(text)) => Some(Ok(text.as_str().to_string())),
            Ok(Message::Binary(_)) => Some(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACP messages must be sent as text frames",
            ))),
            // tungstenite answers pings and closes by itself.
            Ok(_) => None,
            Err(error) => Some(Err(io::Error::other(error))),
        })
    });
    let transport = agent_client_protocol::Lines::new(outgoing, incoming);

    host.update(cx, |host, cx| {
        host.connect(authorization.as_deref(), transport, cx)
    })?
    .map_err(|rejection| anyhow!(rejection))?;
    Ok(())
}

async fn write_error(stream: &mut TcpStream, status: u16, code: &str, message: &str) -> Result<()> {
    write_json(
        stream,
        status,
        &json!({ "error": { "code": code, "message": message } }),
    )
    .await
}

async fn write_json(stream: &mut TcpStream, status: u16, body: &serde_json::Value) -> Result<()> {
    let body = serde_json::to_vec(body)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_per_connection_accept_errors_keep_the_listener_running() {
        for kind in [
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::Interrupted,
        ] {
            assert!(is_per_connection_error(&io::Error::from(kind)), "{kind:?}");
        }
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
            assert!(!is_per_connection_error(&io::Error::from(kind)), "{kind:?}");
        }
    }
}
