use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::http_client::{
    HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, OrderedHeaders,
    PoolHttpClient, RedirectMode,
};

fn request(url: String, body_limit: usize) -> HttpRequest {
    let mut headers = OrderedHeaders::new();
    headers.push("X-Goog-Api-Key", "fake-key");
    headers.push("X-OpenCode-Session", "fake-session");
    HttpRequest {
        method: HttpMethod::Post,
        url,
        headers,
        body: b"fake-body".to_vec(),
        redirect: RedirectMode::None,
        max_body_bytes: body_limit,
    }
}

#[test]
fn debug_diagnostics_never_print_urls_body_contents_or_credentials() {
    let url = "https://opencode.test/inference/go/google/v1beta/models/test?key=fake-key";
    let req = request(url.to_owned(), 16);
    let resp = HttpResponse {
        status: 302,
        headers: vec![("location".to_owned(), url.to_owned())],
        body: b"fake-body".to_vec(),
    };
    for diagnostic in [format!("{req:?}"), format!("{resp:?}")] {
        for value in ["opencode.test", "fake-key", "fake-session", "fake-body"] {
            assert!(!diagnostic.contains(value));
        }
    }
}

#[test]
fn retry_hints_use_positive_seconds_then_rounded_up_milliseconds() {
    for (headers, expected) in [
        (
            &[("Retry-After", "0"), ("Retry-After-Ms", "1500")][..],
            Some(2),
        ),
        (&[("Retry-After-Ms", "1500")][..], Some(2)),
        (
            &[("Retry-After", "bad"), ("Retry-After-Ms", "1")][..],
            Some(1),
        ),
        (
            &[
                ("Retry-After", "7"),
                ("retry-after", " 30 "),
                ("Retry-After-Ms", "1500"),
            ][..],
            Some(30),
        ),
        (
            &[("retry-after-ms", "5000"), ("Retry-After-Ms", "1500")][..],
            Some(2),
        ),
        (
            &[
                ("retry-after", "30"),
                ("Retry-After", "0"),
                ("Retry-After-Ms", "1500"),
            ][..],
            Some(2),
        ),
        (&[("retry-after", "0"), ("retry-after-ms", "0")][..], None),
        (&[("retry-after-ms", "invalid")][..], None),
        (&[][..], None),
    ] {
        let response = HttpResponse {
            status: 429,
            headers: headers
                .iter()
                .map(|&(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
            body: Vec::new(),
        };
        assert_eq!(response.retry_after_secs(), expected, "{headers:?}");
    }
}

#[test]
fn retry_after_accepts_an_http_date() {
    let response = HttpResponse {
        status: 429,
        headers: vec![(
            "Retry-After".to_owned(),
            "Fri, 01 Jan 2100 00:00:00 GMT".to_owned(),
        )],
        body: Vec::new(),
    };
    assert!(response.retry_after_secs().is_some());
}

#[test]
fn retry_after_dates_use_positive_rounded_seconds_or_the_millisecond_fallback() {
    use crate::http_client::parse_retry_after_headers_at;

    let date = "Sun, 06 Nov 1994 08:49:37 GMT";
    let deadline = httpdate::parse_http_date(date).unwrap();
    let headers = vec![
        ("Retry-After".to_owned(), date.to_owned()),
        ("Retry-After-Ms".to_owned(), "1500".to_owned()),
    ];
    for (now, expected) in [
        (deadline - Duration::from_millis(30_500), Some(31)),
        (deadline, Some(2)),
        (deadline + Duration::from_secs(1), Some(2)),
    ] {
        assert_eq!(parse_retry_after_headers_at(&headers, now), expected);
    }
}

#[tokio::test]
async fn malformed_request_url_is_not_in_the_client_error() {
    let client = PoolHttpClient::new(Duration::from_secs(5)).unwrap();
    let req = request("not an absolute URL?key=fake-key".to_owned(), 16);
    let err = client.send(req).await.unwrap_err();
    assert!(matches!(err, HttpClientError::Transport(_)));
    assert!(!err.to_string().contains("fake-key"));
}

#[tokio::test]
async fn pool_client_rejects_bodies_over_the_caller_limit_in_both_modes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\nfake-body") {
                request.push(connection.read_u8().await.unwrap());
            }
            connection
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n12345678",
                )
                .await
                .unwrap();
        }
    });
    let client = PoolHttpClient::new(Duration::from_secs(5)).unwrap();
    let req = request(format!("http://{address}/test"), 7);
    assert_eq!(
        client.send(req.clone()).await.unwrap_err(),
        HttpClientError::BodyTooLarge(7)
    );
    let stream = client.send_stream(req).await.unwrap();
    assert_eq!(
        stream.collect().await.unwrap_err(),
        HttpClientError::BodyTooLarge(7)
    );
    server.await.unwrap();
}
