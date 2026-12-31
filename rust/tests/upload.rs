use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use futures_util::{SinkExt, StreamExt};
use thumbrella_client::{Client, UploadSource};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn rust_upload_serves_ranges_and_closes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let done = Arc::new(AtomicBool::new(false));
    let server_done = done.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let Message::Text(start) = socket.next().await.unwrap().unwrap() else { panic!("start") };
        let start: serde_json::Value = serde_json::from_str(&start).unwrap();
        assert_eq!(start["size"], 6);
        socket.send(Message::text(r#"{"type":"ready","url":"http://127.0.0.1/upload/test/media.png","ttl":10}"#)).await.unwrap();
        socket.send(Message::text(r#"{"type":"range","id":1,"offset":1,"length":3}"#)).await.unwrap();
        let Message::Binary(bytes) = socket.next().await.unwrap().unwrap() else { panic!("bytes") };
        assert_eq!(bytes.as_ref(), b"bcd");
        socket.close(None).await.unwrap();
        server_done.store(true, Ordering::Relaxed);
    });
    let path = std::env::temp_dir().join(format!("thumbrella-rust-upload-{}", std::process::id()));
    std::fs::write(&path, b"abcdef").unwrap();
    let client = Client::new(Some(&base));
    let session = client.upload(UploadSource::path(&path)).await.unwrap();
    session.closed().await.unwrap();
    assert_eq!(session.bytes_sent(), 3);
    server.await.unwrap();
    assert!(done.load(Ordering::Relaxed));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn upload_source_can_be_used_as_a_request() {
    let source = UploadSource::path("photo.png").with_key("stable");
    let request = thumbrella_client::ThumbRequest::upload(source);
    assert_eq!(request.key(), Some("stable"));
}
