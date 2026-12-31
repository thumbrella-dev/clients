use thumbrella_client::{Client, Error};

#[test]
fn full_connect_string_is_preserved() {
    let connect = "https://server.test/,x-custom=value";
    let client = Client::new(Some(connect));
    assert_eq!(client.connect(), connect);
    assert_eq!(client.base_url(), "https://server.test");
    let token = Client::new(Some("tbr_a_test"));
    assert_eq!(token.connect(), "tbr_a_test");
    assert_eq!(token.base_url(), "https://cloud.thumbrella.dev");
}

#[test]
fn omitted_connect_uses_defaults() {
    let expected = std::env::var("TBR_CONNECT")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://cloud.thumbrella.dev".into());
    assert_eq!(Client::new(None).connect(), expected);
}

#[tokio::test]
async fn empty_connect_fails_without_request() {
    use futures_util::FutureExt;

    for connect in ["", " \t\n"] {
        let client = Client::new(Some(connect));
        assert_eq!(client.connect(), connect);
        let result = client.verify().now_or_never().expect("verification must finish without I/O");
        assert!(
            matches!(result, Err(Error::Verify(message)) if message == "Connection string is empty")
        );
    }
}

#[tokio::test]
async fn verify_uses_check() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 1024];
        let size = stream.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..size]).starts_with("GET /check "));
        let body = r#"{"status":"ok","thumbrella":2}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    Client::new(Some(&base)).verify().await.unwrap();
    server.join().unwrap();
}

#[cfg(feature = "blocking")]
#[test]
fn blocking_client_exposes_connect_and_rejects_empty() {
    for connect in ["", " \t\n"] {
        let client = thumbrella_client::blocking::Client::new(Some(connect));
        assert_eq!(client.connect(), connect);
        assert!(
            matches!(client.verify(), Err(Error::Verify(message)) if message == "Connection string is empty")
        );
    }
    let client = thumbrella_client::blocking::Client::new(Some("https://server.test"));
    assert_eq!(client.connect(), "https://server.test");
}
