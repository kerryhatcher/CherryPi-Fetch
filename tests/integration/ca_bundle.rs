//! `--ca-bundle` against an https server whose certificate chains to a test CA
//! that no system trusts. The page loads through Servo's own TLS client, and its
//! script makes a same-origin XHR that this crate fetches with reqwest, so a
//! page that renders with the XHR's text proves both clients trust the bundle.
//!
//! Each case runs the binary as a subprocess, because the renderer's
//! configuration is fixed once per process.
#![cfg(feature = "cli")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CA_BUNDLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test-ca.pem");

/// Loaded by Servo; its script asks for `/data` from the same origin.
const PAGE: &str = "<html><head><title>TLS Test</title></head><body>\
    <div id=\"app\">loading</div>\
    <script>var x = new XMLHttpRequest(); x.open('GET', '/data'); \
    x.onload = function () { document.getElementById('app').textContent = 'page-ok xhr:' + x.responseText; }; \
    x.send();</script></body></html>";

const XHR_BODY: &str = "xhr-over-tls-marker";

fn tls_config() -> Arc<rustls::ServerConfig> {
    let cert = rustls::pki_types::CertificateDer::from(
        include_bytes!("../fixtures/test-server-cert.der").to_vec(),
    );
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
        include_bytes!("../fixtures/test-server-key.der").to_vec(),
    );
    Arc::new(
        rustls::ServerConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap(),
    )
}

/// Serve `PAGE` and `/data` over TLS on loopback, one request per connection.
fn serve_tls() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let config = tls_config();
    thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let config = config.clone();
            thread::spawn(move || answer(socket, config));
        }
    });
    format!("https://{addr}/")
}

fn answer(mut socket: TcpStream, config: Arc<rustls::ServerConfig>) {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(mut connection) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut stream = rustls::Stream::new(&mut connection, &mut socket);
    let mut request_line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        // A client that rejects the certificate fails the handshake here.
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
        }
    }
    let (content_type, body) = if request_line.starts_with("GET /data ") {
        ("text/plain", XHR_BODY)
    } else {
        ("text/html; charset=utf-8", PAGE)
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    connection.send_close_notify();
    let _ = connection.complete_io(&mut socket);
    let mut rest = Vec::new();
    let _ = socket.read_to_end(&mut rest);
}

/// The binary with proxies and any inherited bundle variable removed.
fn cherrypi_fetch() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cherrypi-fetch"));
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "CHERRYPI_FETCH_CA_BUNDLE",
    ] {
        command.env_remove(name);
    }
    command
}

fn render(url: &str, extra: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = cherrypi_fetch();
    command.args(["--json", "--timeout", "30", "--allow-private"]);
    command.args(extra);
    command.arg(url);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().unwrap()
}

/// The page rendered, XHR text included.
fn assert_rendered(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let record: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    let text = record["text"].as_str().unwrap_or_default();
    assert!(
        text.contains(&format!("page-ok xhr:{XHR_BODY}")),
        "text: {text:?}\nstderr: {stderr}"
    );
}

#[test]
fn an_untrusted_certificate_fails_without_a_bundle() {
    let url = serve_tls();
    let output = render(&url, &[], &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("page-ok"), "{stdout}");
}

#[test]
fn a_bundle_makes_the_page_and_its_xhr_trusted() {
    let url = serve_tls();
    assert_rendered(&render(&url, &["--ca-bundle", CA_BUNDLE], &[]));
}

#[test]
fn the_environment_variable_supplies_the_bundle() {
    let url = serve_tls();
    assert_rendered(&render(
        &url,
        &[],
        &[("CHERRYPI_FETCH_CA_BUNDLE", CA_BUNDLE)],
    ));
}

#[test]
fn the_flag_wins_over_the_environment_variable() {
    let url = serve_tls();
    let missing: PathBuf = std::env::temp_dir().join("cherrypi-no-such-bundle.pem");
    // The variable names a file that does not exist: if it were used, the
    // render would fail with an invalid bundle.
    assert_rendered(&render(
        &url,
        &["--ca-bundle", CA_BUNDLE],
        &[("CHERRYPI_FETCH_CA_BUNDLE", &missing.to_string_lossy())],
    ));
}

#[test]
fn an_invalid_bundle_stops_the_run_before_any_render() {
    let missing = std::env::temp_dir().join("cherrypi-no-such-bundle.pem");
    let output = render(
        "https://example.invalid/",
        &["--ca-bundle", &missing.to_string_lossy()],
        &[],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid CA bundle"), "{stderr}");
    assert!(stderr.contains("cherrypi-no-such-bundle.pem"), "{stderr}");
}
