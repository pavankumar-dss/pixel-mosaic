//! One mosaic per WebSocket connection: `begin_request`, two images in, a header, the particles
//! and `complete` out. The frames are specified in ARCHITECTURE.md §5.

use crate::App;
use crate::admission::rate_limit_key;
use crate::mosaic::{self, Error, Mosaic};
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::time::timeout;

const MAGIC: u32 = 0x4D4F_5302;
const PROTOCOL_VERSION: u32 = 1;
const CHUNK_BYTES: usize = 256 * 1024;
const MAX_TEXT_BYTES: usize = 8192;
const SEND_LIMIT: Duration = Duration::from_secs(30);
const CLOSE_LIMIT: Duration = Duration::from_secs(5);
const FORMATS: [&str; 3] = ["image/jpeg", "image/png", "image/webp"];

/// Why a connection ends early.
enum End {
    /// Tell the client in a JSON frame, then close normally.
    Say(Value),
    Close(u16, &'static str),
    Gone,
}

fn error(reason: &str) -> End {
    End::Say(json!({"type": "error", "reason": reason}))
}

pub async fn serve(mut socket: WebSocket, app: Arc<App>, client: Option<String>) {
    let result = match client {
        Some(client) if !app.limiter.allow(client.clone(), Instant::now()) => {
            eprintln!("{client}: rate limit exceeded");
            Err(End::Close(1008, "rate_limit_exceeded"))
        }
        _ => run(&mut socket, &app).await,
    };
    let (code, reason) = match result {
        Ok(()) => (1000, ""),
        Err(End::Close(code, reason)) => (code, reason),
        Err(End::Say(message)) => match send_json(&mut socket, message).await {
            Ok(()) => (1000, ""),
            Err(_) => return,
        },
        Err(End::Gone) => return,
    };
    // Read until the client's own close: hanging up on unread data would discard our last frames.
    let _ = timeout(CLOSE_LIMIT, async {
        let close = CloseFrame { code, reason: reason.into() };
        if socket.send(Message::Close(Some(close))).await.is_ok() {
            while let Some(Ok(_)) = socket.recv().await {}
        }
    })
    .await;
}

async fn run(socket: &mut WebSocket, app: &Arc<App>) -> Result<(), End> {
    match receive(socket).await? {
        Message::Text(text) if text.len() > MAX_TEXT_BYTES => return Err(End::Close(1009, "message_too_big")),
        Message::Text(text) => check_begin(&text, app.max_image_bytes).map_err(error)?,
        _ => return Err(unexpected_binary()),
    }
    send_json(socket, json!({"type": "accepted", "request_id": uuid::Uuid::new_v4().to_string()})).await?;
    let source = receive_image(socket).await?;
    let target = receive_image(socket).await?;

    let Some(mut ticket) = app.queue.enter() else {
        return Err(End::Say(json!({"type": "rejected", "reason": "queue_full"})));
    };
    let mut shown = 0;
    loop {
        let position = ticket.position();
        if position == 0 {
            break;
        }
        if position != shown {
            send_json(socket, json!({"type": "queued", "position": position})).await?;
            shown = position;
        }
        tokio::select! {
            () = ticket.moved() => {}
            message = receive(socket) => return Err(unexpected(message?)),
        }
    }

    send_json(socket, json!({"type": "processing"})).await?;
    let work = tokio::task::spawn_blocking({
        let app = app.clone();
        move || {
            // The slot is held until the work ends, even if the client leaves first.
            let _ticket = ticket;
            mosaic::build(&app.model, &source, &target, app.max_pixels)
        }
    });
    let built = tokio::select! {
        built = work => built.unwrap_or_else(|panic| Err(Error::Internal(panic.to_string()))),
        message = receive(socket) => return Err(unexpected(message?)),
    };
    let mosaic = built.map_err(|e| match e {
        Error::BadImage(why) => {
            eprintln!("rejected image: {why}");
            error("invalid_image")
        }
        Error::Internal(why) => {
            eprintln!("processing failed: {why}");
            error("processing_failed")
        }
    })?;
    app.processed.fetch_add(1, Ordering::Relaxed);

    stream(socket, app, mosaic).await?;
    // The client closes once it has everything.
    Err(unexpected(receive(socket).await?))
}

fn check_begin(text: &str, max_image_bytes: usize) -> Result<(), &'static str> {
    let begin: Value = serde_json::from_str(text).map_err(|_| "invalid_json")?;
    let size_ok = |field: &str| begin[field].as_u64().is_some_and(|n| (1..=max_image_bytes as u64).contains(&n));
    let format_ok = |field: &str| begin[field].as_str().is_some_and(|f| FORMATS.contains(&f));
    if begin["type"] != "begin_request" {
        Err("expected_begin_request")
    } else if !size_ok("source_bytes") {
        Err("source_too_large")
    } else if !size_ok("target_bytes") {
        Err("target_too_large")
    } else if !format_ok("source_format") {
        Err("unsupported_source_format")
    } else if !format_ok("target_format") {
        Err("unsupported_target_format")
    } else {
        Ok(())
    }
}

async fn stream(socket: &mut WebSocket, app: &App, mosaic: Mosaic) -> Result<(), End> {
    let _permit = app.streams.acquire().await.expect("never closed");
    let count = mosaic.payload.len() / mosaic::BYTES_PER_PARTICLE;
    let ((src_w, src_h), (tgt_w, tgt_h)) = (mosaic.source_size, mosaic.target_size);
    let header = [MAGIC, PROTOCOL_VERSION, count as u32, src_w as u32, src_h as u32, tgt_w as u32, tgt_h as u32, 0];
    send(socket, Message::Binary(header.iter().flat_map(|n| n.to_be_bytes()).collect())).await?;

    let mut payload = Bytes::from(mosaic.payload);
    while !payload.is_empty() {
        let chunk = payload.split_to(CHUNK_BYTES.min(payload.len()));
        send(socket, Message::Binary(chunk)).await?;
    }
    send_json(socket, json!({"type": "complete", "particle_count": count})).await
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<(), End> {
    match timeout(SEND_LIMIT, socket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(End::Gone),
    }
}

async fn send_json(socket: &mut WebSocket, message: Value) -> Result<(), End> {
    send(socket, Message::Text(message.to_string().into())).await
}

/// The next text or binary message.
async fn receive(socket: &mut WebSocket) -> Result<Message, End> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(End::Gone),
            Some(Ok(message)) => return Ok(message),
        }
    }
}

async fn receive_image(socket: &mut WebSocket) -> Result<Bytes, End> {
    match receive(socket).await? {
        Message::Binary(bytes) => Ok(bytes),
        other => Err(unexpected(other)),
    }
}

fn unexpected(message: Message) -> End {
    match message {
        Message::Text(_) => error("unexpected_message"),
        _ => unexpected_binary(),
    }
}

fn unexpected_binary() -> End {
    End::Close(1002, "unexpected_binary")
}

/// Who to rate-limit. `X-Forwarded-For` is only trusted as far as our own proxies append to it.
pub fn client_key(peer: IpAddr, headers: &HeaderMap, trusted_hops: usize) -> Option<String> {
    if trusted_hops == 0 {
        return Some(rate_limit_key(peer));
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|hop| !hop.is_empty())
        .collect();
    let client = hops.get(hops.len().saturating_sub(trusted_hops)).map(ToString::to_string);
    if client.is_none() {
        eprintln!("no X-Forwarded-For from {peer}; skipping rate limit");
    }
    client
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_request_is_validated() {
        let begin = |source_bytes: Value, target_format: &str| {
            let text = json!({"type": "begin_request", "source_bytes": source_bytes, "target_bytes": 5,
                "source_format": "image/png", "target_format": target_format});
            check_begin(&text.to_string(), 100)
        };
        assert_eq!(begin(json!(100), "image/webp"), Ok(()));
        for bad in [json!(0), json!(-1), json!(101), json!(null)] {
            assert_eq!(begin(bad, "image/webp"), Err("source_too_large"));
        }
        assert_eq!(begin(json!(1), "image/gif"), Err("unsupported_target_format"));
        assert_eq!(check_begin("{", 100), Err("invalid_json"));
        assert_eq!(check_begin("[]", 100), Err("expected_begin_request"));
    }

    #[test]
    fn forwarded_header_is_trusted_only_as_far_as_our_proxies() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "6.6.6.6, 1.1.1.1".parse().unwrap());
        headers.append("x-forwarded-for", "2.2.2.2".parse().unwrap());
        let key = |hops| client_key("9.9.9.9".parse().unwrap(), &headers, hops).unwrap();
        assert_eq!([key(0), key(1), key(2), key(9)], ["9.9.9.9", "2.2.2.2", "1.1.1.1", "6.6.6.6"]);
        assert_eq!(client_key("9.9.9.9".parse().unwrap(), &HeaderMap::new(), 1), None);
    }
}
