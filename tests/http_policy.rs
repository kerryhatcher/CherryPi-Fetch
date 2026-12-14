//! With `allow_private_networks` but not `allow_http`, nothing is fetched over
//! plain http: not the input URL, an image, a `fetch`, an XHR or a WebSocket.
//! `tests/http_policy_allowed.rs` is the positive control. They are separate
//! test binaries because `configure` is process-wide.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use cherrypi_fetch::{configure, render_page, shutdown_renderer, RenderError, RendererConfig};

/// A server that counts the connections it accepts and answers `ok`.
fn counting_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\
                        Access-Control-Allow-Origin: *\r\nConnection: close\r\n\r\nok";
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}/"), hits)
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn data_page(html: &str) -> url::Url {
    url::Url::parse(&format!(
        "data:text/html;base64,{}",
        base64(html.as_bytes())
    ))
    .unwrap()
}

/// A page that makes one request of each kind. `data:` pages are not http, so
/// every request below is a plain-http request from a non-http page.
fn page_with_every_kind_of_request(img: &str, fetched: &str, xhr: &str, ws_addr: &str) -> url::Url {
    data_page(&format!(
        "<html><body><div id='out'>start</div><img src='{img}'>\
         <script>\
         document.getElementById('out').textContent = 'ran';\
         fetch('{fetched}').catch(function () {{}});\
         var x = new XMLHttpRequest(); x.open('GET', '{xhr}'); x.send();\
         new WebSocket('ws://{ws_addr}/');\
         </script></body></html>"
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn http_is_refused_everywhere_by_default() {
    configure(RendererConfig {
        user_agent: "http-policy/1.0".into(),
        allow_private_networks: true,
        allow_http: false,
        ..Default::default()
    })
    .unwrap();

    // The input URL.
    let (input, input_hits) = counting_server();
    let err = render_page(url::Url::parse(&input).unwrap(), Duration::from_secs(30))
        .await
        .expect_err("an http input URL is refused by default");
    let RenderError::Failed(message) = err else {
        panic!("unexpected error: {err:?}");
    };
    assert!(
        message.contains("only https is allowed (use --allow-http)"),
        "{message}"
    );
    assert_eq!(input_hits.load(Ordering::SeqCst), 0);

    // Subresource, fetch, XHR and WebSocket, from a page that is itself allowed.
    let (img, img_hits) = counting_server();
    let (fetched, fetch_hits) = counting_server();
    let (xhr, xhr_hits) = counting_server();
    let (ws, ws_hits) = counting_server();
    let ws_addr = ws.trim_start_matches("http://").trim_end_matches('/');
    let page = render_page(
        page_with_every_kind_of_request(&img, &fetched, &xhr, ws_addr),
        Duration::from_secs(30),
    )
    .await
    .expect("the data: page renders");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        page.text.contains("ran"),
        "the script did not run, so the test would be vacuous: {:?}",
        page.text
    );
    for (name, hits) in [
        ("subresource", img_hits),
        ("fetch", fetch_hits),
        ("XHR", xhr_hits),
        ("WebSocket", ws_hits),
    ] {
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the http {name} reached the network"
        );
    }
    shutdown_renderer();
}
