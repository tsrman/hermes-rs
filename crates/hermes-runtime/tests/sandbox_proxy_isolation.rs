//! Isolated integration test binary for proxy-bypass verification (H6): runs in its own OS
//! process so mutating `HTTP_PROXY` / `NO_PROXY` can never race with other `reqwest`-using tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn sandbox_http_request_ignores_env_proxy_and_pins_dns() {
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let target_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = target_listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect",
                )
                .await;
        }
    });

    // Trap proxy: if `sandbox_http_request` honored HTTP_PROXY, this would intercept the request.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hit = Arc::new(AtomicBool::new(false));
    let proxy_hit_srv = Arc::clone(&proxy_hit);
    let proxy_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = proxy_listener.accept().await {
            proxy_hit_srv.store(true, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied",
                )
                .await;
        }
    });

    let proxy_url = format!("http://{proxy_addr}");
    std::env::set_var("HTTP_PROXY", &proxy_url);
    std::env::set_var("http_proxy", &proxy_url);
    std::env::remove_var("NO_PROXY");

    let priv_web = hermes_runtime::web_tools::WebSettings {
        allow_private_urls: true,
        ..Default::default()
    };
    let res = hermes_runtime::execute_code::sandbox_http_request(
        &json!({
            "url": format!("http://{target_addr}/ping"),
            "method": "GET",
        }),
        Some(&priv_web),
        Instant::now() + Duration::from_secs(10),
    )
    .await
    .unwrap();

    assert_eq!(res["status"], 200, "{res}");
    assert_eq!(res["body_b64"], "ZGlyZWN0", "{res}");
    assert!(
        !proxy_hit.load(Ordering::SeqCst),
        "sandbox_http_request must ignore HTTP_PROXY so DNS pinning cannot be bypassed"
    );

    target_srv.abort();
    proxy_srv.abort();
}
