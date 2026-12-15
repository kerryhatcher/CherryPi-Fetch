//! A page that floods requests must not hold the render thread past the
//! render's deadline, and must not slow the renders after it (#92).
//!
//! Both pages fetch their own origin, which is marked public, so their requests
//! pass the address check and are made on the page's behalf: the path whose
//! cookie lookups used to wait on Servo's flooded resource thread.

use std::time::{Duration, Instant};

use cherrypi_fetch::{render_page, RenderError};

use crate::common::{mark_public, serve, setup, Reply};

/// How far past its budget a flooded render may return: cleanup and reply.
const FLOOD_MARGIN: Duration = Duration::from_secs(3);

/// A `setInterval(fetch, 0)` page returns within its budget, run after run, and
/// the render after it is not delayed.
pub async fn a_fetch_flood_render_meets_its_deadline() {
    setup();
    let server = serve("127.0.0.1:0", |request| {
        if request.route() == "/flood" {
            Reply::text("flood").with_header("Cache-Control", "no-store")
        } else {
            Reply::html(
                "<html><body>flooding<script>\
                 var n = 0;\
                 setInterval(function () { fetch('/flood?' + (n++)); }, 0);\
                 </script></body></html>",
            )
        }
    });
    mark_public(&[("127.0.0.1", server.port)]);
    let budget = Duration::from_secs(2);
    for run in 1..=5 {
        let started = Instant::now();
        let result = render_page(
            url::Url::parse(&format!("http://127.0.0.1:{}/", server.port)).unwrap(),
            budget,
        )
        .await;
        let elapsed = started.elapsed();
        eprintln!("flood run {run}: returned after {elapsed:?} on a {budget:?} budget");
        assert!(
            elapsed <= budget + FLOOD_MARGIN,
            "run {run}: the flooded render took {elapsed:?} on a {budget:?} budget: {result:?}"
        );
        if let Err(RenderError::Failed(message)) = &result {
            assert!(
                !message.contains("stuck"),
                "run {run}: the flood wedged the render thread: {message}"
            );
        }

        let started = Instant::now();
        let next = render_page(url::Url::parse("data:text/plain,hi").unwrap(), budget).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed <= Duration::from_secs(5),
            "run {run}: the render after the flood took {elapsed:?}: {next:?}"
        );
        let page =
            next.unwrap_or_else(|e| panic!("run {run}: the render after the flood failed: {e:?}"));
        assert!(page.text.contains("hi"), "run {run}: {page:?}");
    }

    // A longer flood builds a deeper backlog in Servo's resource thread: this
    // is the run that used to wedge the render thread for good.
    let budget = Duration::from_secs(25);
    let started = Instant::now();
    let result = render_page(
        url::Url::parse(&format!("http://127.0.0.1:{}/", server.port)).unwrap(),
        budget,
    )
    .await;
    let elapsed = started.elapsed();
    eprintln!("long flood: returned after {elapsed:?} on a {budget:?} budget");
    if let Err(RenderError::Failed(message)) = &result {
        assert!(
            !message.contains("stuck"),
            "the long flood wedged the render thread: {message}"
        );
    }
    assert!(
        elapsed <= budget + FLOOD_MARGIN,
        "the long flood took {elapsed:?} on a {budget:?} budget: {result:?}"
    );
    mark_public(&[]);
}

/// A page with more requests outstanding than the cap still renders. The
/// requests over the cap fail at once as network errors, while the others wait
/// for the server's slow answer.
pub async fn loads_over_the_outstanding_cap_fail_at_once() {
    setup();
    let server = serve("127.0.0.1:0", |request| {
        if request.route() == "/slow" {
            std::thread::sleep(Duration::from_secs(3));
            Reply::text("slow")
        } else {
            // 300 requests at once, over the cap of 256. A rejection within the
            // first second can only be the cap: the server takes 3 seconds to
            // answer, and a request that times out takes 8.
            Reply::html(
                "<html><body>placeholder<script>\
                 var start = Date.now(), fast = 0;\
                 for (var i = 0; i < 300; i++) {\
                   fetch('/slow?' + i).catch(function () {\
                     if (Date.now() - start < 1000) fast++;\
                   });\
                 }\
                 setTimeout(function () {\
                   document.body.textContent = 'fast rejections: ' + fast;\
                 }, 1500);\
                 </script></body></html>",
            )
        }
    });
    mark_public(&[("127.0.0.1", server.port)]);
    let page = render_page(
        url::Url::parse(&format!("http://127.0.0.1:{}/", server.port)).unwrap(),
        Duration::from_secs(15),
    )
    .await;
    mark_public(&[]);
    let page = page.expect("a page over the cap still renders");
    let fast: usize = page
        .text
        .trim()
        .strip_prefix("fast rejections: ")
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("the page did not report its rejections: {page:?}"));
    assert!(
        fast > 0,
        "no request over the cap was refused at once: {page:?}"
    );
    // The cap is 256, so about 44 are refused. Far more means requests under
    // the cap were refused too.
    assert!(
        fast <= 300 - 128,
        "requests under the cap were refused: {page:?}"
    );
}
