//! A render thread stuck past a render's hard deadline must not make the
//! renders queued behind it wait for good (#92). The stuck render and the one
//! queued behind it fail with a message that says the thread is stuck, later
//! renders fail at once, and `renderer_is_failed` reports it.
//!
//! Its own test binary: Servo runs once per process and cannot start again, so
//! a stuck renderer cannot share a process with other renders.
#![cfg(feature = "__test-hooks")]

use cherrypi_fetch::{
    configure, render_page, renderer_is_failed, shutdown_renderer, RenderError, RendererConfig,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

/// Serves one small page at every request, on a loopback port.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf);
            let body = "<html><head><title>wedge</title></head><body>still here</body></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}/")
}

fn failure_message(
    result: Result<cherrypi_fetch::RenderedPage, RenderError>,
    which: &str,
) -> String {
    match result {
        Err(RenderError::Failed(message)) => message,
        other => panic!("the {which} render must fail: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_render_thread_fails_queued_renders_fast() {
    configure(RendererConfig {
        allow_private_networks: true,
        // The test server is plain http on loopback.
        allow_http: true,
        ..Default::default()
    })
    .unwrap();
    let url = url::Url::parse(&serve()).unwrap();
    // Warm up, so Servo's start-up does not count against the bounds below.
    render_page(url.clone(), Duration::from_secs(20))
        .await
        .expect("the warm-up render");

    // The render's hard deadline is its 1 s budget plus 10 s of reply slack.
    // The thread stays stuck well past that, then recovers in time for
    // shutdown to join it.
    let budget = Duration::from_secs(1);
    let bound = budget + Duration::from_secs(10) + Duration::from_secs(3);
    cherrypi_fetch::test_stall_next_render(Duration::from_secs(16));
    let started = Instant::now();
    let stuck = tokio::spawn(render_page(url.clone(), budget));
    // Queue a second render behind the stuck one.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let queued = render_page(url.clone(), budget).await;
    let queued_after = started.elapsed();
    let stuck = stuck.await.unwrap();
    let stuck_after = started.elapsed();

    let message = failure_message(stuck, "stuck");
    assert!(
        message.contains("stuck") && message.contains("restart"),
        "{message}"
    );
    assert!(
        stuck_after <= bound,
        "the stuck render took {stuck_after:?}"
    );
    let message = failure_message(queued, "queued");
    assert!(
        message.contains("stuck") && message.contains("restart"),
        "{message}"
    );
    assert!(
        queued_after <= bound,
        "the queued render waited {queued_after:?}"
    );
    assert!(
        renderer_is_failed(),
        "a stuck render thread must be reported"
    );

    // A render after that fails at once instead of queueing.
    let started = Instant::now();
    let message = failure_message(render_page(url, budget).await, "later");
    assert!(message.contains("stuck"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a later render must fail at once, not after {:?}",
        started.elapsed()
    );
    // Wait for the stall to end, so shutdown can join the thread.
    tokio::time::sleep(Duration::from_secs(6)).await;
    shutdown_renderer();
}
