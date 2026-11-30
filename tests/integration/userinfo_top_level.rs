//! Credentials in a top-level URL are stripped by the library itself, before
//! any request is made (issue #59). The CLI and MCP strip them first, so only a
//! library caller passing `http://user:secret@host/` reaches this path. The
//! target must see no `Authorization` header, and the secret must appear in no
//! request it receives.
//!
//! If the library stops stripping the URL, the navigation does not render at
//! all, so the `expect` below fails first. The header checks guard the case
//! where a request does carry the credentials.
//!
//! Run with `cargo test --test integration`.

use crate::common::{mark_public, render, serve, setup, Reply};

const SECRET: &str = "syntheticpass-top-level";

pub async fn top_level_userinfo_is_not_sent() {
    setup();
    let origin = serve("127.0.0.1:0", |_| {
        Reply::html("<html><body>TOP-LEVEL-PAGE</body></html>")
    });
    mark_public(&[("127.0.0.1", origin.port)]);

    let page = render(&format!("http://user:{SECRET}@127.0.0.1:{}/", origin.port))
        .await
        .expect("the page should render");
    assert!(
        page.text.contains("TOP-LEVEL-PAGE"),
        "the page did not render, so the request check below proves nothing: {page:?}"
    );

    let requests = origin.requests();
    assert!(
        !origin.hits("/").is_empty(),
        "the page was never requested: {requests:?}"
    );
    for request in &requests {
        assert!(
            request.header("authorization").is_none(),
            "a top-level request carried an Authorization header: {request:?}"
        );
        assert!(
            !request.headers.iter().any(|(_, v)| v.contains(SECRET))
                && !request.path.contains(SECRET),
            "the password from the URL reached the wire: {request:?}"
        );
    }
}
