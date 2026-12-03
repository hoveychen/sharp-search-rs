use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};

use serde_json::json;
use sharp_search::fetch::Fetcher;
use sharp_search::server::{Engine, HTTP_PORT, SEARXNG_PORT, Server};
use sharp_search::transport::{protocol_output, serve_http, serve_stdio};

const USAGE: &str = "MCP server with two tools: search, backed by SearXNG on loopback, and fetch.

Serves MCP over stdio (newline-delimited JSON-RPC), or with --http over Streamable HTTP at :8080/mcp.
With --no-fallbacks, a blocked page isn't fetched again with other user agents.
Usage: sharp-search [--http] [--no-fallbacks]
       sharp-search fetch [--no-fallbacks] <url>    (prints the page as JSON)";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("fetch") {
        let fallbacks = !args.iter().any(|a| a == "--no-fallbacks");
        let Some(url) = args.iter().skip(1).find(|a| *a != "--no-fallbacks") else { usage() };
        let fetcher = Fetcher { fallbacks, ..Fetcher::default() };
        match fetcher.fetch(url).await {
            Ok(page) => println!("{}", serde_json::to_string_pretty(&json!({"url": page.url, "title": page.title, "text": page.text})).unwrap()),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return;
    }
    let options: BTreeSet<&str> = args.iter().map(String::as_str).collect();
    if !options.iter().all(|o| ["--http", "--no-fallbacks"].contains(o)) {
        usage();
    }
    let fetcher = Fetcher { fallbacks: !options.contains("--no-fallbacks"), ..Fetcher::default() };
    // Docker stops containers with SIGTERM, which PID 1 ignores without a handler.
    tokio::spawn(async {
        if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            term.recv().await;
            std::process::exit(0);
        }
    });
    let dir = std::env::var_os("SEARXNG_DIR").map(Into::into).unwrap_or_else(|| "/usr/local/searxng".into());
    let engine = Engine::new(dir, SEARXNG_PORT, true);
    if options.contains("--http") {
        engine.start_engine();
        let server = Server::standard(engine, fetcher);
        eprintln!("sharp-search-mcp: listening on http://0.0.0.0:{HTTP_PORT}/mcp");
        if let Err(error) = serve_http(server, SocketAddr::from((Ipv4Addr::UNSPECIFIED, HTTP_PORT))).await {
            eprintln!("sharp-search-mcp: {error}");
            std::process::exit(1);
        }
    } else {
        let out = protocol_output();
        engine.start_engine();
        serve_stdio(Server::standard(engine, fetcher), out).await;
    }
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(1);
}
