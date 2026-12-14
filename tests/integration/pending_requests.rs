use std::time::Duration;

use cherrypi_fetch::render_page;

use crate::common::{mark_public, serve, setup, Reply};

pub async fn page_requests_hold_settling_until_finished() {
    setup();
    let server = serve("127.0.0.1:0", |request| {
        match request.route() {
        "/slow" => {
            std::thread::sleep(Duration::from_secs(3));
            Reply::text("finished POST")
        }
        "/stream" => {
            // Long enough that "headers received" and "finished" are well apart
            // even on a slow runner, so the in-between state is observed.
            let mut reply = Reply::text("stream finished");
            reply.body_delay = Duration::from_secs(8);
            reply
        }
        "/hang" => {
            std::thread::sleep(Duration::from_secs(8));
            Reply::text("too late")
        }
        "/delayed-update" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/slow',{method:'POST'}).then(function(){setTimeout(function(){document.body.textContent='delayed update'},500)})},400);</script></body></html>"),
        "/xhr-reuse" => Reply::html("<html><body>placeholder<script>setTimeout(function(){var x=new XMLHttpRequest(), first=true;x.onload=function(){if(first){first=false;x.open('POST','/slow');x.send();x.dispatchEvent(new Event('loadend'))}else{document.body.textContent='second POST finished'}};x.open('POST','/immediate-response');x.send()},400);</script></body></html>"),
        "/local-stream" => Reply::html("<html><body>local stream<script>new ReadableStream().getReader().read();new Response(new ReadableStream()).text();</script></body></html>"),
        "/reader-stream" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.body.getReader().read()}).then(function(){document.body.textContent='reader finished'})},400);</script></body></html>"),
        "/constructed-reader" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';var reader=new ReadableStreamDefaultReader(r.body);if(!(reader instanceof ReadableStreamDefaultReader)) throw Error('instanceof failed');return reader.read()}).then(function(){document.body.textContent='reader finished'})},400);</script></body></html>"),
        "/prototype-constructed-reader" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){var constructor=new ReadableStream().getReader().constructor;if(constructor!==ReadableStreamDefaultReader) throw Error('constructor mismatch');var reader=new constructor(r.body);if(reader.constructor!==ReadableStreamDefaultReader) throw Error('reader constructor mismatch');document.body.textContent='headers received';return reader.read()}).then(function(){document.body.textContent='reader finished'})},400);</script></body></html>"),
        "/wrapped-response" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return new Response(r.body).text()}).then(function(){document.body.textContent='wrapped finished'})},400);</script></body></html>"),
        "/shadowed-body" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){var wrapped=new Response(r.body);Object.defineProperty(wrapped,'body',{get:function(){throw Error('own body getter called')}});document.body.textContent='headers received';return wrapped.text()}).then(function(){document.body.textContent='shadowed body finished'})},400);</script></body></html>"),
        "/wrapped-clone" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return new Response(r.body).clone().text()}).then(function(){document.body.textContent='wrapped clone finished'})},400);</script></body></html>"),
        "/pipe-through-stream" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.body.pipeThrough(new TransformStream()).getReader().read()}).then(function(){document.body.textContent='pipe through finished'})},400);</script></body></html>"),
        "/piped-stream" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.body.pipeTo(new WritableStream())}).then(function(){document.body.textContent='pipe finished'})},400);</script></body></html>"),
        "/cloned-response" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.clone().text()}).then(function(){document.body.textContent='clone finished'})},400);</script></body></html>"),
        "/teed-stream" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.body.tee()[0].getReader().read()}).then(function(){document.body.textContent='tee finished'})},400);</script></body></html>"),
        "/xhr-abort-onload" => Reply::html("<html><body>placeholder<script>setTimeout(function(){var x=new XMLHttpRequest();x.onload=function(){x.abort();document.body.textContent='onload aborted'};x.open('POST','/immediate-response');x.send()},400);</script></body></html>"),
        "/immediate-response" => Reply::text("first POST"),
        "/immediate" => Reply::html("<html><head><script>fetch('/slow',{method:'POST'}).then(function(r){return r.text()}).then(function(t){document.body.textContent=t});</script></head><body>placeholder</body></html>"),
        "/abort" => Reply::html("<html><body><script>setTimeout(function(){var x=new XMLHttpRequest();x.open('POST','/hang');x.send();x.abort();document.body.append('xhr aborted ');fetch('http://127.0.0.1:1/fail', {method:'POST'}).catch(function(){document.body.append('fetch rejected')});},400);</script></body></html>"),
        "/stream-page" => Reply::html("<html><body>placeholder<script>window.addEventListener('load',function(){setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.text()}).then(function(t){document.body.textContent=t})},400)});</script></body></html>"),
        "/frame-page" => Reply::html("<html><body>parent<iframe src='/frame'></iframe></body></html>"),
        "/frame" => Reply::html("<html><body>frame<script>window.addEventListener('load',function(){setTimeout(function(){fetch('/slow',{method:'POST'}).then(function(r){return r.text()}).then(function(t){parent.document.body.append(t)})},400)});</script></body></html>"),
        // The child frame defines the tracker's pending key itself, before the
        // tracker reaches it, and reports 1000 forever. Its real fetch must
        // still be the only thing that holds the render open.
        "/spoof-frame-page" => Reply::html("<html><body>parent<iframe src='/spoof-frame'></iframe></body></html>"),
        "/spoof-frame" => Reply::html("<html><body>spoofed frame<script>Object.defineProperty(window,Symbol.for('cherrypi.fetch.pendingRequests'),{value:function(){return 1000}});window.addEventListener('load',function(){setTimeout(function(){fetch('/slow',{method:'POST'}).then(function(r){return r.text()}).then(function(t){parent.document.body.append(t)})},400)});</script></body></html>"),
        "/reopen" => Reply::html("<html><body>placeholder<script>window.addEventListener('load',function(){setTimeout(function(){var x=new XMLHttpRequest();x.open('POST','/hang');x.send();x.open('GET','/unused');document.body.textContent='reopened'},400)});</script></body></html>"),
        "/invalid-open" => Reply::html("<html><body>placeholder<script>setTimeout(function(){var caught=false,x=new XMLHttpRequest();x.open('POST','/slow');x.onload=function(){document.body.textContent=caught?'finished POST':'open did not throw'};x.send();try{x.open('CONNECT','/slow')}catch(e){caught=true;document.body.textContent='open rejected'}},400);</script></body></html>"),
        "/duplicate-send" => Reply::html("<html><body>placeholder<script>setTimeout(function(){var caught=false,x=new XMLHttpRequest();x.open('POST','/slow');x.onload=function(){document.body.textContent=caught?'finished POST':'send did not throw'};x.send();try{x.send()}catch(e){caught=true;document.body.textContent='send rejected'}},400);</script></body></html>"),
        "/stream-timeout" => Reply::html("<html><body>placeholder<script>setTimeout(function(){fetch('/stream',{method:'POST'}).then(function(r){document.body.textContent='headers received';return r.text()}).then(function(t){document.body.textContent=t})},400);</script></body></html>"),
        "/waiting" => Reply::html("<html><head></head><body>waiting<script>setTimeout(function(){fetch('/hang',{method:'POST'});},400);</script></body></html>"),
        _ => Reply::html("<html><head></head><body><span id='result'>placeholder</span><script>window.addEventListener('load',function(){setTimeout(function(){fetch('/slow',{method:'POST'}).then(function(r){return r.text()}).then(function(t){document.getElementById('result').textContent=t});},400)});</script></body></html>"),
    }
    });
    mark_public(&[("127.0.0.1", server.port)]);
    let base = format!("http://127.0.0.1:{}", server.port);
    let page = render_page(format!("{base}/").parse().unwrap(), Duration::from_secs(10))
        .await
        .unwrap();
    assert!(page.text.contains("finished POST"), "{page:?}");
    assert!(page.incomplete.is_none(), "{page:?}");
    let page = render_page(
        format!("{base}/immediate").parse().unwrap(),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(
        page.text.contains("finished POST") && page.incomplete.is_none(),
        "{page:?}"
    );
    let page = render_page(
        format!("{base}/waiting").parse().unwrap(),
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert!(
        page.incomplete
            .as_deref()
            .is_some_and(|s| s.contains("waiting on")),
        "{page:?}"
    );
    let page = render_page(
        format!("{base}/stream-timeout").parse().unwrap(),
        Duration::from_secs(4),
    )
    .await
    .unwrap();
    assert!(page.text.contains("headers received"), "{page:?}");
    assert!(
        page.incomplete
            .as_deref()
            .is_some_and(|s| s.contains("still waiting on its own requests")),
        "{page:?}"
    );
    let page = render_page(
        format!("{base}/abort").parse().unwrap(),
        Duration::from_secs(6),
    )
    .await
    .unwrap();
    assert!(
        page.text.contains("xhr aborted") && page.text.contains("fetch rejected"),
        "{page:?}"
    );
    assert!(page.incomplete.is_none(), "{page:?}");
    for path in [
        "reader-stream",
        "constructed-reader",
        "prototype-constructed-reader",
        "cloned-response",
        "wrapped-response",
        "wrapped-clone",
        "shadowed-body",
        "piped-stream",
        "pipe-through-stream",
        "teed-stream",
    ] {
        let page = render_page(
            format!("{base}/{path}").parse().unwrap(),
            Duration::from_secs(4),
        )
        .await
        .unwrap();
        assert!(page.text.contains("headers received"), "{path}: {page:?}");
        assert!(
            page.incomplete
                .as_deref()
                .is_some_and(|s| s.contains("still waiting on its own requests")),
            "{path}: {page:?}"
        );
    }
    for (path, marker) in [
        ("local-stream", "local stream"),
        ("reader-stream", "reader finished"),
        ("constructed-reader", "reader finished"),
        ("prototype-constructed-reader", "reader finished"),
        ("cloned-response", "clone finished"),
        ("wrapped-response", "wrapped finished"),
        ("wrapped-clone", "wrapped clone finished"),
        ("shadowed-body", "shadowed body finished"),
        ("piped-stream", "pipe finished"),
        ("pipe-through-stream", "pipe through finished"),
        ("teed-stream", "tee finished"),
        ("xhr-abort-onload", "onload aborted"),
        ("delayed-update", "delayed update"),
        ("xhr-reuse", "second POST finished"),
        ("stream-page", "stream finished"),
        ("invalid-open", "finished POST"),
        ("duplicate-send", "finished POST"),
        ("frame-page", "finished POST"),
        ("spoof-frame-page", "finished POST"),
        ("reopen", "reopened"),
    ] {
        let page = render_page(
            format!("{base}/{path}").parse().unwrap(),
            Duration::from_secs(15),
        )
        .await
        .unwrap();
        assert!(
            page.text.contains(marker) && page.incomplete.is_none(),
            "{path}: {page:?}"
        );
    }
}
