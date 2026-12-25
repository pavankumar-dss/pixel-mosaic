//! End to end: a real server on a free port, driven by a WebSocket client.

use super::*;
use crate::decode::tests::encode;
use futures_util::{SinkExt, StreamExt};
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start(configure: impl FnOnce(&mut App)) -> (u16, Arc<App>) {
    let mut app = App::from_env();
    configure(&mut app);
    let app = Arc::new(app);
    let listener = listen(0).unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve(listener, app.clone()));
    (port, app)
}

/// A shape on white, so the model has a subject to find.
fn picture(side: u32, colour: [u8; 3]) -> Vec<u8> {
    let inside = side / 4..side * 3 / 4;
    let image = RgbImage::from_fn(side, side, |x, y| {
        Rgb(if inside.contains(&x) && inside.contains(&y) { colour } else { [255; 3] })
    });
    encode(image, ImageFormat::Png)
}

async fn connect(port: u16) -> Client {
    connect_async(format!("ws://localhost:{port}/ws/mosaic")).await.unwrap().0
}

async fn next(client: &mut Client) -> Message {
    tokio::time::timeout(Duration::from_secs(60), client.next()).await.expect("server went quiet").unwrap().unwrap()
}

async fn next_json(client: &mut Client) -> Value {
    serde_json::from_str(next(client).await.to_text().unwrap()).unwrap()
}

async fn close_code(client: &mut Client) -> u16 {
    match next(client).await {
        Message::Close(Some(frame)) => frame.code.into(),
        other => panic!("expected a close, got {other:?}"),
    }
}

/// Everything up to the server's first answer about the queue.
async fn submit(client: &mut Client, source: &[u8], target: &[u8]) -> Value {
    let begin = json!({"type": "begin_request", "source_bytes": source.len(), "target_bytes": target.len(),
        "source_format": "image/png", "target_format": "image/png"});
    client.send(Message::text(begin.to_string())).await.unwrap();
    assert_eq!(next_json(client).await["type"], "accepted");
    client.send(Message::binary(source.to_vec())).await.unwrap();
    client.send(Message::binary(target.to_vec())).await.unwrap();
    next_json(client).await
}

async fn http_get(port: u16, path: &str, headers: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test(flavor = "multi_thread")]
async fn full_round_trip() {
    let (port, _) = start(|app| app.admin_token = "test-token".into()).await;
    let mut client = connect(port).await;
    assert_eq!(submit(&mut client, &picture(96, [255, 0, 0]), &picture(300, [0, 0, 255])).await["type"], "processing");

    let header = next(&mut client).await.into_data();
    let fields: Vec<u32> = header.chunks(4).map(|b| u32::from_be_bytes(b.try_into().unwrap())).collect();
    assert_eq!(fields, [0x4D4F_5302, 1, 90_000, 96, 96, 300, 300, 0]);

    let mut chunks = Vec::new();
    let complete = loop {
        match next(&mut client).await {
            Message::Binary(chunk) => chunks.push(chunk.len()),
            other => break serde_json::from_str::<Value>(other.to_text().unwrap()).unwrap(),
        }
    };
    assert_eq!(chunks, [262_144, 262_144, 630_000 - 2 * 262_144]);
    assert_eq!(complete, json!({"type": "complete", "particle_count": 90_000}));

    assert!(http_get(port, "/admin/stats", "").await.starts_with("HTTP/1.1 404"));
    assert!(http_get(port, "/admin/stats", "X-Admin-Token: nope\r\n").await.starts_with("HTTP/1.1 404"));
    let stats = http_get(port, "/admin/stats", "X-Admin-Token: test-token\r\n").await;
    assert!(stats.starts_with("HTTP/1.1 200") && stats.contains(r#""processed":1"#), "{stats}");
}

#[tokio::test(flavor = "multi_thread")]
async fn line_moves_fills_and_survives_disconnects() {
    let (port, app) = start(|app| app.queue = Queue::new(1, 2)).await;
    let (small, slot) = (picture(64, [255, 0, 0]), app.queue.enter().unwrap());

    let (mut leaver, mut stayer, mut refused) = (connect(port).await, connect(port).await, connect(port).await);
    assert_eq!(submit(&mut leaver, &small, &small).await, json!({"type": "queued", "position": 1}));
    assert_eq!(submit(&mut stayer, &small, &small).await, json!({"type": "queued", "position": 2}));
    assert_eq!(submit(&mut refused, &small, &small).await, json!({"type": "rejected", "reason": "queue_full"}));
    assert_eq!(close_code(&mut refused).await, 1000);

    drop(leaver);
    assert_eq!(next_json(&mut stayer).await, json!({"type": "queued", "position": 1}));
    drop(slot);
    assert_eq!(next_json(&mut stayer).await["type"], "processing");

    // Leaving mid-processing must still hand the slot on.
    drop(stayer);
    let mut last = connect(port).await;
    let mut status = submit(&mut last, &small, &small).await;
    while status["type"] == "queued" {
        status = next_json(&mut last).await;
    }
    assert_eq!(status["type"], "processing");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_clients_are_told_why() {
    let (port, _) = start(|app| app.limiter = RateLimiter::new(4)).await;

    let mut client = connect(port).await;
    submit(&mut client, b"not an image", &picture(64, [0, 255, 0])).await;
    assert_eq!(next_json(&mut client).await, json!({"type": "error", "reason": "invalid_image"}));
    assert_eq!(close_code(&mut client).await, 1000);

    let mut client = connect(port).await;
    client.send(Message::text("{")).await.unwrap();
    assert_eq!(next_json(&mut client).await, json!({"type": "error", "reason": "invalid_json"}));

    let mut client = connect(port).await;
    client.send(Message::binary(vec![0])).await.unwrap();
    assert_eq!(close_code(&mut client).await, 1002);

    let mut client = connect(port).await;
    client.send(Message::text(" ".repeat(9000))).await.unwrap();
    assert_eq!(close_code(&mut client).await, 1009);

    assert_eq!(close_code(&mut connect(port).await).await, 1008, "fifth connection in the hour");
}

#[tokio::test(flavor = "multi_thread")]
async fn origins_are_checked() {
    let (port, _) = start(|_| {}).await;
    let origin = |value: &str| {
        let mut request = format!("ws://localhost:{port}/ws/mosaic").into_client_request().unwrap();
        request.headers_mut().insert("origin", value.parse().unwrap());
        connect_async(request)
    };
    assert!(origin("http://localhost:5500").await.is_ok());
    assert!(origin(&format!("http://localhost:{port}")).await.is_ok());
    let refused = origin("https://evil.example").await.unwrap_err().to_string();
    assert!(refused.contains("403"), "{refused}");

    let allowed = "access-control-allow-origin: http://localhost:5500";
    let health = http_get(port, "/health", "Origin: http://localhost:5500\r\n").await;
    assert!(health.contains(allowed) && health.ends_with("OK"), "{health}");
    assert!(!http_get(port, "/health", "Origin: https://evil.example\r\n").await.contains("allow-origin"));
}
