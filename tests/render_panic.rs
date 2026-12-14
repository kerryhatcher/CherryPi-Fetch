//! A panic on the render thread must not leave the renderer running with a dead
//! thread. The render that hit the panic reports a failure, later renders fail
//! with a message that says to restart, and `renderer_is_failed` reports it.
//!
//! Its own test binary: Servo runs once per process and cannot start again, so
//! the panic cannot share a process with other renders.
#![cfg(feature = "__test-hooks")]

use cherrypi_fetch::{
    configure, render_page, renderer_is_failed, shutdown_renderer, RenderError, RendererConfig,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Serves one small page at every request, on a loopback port.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf);
            let body = "<html><head><title>panic</title></head><body>still here</body></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}/")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_render_thread_panic_is_reported_and_marks_the_renderer_failed() {
    configure(RendererConfig {
        allow_private_networks: true,
        allow_http: true,
        ..Default::default()
    })
    .unwrap();
    let url = url::Url::parse(&serve()).unwrap();

    cherrypi_fetch::test_panic_next_render();
    let first = render_page(url.clone(), Duration::from_secs(20)).await;
    assert!(
        matches!(first, Err(RenderError::Failed(_))),
        "the render that hit the panic must fail: {first:?}"
    );
    assert!(
        renderer_is_failed(),
        "a dead render thread must be reported"
    );

    let second = render_page(url, Duration::from_secs(5)).await;
    let message = match second {
        Err(RenderError::Failed(message)) => message,
        other => panic!("a later render must fail: {other:?}"),
    };
    assert!(
        message.contains("restart"),
        "the message must tell the caller to restart: {message}"
    );
    assert!(
        !message.contains("not running"),
        "the message must not be the old vague text: {message}"
    );
    shutdown_renderer();
}
