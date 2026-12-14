//! `cherrypi-fetch`: render web pages in Servo and print their visible text.
//!
//! Page data goes to stdout and diagnostics to stderr. Exit status: 0 when
//! every page rendered fully, 2 when at least one was incomplete, 1 when at
//! least one failed or the arguments were bad.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use cherrypi_fetch::{
    RenderedPage, RendererConfig, DEFAULT_USER_AGENT, MAX_TIMEOUT, RENDER_TIMEOUT,
};
#[cfg(feature = "mcp")]
use clap::Subcommand;
use clap::{Parser, ValueEnum};
use serde::Serialize;

#[cfg(feature = "mcp")]
mod mcp;

#[derive(Parser)]
#[command(
    name = "cherrypi-fetch",
    version,
    about = "Render web pages in Servo and print their visible text",
    after_help = "Exit status: 0 all pages complete, 2 some page incomplete, 1 some page failed.",
    // Options and URLs belong to the default mode; a subcommand takes none of them.
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Args {
    /// https URLs to render, one after another (http needs --allow-http)
    #[arg(required = true)]
    urls: Vec<String>,

    #[cfg(feature = "mcp")]
    #[command(subcommand)]
    command: Option<Command>,

    /// Seconds allowed for each page to load and settle
    #[arg(
        long,
        default_value_t = RENDER_TIMEOUT.as_secs(),
        value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT.as_secs())
    )]
    timeout: u64,

    /// User-Agent for the page and every request it makes
    #[arg(long, default_value = DEFAULT_USER_AGENT)]
    user_agent: String,

    /// Output format
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,

    /// Print one JSON object per URL (JSON Lines) instead of text
    #[arg(long)]
    json: bool,

    /// Allow pages and their resources to reach loopback, private and other
    /// non-public addresses. Use it only for local testing.
    #[arg(long)]
    allow_private: bool,

    /// Allow plain http:// URLs, for the page and everything it requests.
    /// Only https is allowed by default.
    #[arg(long)]
    allow_http: bool,

    /// Keep at most this many characters of each page's text (at least 1)
    #[arg(long, value_parser = parse_max_chars)]
    max_chars: Option<usize>,

    /// PEM file of extra root certificates to trust, added to the system roots
    /// (for a TLS-inspecting proxy such as Zscaler). Without it, the
    /// CHERRYPI_FETCH_CA_BUNDLE environment variable is used.
    #[arg(long, value_name = "FILE")]
    ca_bundle: Option<PathBuf>,
}

/// The environment variable `--ca-bundle` falls back to.
const CA_BUNDLE_ENV: &str = "CHERRYPI_FETCH_CA_BUNDLE";

/// The CA bundle to use: the `--ca-bundle` flag, else `env` (the value of
/// `CHERRYPI_FETCH_CA_BUNDLE`). An empty variable counts as unset.
fn resolve_ca_bundle(flag: Option<PathBuf>, env: Option<OsString>) -> Option<PathBuf> {
    flag.or_else(|| env.filter(|value| !value.is_empty()).map(PathBuf::from))
}

/// The text shown for a failed render. A certificate error gets a hint about
/// TLS-inspecting proxies; the `--json` `error` field carries the same string.
fn error_text(error: &cherrypi_fetch::RenderError) -> String {
    match error {
        cherrypi_fetch::RenderError::Certificate { .. } => {
            format!("{error} (behind a TLS-inspecting proxy? see --ca-bundle)")
        }
        _ => error.to_string(),
    }
}

/// `--max-chars` takes at least 1, the same floor as the MCP tool's `max_chars`.
/// Zero would print an empty text marked as truncated.
fn parse_max_chars(value: &str) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(0) => Err("must be at least 1".to_string()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    #[value(alias = "md")]
    Markdown,
}

impl From<Format> for cherrypi_fetch::OutputFormat {
    fn from(format: Format) -> Self {
        match format {
            Format::Text => Self::Text,
            Format::Markdown => Self::Markdown,
        }
    }
}

#[cfg(feature = "mcp")]
#[derive(Subcommand)]
enum Command {
    /// Serve `fetch_page` to MCP clients over stdio (stdout carries only JSON-RPC)
    Mcp {
        /// Allow loopback, private and other non-public addresses for local testing
        #[arg(long)]
        allow_private: bool,
        /// PEM file of extra root certificates to trust, added to the system
        /// roots. Without it, CHERRYPI_FETCH_CA_BUNDLE is used.
        #[arg(long, value_name = "FILE")]
        ca_bundle: Option<PathBuf>,
        /// Allow plain http:// URLs. Only https is allowed by default
        #[arg(long)]
        allow_http: bool,
    },
}

/// One URL's result, as printed with `--json`.
#[derive(Serialize)]
struct Record {
    url: String,
    ok: bool,
    title: Option<String>,
    text: Option<String>,
    /// Why the page is incomplete, when it did not settle in time.
    incomplete: Option<String>,
    /// The text was cut to `--max-chars`.
    truncated: bool,
    error: Option<String>,
    elapsed_ms: u128,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Outcome {
    Complete,
    Incomplete,
    Failed,
}

/// Shuts the renderer down on every path out of `main`. Skipping this can
/// crash during process teardown.
struct Shutdown;

impl Drop for Shutdown {
    fn drop(&mut self) {
        cherrypi_fetch::shutdown_renderer();
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Exit status 2 means an incomplete render, so a usage error, which clap
    // would report with 2, exits with 1. Help and version still exit 0.
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    init_logging();

    #[cfg(feature = "mcp")]
    if let Some(Command::Mcp {
        allow_private,
        allow_http,
        ca_bundle,
    }) = args.command
    {
        let ca_bundle = resolve_ca_bundle(ca_bundle, std::env::var_os(CA_BUNDLE_ENV));
        // Never returns: it exits the process once the server has stopped.
        mcp::serve_stdio(allow_private, allow_http, ca_bundle).await;
    }
    // `mcp` only works on its own. After options, clap reads it as a URL, so say what happened.
    #[cfg(feature = "mcp")]
    if args.urls.len() == 1 && args.urls[0] == "mcp" {
        eprintln!(
            "cherrypi-fetch: `mcp` is a subcommand, not a URL. \
             Run `cherrypi-fetch mcp` by itself."
        );
        return ExitCode::from(1);
    }

    let _shutdown = Shutdown;

    if let Err(e) = cherrypi_fetch::configure(RendererConfig {
        user_agent: args.user_agent.clone(),
        allow_private_networks: args.allow_private,
        allow_http: args.allow_http,
        ca_bundle: resolve_ca_bundle(args.ca_bundle.clone(), std::env::var_os(CA_BUNDLE_ENV)),
    }) {
        eprintln!("cherrypi-fetch: {e}");
        return ExitCode::from(1);
    }

    let timeout = Duration::from_secs(args.timeout);
    let mut worst = Outcome::Complete;
    for (index, raw) in args.urls.iter().enumerate() {
        let started = Instant::now();
        let (result, display) = match parse_url(raw, args.allow_http) {
            Ok(url) => {
                let display = url.to_string();
                let result =
                    cherrypi_fetch::render_page_with_format(url, timeout, args.format.into())
                        .await
                        .map_err(|e| error_text(&e));
                (result, display)
            }
            Err(e) => (Err(e), redact_url(raw)),
        };
        let record = to_record(&display, result, args.max_chars, started.elapsed());
        let outcome = if !record.ok {
            Outcome::Failed
        } else if record.incomplete.is_some() {
            Outcome::Incomplete
        } else {
            Outcome::Complete
        };
        worst = worst.max(outcome);

        if args.json {
            println!(
                "{}",
                serde_json::to_string(&record).expect("record serializes")
            );
        } else {
            print_text(&record, index, args.urls.len(), args.max_chars);
        }
    }

    match worst {
        Outcome::Complete => ExitCode::SUCCESS,
        Outcome::Incomplete => ExitCode::from(2),
        Outcome::Failed => ExitCode::from(1),
    }
}

/// Log to stderr. `RUST_LOG` overrides the default of warnings from this crate only.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("cherrypi_fetch=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn parse_url(raw: &str, allow_http: bool) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|e| format!("invalid URL: {e}"))?;
    // Never send user:pass@ to the host, or print it in an error.
    let url = cherrypi_fetch::strip_userinfo(url);
    match url.scheme() {
        "https" => {}
        "http" if allow_http => {}
        "http" => {
            return Err(format!(
                "refusing {url}: only https is allowed (use --allow-http)"
            ));
        }
        other => {
            return Err(format!(
                "unsupported URL scheme {other:?}: use https (or http with --allow-http)"
            ));
        }
    }
    Ok(url)
}

/// Redact any userinfo from a URL for display. A URL that cannot be parsed is
/// shown as a placeholder, so its credentials never appear in output.
fn redact_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) => cherrypi_fetch::strip_userinfo(url).to_string(),
        Err(_) => "<unparsable URL>".to_string(),
    }
}

fn to_record(
    url: &str,
    result: Result<RenderedPage, String>,
    max_chars: Option<usize>,
    elapsed: Duration,
) -> Record {
    let elapsed_ms = elapsed.as_millis();
    match result {
        Ok(page) => {
            let (text, truncated) = truncate(page.text, max_chars);
            Record {
                url: url.to_string(),
                ok: true,
                title: Some(page.title),
                text: Some(text),
                incomplete: page.incomplete,
                truncated,
                error: None,
                elapsed_ms,
            }
        }
        Err(error) => Record {
            url: url.to_string(),
            ok: false,
            title: None,
            text: None,
            incomplete: None,
            truncated: false,
            error: Some(error),
            elapsed_ms,
        },
    }
}

fn truncate(text: String, max_chars: Option<usize>) -> (String, bool) {
    match max_chars {
        Some(max) if text.chars().count() > max => (text.chars().take(max).collect(), true),
        _ => (text, false),
    }
}

/// Text output: a `==> url <==` header when there are several URLs, then
/// the title, any note, and the text. Errors go to stderr.
fn print_text(record: &Record, index: usize, count: usize, max_chars: Option<usize>) {
    if count > 1 {
        if index > 0 {
            println!();
        }
        println!("==> {} <==", record.url);
    }
    if let Some(error) = &record.error {
        eprintln!("cherrypi-fetch: {}: {error}", record.url);
        return;
    }
    println!("Title: {}", record.title.as_deref().unwrap_or(""));
    if let Some(reason) = &record.incomplete {
        println!("Note: incomplete render: {reason}");
    }
    if record.truncated {
        println!(
            "Note: text truncated to the first {} characters (--max-chars)",
            max_chars.unwrap_or_default()
        );
    }
    println!();
    println!("{}", record.text.as_deref().unwrap_or(""));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_http_urls() {
        assert!(parse_url("https://example.com/", false).is_ok());
        assert!(parse_url("file:///etc/passwd", false)
            .unwrap_err()
            .contains("scheme"));
        assert!(parse_url("not a url", false)
            .unwrap_err()
            .contains("invalid URL"));
    }

    #[test]
    fn refuses_http_urls_unless_allowed() {
        assert_eq!(
            parse_url("http://example.com/a", false).unwrap_err(),
            "refusing http://example.com/a: only https is allowed (use --allow-http)"
        );
        // The message never carries credentials.
        assert!(!parse_url("http://user:pw@example.com/", false)
            .unwrap_err()
            .contains("pw"));
        assert!(parse_url("http://example.com/a", true).is_ok());
        assert!(parse_url("ftp://example.com/", true).is_err());
    }

    #[test]
    fn allow_http_is_off_by_default_and_independent_of_allow_private() {
        let args = Args::try_parse_from(["cherrypi-fetch", "https://a.test/"]).unwrap();
        assert!(!args.allow_http);
        let args =
            Args::try_parse_from(["cherrypi-fetch", "--allow-http", "https://a.test/"]).unwrap();
        assert!(args.allow_http);
        assert!(
            !args.allow_private,
            "--allow-http does not imply --allow-private"
        );
        let args =
            Args::try_parse_from(["cherrypi-fetch", "--allow-private", "https://a.test/"]).unwrap();
        assert!(
            !args.allow_http,
            "--allow-private does not imply --allow-http"
        );
    }

    #[test]
    fn parses_urls_and_the_mcp_subcommand() {
        assert!(Args::try_parse_from(["cherrypi-fetch", "https://example.com/"]).is_ok());
        assert!(Args::try_parse_from(["cherrypi-fetch"]).is_err());
        assert!(Args::try_parse_from(["cherrypi-fetch", "--json", "https://a.test/"]).is_ok());
        #[cfg(feature = "mcp")]
        {
            let args = Args::try_parse_from(["cherrypi-fetch", "mcp"]).unwrap();
            assert!(matches!(
                args.command,
                Some(Command::Mcp {
                    allow_private: false,
                    allow_http: false,
                    ca_bundle: None
                })
            ));
            let args = Args::try_parse_from(["cherrypi-fetch", "mcp", "--allow-private"]).unwrap();
            assert!(matches!(
                args.command,
                Some(Command::Mcp {
                    allow_private: true,
                    allow_http: false,
                    ca_bundle: None
                })
            ));
            let args = Args::try_parse_from(["cherrypi-fetch", "mcp", "--allow-http"]).unwrap();
            assert!(matches!(
                args.command,
                Some(Command::Mcp {
                    allow_private: false,
                    allow_http: true,
                    ca_bundle: None
                })
            ));
            assert!(args.urls.is_empty());
            // `mcp` takes no URLs or default-mode options.
            assert!(Args::try_parse_from(["cherrypi-fetch", "mcp", "https://a.test/"]).is_err());
            assert!(Args::try_parse_from(["cherrypi-fetch", "mcp", "--json"]).is_err());
            // Before it, an option is parsed and `mcp` is read as a URL. main() reports that.
            let args = Args::try_parse_from(["cherrypi-fetch", "--json", "mcp"]).unwrap();
            assert!(args.command.is_none());
            assert_eq!(args.urls, ["mcp"]);
            assert!(args.json);
        }
    }

    #[test]
    fn parses_the_ca_bundle_flag() {
        let args = Args::try_parse_from(["cherrypi-fetch", "https://a.test/"]).unwrap();
        assert_eq!(args.ca_bundle, None);
        let args = Args::try_parse_from([
            "cherrypi-fetch",
            "--ca-bundle",
            "/etc/corp-ca.pem",
            "https://a.test/",
        ])
        .unwrap();
        assert_eq!(args.ca_bundle, Some(PathBuf::from("/etc/corp-ca.pem")));
        // The flag needs a value.
        assert!(
            Args::try_parse_from(["cherrypi-fetch", "https://a.test/", "--ca-bundle"]).is_err()
        );
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn parses_the_ca_bundle_flag_for_mcp() {
        let args =
            Args::try_parse_from(["cherrypi-fetch", "mcp", "--ca-bundle", "/etc/corp-ca.pem"])
                .unwrap();
        match args.command {
            Some(Command::Mcp { ca_bundle, .. }) => {
                assert_eq!(ca_bundle, Some(PathBuf::from("/etc/corp-ca.pem")));
            }
            _ => panic!("expected the mcp subcommand"),
        }
        assert!(Args::try_parse_from(["cherrypi-fetch", "mcp", "--ca-bundle"]).is_err());
    }

    #[test]
    fn the_environment_variable_backs_up_the_ca_bundle_flag() {
        let flag = Some(PathBuf::from("flag.pem"));
        let env = Some(OsString::from("env.pem"));
        // The flag wins over the variable.
        assert_eq!(
            resolve_ca_bundle(flag.clone(), env.clone()),
            Some(PathBuf::from("flag.pem"))
        );
        // Without the flag the variable is used.
        assert_eq!(resolve_ca_bundle(None, env), Some(PathBuf::from("env.pem")));
        // Neither: no bundle.
        assert_eq!(resolve_ca_bundle(None, None), None);
        // An empty variable is unset, and does not override the flag.
        assert_eq!(resolve_ca_bundle(None, Some(OsString::new())), None);
        assert_eq!(
            resolve_ca_bundle(flag, Some(OsString::new())),
            Some(PathBuf::from("flag.pem"))
        );
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(truncate("héllo".into(), Some(2)), ("hé".into(), true));
        assert_eq!(truncate("hi".into(), Some(2)), ("hi".into(), false));
        assert_eq!(truncate("hi".into(), None), ("hi".into(), false));
    }
}
