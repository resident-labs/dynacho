#![allow(clippy::unwrap_used)]

use axum::body::Bytes;

use super::*;

#[tokio::test]
async fn proxies_upload_pack_gzip_without_changing_bytes() {
    let gzipped = base64::engine::general_purpose::STANDARD
        .decode("H4sIAAAAAAACAzMwMDRJzs/NTcxLsc0p1i1KTSvmMjAwMARiy4LU1BwQxwAATqsyvCUAAAA=")
        .unwrap();
    let expected = gzipped.clone();
    let upstream = Router::new().route(
        "/acme/widget.git/git-upload-pack",
        post(move |headers: HeaderMap, body: Bytes| async move {
            assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
            assert_eq!(body.as_ref(), expected.as_slice());
            StatusCode::OK
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/acme/widget.git/git-upload-pack",
        listener.local_addr().unwrap()
    );
    let serving = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let resp = proxy_request(
        &wreq::Client::new(),
        ProxyReq {
            method: wreq::Method::POST,
            url: &url,
            headers: &HeaderMap::new(),
            gh_token: "test-upstream-token",
            content_encoding: Some("gzip"),
            body: Some(gzipped),
        },
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    serving.abort();
}
