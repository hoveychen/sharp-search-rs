//! MCP server with two tools: search, backed by SearXNG on loopback, and fetch.
//!
//! Serves MCP over stdio (newline-delimited JSON-RPC), or over Streamable HTTP at :8080/mcp.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::fetch::{Fetcher, Page};
use crate::pyjson::{py_str, truthy};
use crate::text::{chars, prefix, quote_plus, slice, squash, strip};

pub const SEARXNG_PORT: u16 = 8888;
pub const HTTP_PORT: u16 = 8080;
const DEFAULT_LIMIT: i64 = 8;
const MAX_LIMIT: i64 = 20;
const MAX_SNIPPET: usize = 500;
pub const PAGE_CHARACTERS: usize = 40000;
const KEPT_PAGES: usize = 16;
/// Concurrent tool calls. SearXNG idles at about 140 MB, and a fetch uses up to 75 MB.
const WORK: usize = 4;
pub const VERSION: &str = "1.1.1";

pub fn tools() -> Value {
    json!([
        {
            "name": "search",
            "description": "Search the web. Returns the title, URL and snippet of each result. Use fetch to read a page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query"},
                    "limit": {"type": "number", "description": format!("Maximum number of results (default {DEFAULT_LIMIT}, at most {MAX_LIMIT})")},
                },
                "required": ["query"],
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": true},
        },
        {
            "name": "fetch",
            "description": "Fetch a web page as Markdown. Reads pages that other fetch tools often can't, such as Reddit and sites behind bot checks. Long pages are split into chunks; to continue, pass the offset given at the end of the previous chunk.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http or https URL"},
                    "offset": {"type": "number", "description": "Character offset to start from (default 0)"},
                },
                "required": ["url"],
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": true},
        },
    ])
}

/// An error message for the agent.
pub type ToolError = String;

pub type SearchBackend = Arc<dyn Fn(String) -> BoxFuture<'static, Result<Vec<u8>, ToolError>> + Send + Sync>;
pub type FetchBackend = Arc<dyn Fn(String) -> BoxFuture<'static, Result<Page, ToolError>> + Send + Sync>;

// MARK: Search

/// SearXNG, started on demand as a child process listening on loopback.
pub struct Engine {
    pub dir: PathBuf,
    pub port: u16,
    /// Off in tests, where something else stands in for SearXNG.
    pub start: bool,
    child: Mutex<Option<std::process::Child>>,
    client: wreq::Client,
}

impl Engine {
    pub fn new(dir: PathBuf, port: u16, start: bool) -> Arc<Engine> {
        // SearXNG answers a "!!" query with a redirect to another website. Following it would load
        // that page from here, outside the checks in fetch.
        let client = wreq::Client::builder().no_proxy().redirect(wreq::redirect::Policy::none()).timeout(Duration::from_secs(20)).build().unwrap();
        Arc::new(Engine { dir, port, start, child: Mutex::new(None), client })
    }

    pub fn start_engine(&self) {
        if !self.start {
            return;
        }
        let mut child = self.child.lock().unwrap();
        let running = child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if !running {
            let mut secret = [0u8; 32];
            if let Ok(mut random) = std::fs::File::open("/dev/urandom") {
                use std::io::Read;
                let _ = random.read_exact(&mut secret);
            }
            let secret: String = secret.iter().map(|b| format!("{b:02x}")).collect();
            let started = std::process::Command::new(self.dir.join(".venv/bin/granian"))
                .arg("searx.webapp:app")
                .current_dir(&self.dir)
                .env("GRANIAN_HOST", "127.0.0.1")
                .env("GRANIAN_PORT", self.port.to_string())
                .env("SEARXNG_SECRET", secret)
                .stdin(std::process::Stdio::null())
                .spawn();
            match started {
                Ok(c) => *child = Some(c),
                Err(error) => eprintln!("sharp-search-mcp: could not start SearXNG: {error}"),
            }
        }
    }

    pub async fn search(self: Arc<Self>, query: String) -> Result<Vec<u8>, ToolError> {
        let engine = self.clone();
        tokio::task::spawn_blocking(move || engine.start_engine()).await.ok();
        let address = search_address(self.port, &query);
        // SearXNG takes a few seconds to start listening.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            match self.client.get(&address).send().await {
                Ok(answer) => {
                    let status = answer.status().as_u16();
                    if (300..400).contains(&status) {
                        return Err("\"!!\" shortcuts are not supported. Remove \"!!\" from the query".into());
                    }
                    if status >= 400 {
                        return Err(format!("the search engine failed: HTTP {status}"));
                    }
                    return answer.bytes().await.map(|b| b.to_vec()).map_err(|_| "the search engine is not responding".into());
                }
                Err(error) if error.is_connect() && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(_) => return Err("the search engine is not responding".into()),
            }
        }
    }
}

pub fn search_address(port: u16, query: &str) -> String {
    format!("http://127.0.0.1:{port}/search?q={}&format=json", quote_plus(query))
}

fn clean(text: Option<&Value>) -> String {
    let line = match text {
        Some(Value::String(s)) => squash(s),
        _ => String::new(),
    };
    if chars(&line) > MAX_SNIPPET { format!("{}…", prefix(&line, MAX_SNIPPET)) } else { line }
}

pub fn search_text(body: &[u8], limit: usize) -> Result<String, ToolError> {
    let answer: Option<Value> = serde_json::from_slice(body).ok();
    let Some(answer) = answer.filter(|a| a.get("results").is_some_and(Value::is_array)) else {
        return Err("the search engine returned an invalid response".into());
    };
    let list = |key: &str| answer.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut blocks = Vec::new();
    // Answers are strings in older SearXNG versions and objects in newer ones.
    for item in list("answers") {
        let text = if item.is_object() { clean(item.get("answer")) } else { clean(Some(&item)) };
        if !text.is_empty() {
            blocks.push(text);
        }
    }
    for b in list("infoboxes") {
        if !b.is_object() {
            continue;
        }
        let content = clean(b.get("content"));
        if !content.is_empty() {
            let parts: Vec<String> = [clean(b.get("infobox")), content].into_iter().filter(|p| !p.is_empty()).collect();
            blocks.push(parts.join(": "));
        }
    }
    let results: Vec<Value> = list("results").into_iter().filter(|r| r.get("url").and_then(Value::as_str).is_some_and(|u| !u.is_empty())).collect();
    for (rank, item) in results.iter().take(limit).enumerate() {
        let url = item["url"].as_str().unwrap();
        let (title, snippet) = (clean(item.get("title")), clean(item.get("content")));
        let mut lines = vec![format!("{}. {}", rank + 1, if title.is_empty() { url } else { &title }), format!("   {url}")];
        if !snippet.is_empty() {
            lines.push(format!("   {snippet}"));
        }
        blocks.push(lines.join("\n"));
    }
    if !blocks.is_empty() {
        return Ok(blocks.join("\n\n"));
    }
    let silent: Vec<String> = list("unresponsive_engines")
        .iter()
        .filter_map(|p| p.as_array().filter(|a| !a.is_empty()).map(|a| a.iter().map(py_str).collect::<Vec<_>>().join(": ")))
        .collect();
    Ok(if silent.is_empty() { "No results found".into() } else { format!("No results found. Engines that failed: {}", silent.join("; ")) })
}

// MARK: The server

pub struct Server {
    pub search: SearchBackend,
    pub fetch: FetchBackend,
    pages: Mutex<VecDeque<(String, Arc<Page>)>>,
    work: Semaphore,
}

impl Server {
    pub fn new(search: SearchBackend, fetch: FetchBackend) -> Arc<Server> {
        Arc::new(Server { search, fetch, pages: Mutex::new(VecDeque::new()), work: Semaphore::new(WORK) })
    }

    /// The server as it runs in the container: SearXNG at `engine`, pages fetched by `fetcher`.
    pub fn standard(engine: Arc<Engine>, fetcher: Fetcher) -> Arc<Server> {
        let fetcher = Arc::new(fetcher);
        Server::new(
            Arc::new(move |query| Box::pin(engine.clone().search(query))),
            Arc::new(move |address| {
                let fetcher = fetcher.clone();
                Box::pin(async move { fetcher.fetch(&address).await.map_err(|e| e.message) })
            }),
        )
    }

    async fn page_part(&self, address: String, offset: i64) -> Result<String, ToolError> {
        let cached = if offset > 0 { self.pages.lock().unwrap().iter().find(|(a, _)| *a == address).map(|(_, p)| p.clone()) } else { None };
        let page = match cached {
            Some(page) => page,
            None => {
                let page = Arc::new((self.fetch)(address.clone()).await?);
                let mut pages = self.pages.lock().unwrap();
                pages.retain(|(a, _)| *a != address);
                pages.push_back((address, page.clone()));
                while pages.len() > KEPT_PAGES {
                    pages.pop_front();
                }
                page
            }
        };
        let length = chars(&page.text);
        let start = (offset.max(0) as usize).min(length);
        let end = length.min(start + PAGE_CHARACTERS);
        let mut part = slice(&page.text, start, end).to_string();
        if part.is_empty() {
            part = if start > 0 { "(offset is past the end of the page)" } else { "(the page has no text)" }.into();
        }
        if start == 0 {
            let title = if page.title.is_empty() { String::new() } else { format!("# {}\n", page.title) };
            part = format!("{title}{}\n\n{part}", page.url);
        }
        if end < length {
            part += &format!("\n\n[Characters {start}-{end} of {length}. Use offset={end} to continue]");
        }
        Ok(part)
    }

    async fn call_tool(&self, name: &Value, arguments: &Map<String, Value>) -> Result<String, ToolError> {
        let string = |key: &str| arguments.get(key).and_then(Value::as_str).map(|s| strip(s).to_string()).unwrap_or_default();
        match name.as_str() {
            Some("search") => {
                let query = string("query");
                if query.is_empty() {
                    return Err("The query is empty".into());
                }
                let limit = number(arguments.get("limit"), DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
                let body = (self.search)(query).await?;
                search_text(&body, limit)
            }
            Some("fetch") => self.page_part(string("url"), number(arguments.get("offset"), 0)).await,
            _ => Err(format!("Unknown tool: {}", py_str(name))),
        }
    }

    /// The response to a message, or None for a notification.
    pub async fn answer(&self, message: &Map<String, Value>) -> Option<Value> {
        let id = message.get("id").filter(|id| !id.is_null())?.clone();
        let empty = Map::new();
        let params = message.get("params").and_then(Value::as_object).unwrap_or(&empty);
        let result = match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                // Nothing this server uses differs between protocol versions.
                let version = params.get("protocolVersion").filter(|v| truthy(v)).cloned().unwrap_or(json!("2025-11-25"));
                json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "sharp-search", "version": VERSION}})
            }
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools": tools()}),
            Some("tools/call") => {
                let arguments = params.get("arguments").and_then(Value::as_object).unwrap_or(&empty);
                let name = params.get("name").cloned().unwrap_or(Value::Null);
                let _permit = self.work.acquire().await.ok();
                match self.call_tool(&name, arguments).await {
                    Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
                    Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
                }
            }
            _ => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    pub async fn answer_line(&self, data: &[u8]) -> Option<Value> {
        match serde_json::from_slice::<Value>(data) {
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})),
            Ok(Value::Object(message)) => self.answer(&message).await,
            Ok(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Invalid Request"}})),
        }
    }
}

/// An integer argument: numbers are truncated, anything else is the default.
fn number(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|f| f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64).unwrap_or(default)),
        _ => default,
    }
}
