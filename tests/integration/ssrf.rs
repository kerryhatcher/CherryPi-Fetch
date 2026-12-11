//! SSRF guard: a private subresource is blocked, a non-http scheme is refused,
//! and a request from a finished render never reaches the network. The
//! positive control lives in `tests/ssrf_positive.rs`, because `configure` is
//! process-wide.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use cherrypi_fetch::render_page;

/// A server that counts every request it receives and answers `secret`.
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
            let body = "secret";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}/"), hits)
}

/// Minimal standard base64, so a page can be a `data:` URL without a
/// dependency.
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

/// A valid 1x1 transparent PNG, so an `onerror` means the file was refused
/// rather than that the target was not an image.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xfc, 0xcf, 0xc0, 0x50,
    0x0f, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xa9, 0x8c, 0x21, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A PNG in the temp directory, removed when the guard is dropped.
struct TempPng(std::path::PathBuf);

impl std::ops::Deref for TempPng {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempPng {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_png() -> TempPng {
    let path = std::env::temp_dir().join(format!("cherrypi-fetch-test-{}.png", std::process::id()));
    std::fs::write(&path, PNG).unwrap();
    TempPng(path)
}

fn data_page(html: &str) -> url::Url {
    url::Url::parse(&format!(
        "data:text/html;base64,{}",
        base64(html.as_bytes())
    ))
    .unwrap()
}

pub async fn blocks_private_and_non_http_destinations() {
    crate::common::setup();
    // Earlier scenarios may have marked origins public; this one must not
    // depend on the order they ran in.
    crate::common::mark_public(&[]);

    // A non-http top-level scheme is refused before the renderer starts.
    let file = url::Url::parse("file:///etc/hostname").unwrap();
    let result = render_page(file, Duration::from_secs(5)).await;
    assert!(result.is_err(), "file: should be refused: {result:?}");

    // A `file:` subresource is refused, which the page sees as a load error.
    // The target is a real PNG, so `onerror` proves the file was not read.
    let png = write_png();
    let file_page = data_page(&format!(
        "<html><body><div id='out'>before</div>\
         <img src='file://{}' \
         onerror=\"document.getElementById('out').textContent='file-blocked'\">\
         </body></html>",
        png.display()
    ));
    let page = render_page(file_page, Duration::from_secs(30))
        .await
        .expect("the data: page should render");
    assert!(
        page.text.contains("file-blocked"),
        "the file: subresource was not refused: {:?}",
        page.text
    );

    // A private subresource is blocked. A `data:` page has no host, so the
    // top-level check lets it through; its only resource points at loopback.
    let (secret, hits) = counting_server();
    let page = render_page(
        data_page(&format!(
            "<html><body>hello<img src=\"{secret}\"></body></html>"
        )),
        Duration::from_secs(30),
    )
    .await
    .expect("the data: page should render");
    assert!(page.text.contains("hello"), "text was: {:?}", page.text);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the private subresource was fetched"
    );

    // A dedicated worker's fetch. The worker posts back first so the test
    // knows it ran; then its fetch to loopback must also be blocked.
    let (worker_secret, worker_hits) = counting_server();
    let worker_page = data_page(&format!(
        "<html><body><div id='out'>no worker</div>\
         <script>\
         var blob = new Blob(['postMessage(\"ran\"); fetch(\"{worker_secret}\")'], {{type: 'text/javascript'}});\
         var w = new Worker(URL.createObjectURL(blob));\
         w.onmessage = function (e) {{ document.getElementById('out').textContent = 'worker-' + e.data; }};\
         </script></body></html>"
    ));
    let page = render_page(worker_page, Duration::from_secs(30))
        .await
        .expect("the worker page should render");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        page.text.contains("worker-ran"),
        "the worker did not run, so the test would be vacuous: {:?}",
        page.text
    );
    assert_eq!(
        worker_hits.load(Ordering::SeqCst),
        0,
        "a worker fetch reached a private address"
    );
}

/// A load with no live webview goes to the servo-level delegate, which must
/// cancel it. If it dropped the load instead, Servo would make the request
/// itself. That is the path a request from a finished render takes, but the
/// moment a finished page issues one is a race (see
/// [`a_finished_render_makes_no_more_requests`]), so this scenario reaches the
/// delegate deterministically: `navigator.sendBeacon` builds its request
/// without a webview id, even from a live page.
///
/// The page's origin is marked public, so the address check lets the beacon
/// through: only the delegate's cancel can stop it. A same-origin `fetch` shows
/// the page ran and that its origin is reachable.
pub async fn a_load_with_no_live_webview_is_cancelled() {
    crate::common::setup();
    let server = crate::common::serve("127.0.0.1:0", |request| match request.route() {
        "/beacon" | "/control" => {
            crate::common::Reply::text("ok").with_header("Cache-Control", "no-store")
        }
        _ => crate::common::Reply::html(
            "<html><body><div id='out'>waiting</div><script>\
             navigator.sendBeacon('/beacon', 'leak');\
             fetch('/control').then(function () {\
               document.getElementById('out').textContent = 'control-ok';\
             });\
             </script></body></html>",
        ),
    });
    crate::common::mark_public(&[("127.0.0.1", server.port)]);
    let cancels_before = cherrypi_fetch::test_unhandled_load_cancels();
    let page = render_page(
        url::Url::parse(&format!("http://127.0.0.1:{}/", server.port)).unwrap(),
        Duration::from_secs(30),
    )
    .await;
    // A beacon that was let through could still be on its way.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancels_after = cherrypi_fetch::test_unhandled_load_cancels();
    crate::common::mark_public(&[]);
    let page = page.expect("the beacon page should render");
    assert_eq!(
        server.hits("/beacon").len(),
        0,
        "a load with no live webview reached the network"
    );
    assert!(
        page.text.contains("control-ok") && !server.hits("/control").is_empty(),
        "the page's own fetch did not complete, so the test would be vacuous: {:?}",
        page.text
    );
    assert!(
        cancels_after > cancels_before,
        "no load reached the servo-level delegate, so the test would be vacuous"
    );
}

/// A page that keeps fetching in the background must not reach the network
/// after its render has returned. Its loads then have no live webview, so
/// Servo hands them to the servo-level delegate, which cancels them.
///
/// The flood server is marked public, so the address check lets its requests
/// through: only that cancel can stop them. The page fetches its own origin,
/// so every request made while the render is live goes through this crate's
/// proxy, and the render's cleanup aborts it. A request counted after the
/// render returned therefore came from the finished page.
///
/// Whether the finished page issues a request before Servo tears it down is a
/// race, so this scenario does not assert that one was made: with the cancel
/// removed it fails on some runs, not all.
/// [`a_load_with_no_live_webview_is_cancelled`] covers the cancel on every run.
/// The interval is 20 ms, not 0: a fetch loop with no delay floods Servo's
/// resource thread until the render thread's cookie lookups stall.
pub async fn a_finished_render_makes_no_more_requests() {
    crate::common::setup();
    let flood = crate::common::serve("127.0.0.1:0", |request| {
        if request.route() == "/flood" {
            crate::common::Reply::text("flood").with_header("Cache-Control", "no-store")
        } else {
            crate::common::Reply::html(
                "<html><body>flooding<script>\
                 var n = 0;\
                 setInterval(function () { fetch('/flood?' + (n++)); }, 20);\
                 </script></body></html>",
            )
        }
    });
    crate::common::mark_public(&[("127.0.0.1", flood.port)]);
    let _ = render_page(
        url::Url::parse(&format!("http://127.0.0.1:{}/", flood.port)).unwrap(),
        Duration::from_secs(2),
    )
    .await;
    // Requests sent before the render returned may still be accepted a little
    // later, so the count is taken after a pause.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let during = flood.hits("/flood").len();
    // The next render spins the event loop, which hands the finished page's
    // queued loads to the servo-level delegate.
    let _ = render_page(
        url::Url::parse("data:text/plain,hi").unwrap(),
        Duration::from_secs(2),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = flood.hits("/flood").len();
    crate::common::mark_public(&[]);
    assert!(
        during > 0,
        "the flood never reached its server, so the test would be vacuous"
    );
    assert_eq!(
        after - during,
        0,
        "requests from a finished render reached the network"
    );
}

/// A WebSocket handshake is refused in default mode. Servo would connect the
/// socket itself, without the checking proxy, and resolve the host again. The
/// first answer is marked public here, as a DNS-rebinding server's first answer
/// would be, so the only thing that can stop the handshake is the refusal.
pub async fn websocket_handshake_is_refused_in_default_mode() {
    crate::common::setup();
    let (target, hits) = counting_server();
    let port = target
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .rsplit_once(':')
        .map(|(_, port)| port.parse::<u16>().unwrap())
        .unwrap();
    crate::common::mark_public(&[("127.0.0.1", port)]);
    let page = render_page(
        data_page(&format!(
            "<html><body><div id='out'>no socket</div>\
             <script>\
             document.getElementById('out').textContent = 'ws-ran';\
             new WebSocket('ws://127.0.0.1:{port}/');\
             </script></body></html>"
        )),
        Duration::from_secs(30),
    )
    .await
    .expect("the data: page should render");
    crate::common::mark_public(&[]);
    thread::sleep(Duration::from_millis(300));
    assert!(
        page.text.contains("ws-ran"),
        "the script did not run, so the test would be vacuous: {:?}",
        page.text
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a WebSocket handshake reached the network in default mode"
    );
}
