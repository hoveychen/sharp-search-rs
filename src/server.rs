//! MCP server with two tools: search and fetch.
//!
//! Serves MCP over stdio (newline-delimited JSON-RPC), or over Streamable HTTP at :8080/mcp.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::fetch::{Fetcher, Page};
use crate::pyjson::{py_str, truthy};
use crate::search::Engine;
use crate::text::{chars, prefix, slice, squash, strip};

pub const HTTP_PORT: u16 = 8080;
const DEFAULT_LIMIT: i64 = 8;
const MAX_LIMIT: i64 = 20;
const MAX_SNIPPET: usize = 500;
pub const PAGE_CHARACTERS: usize = 40000;
const KEPT_PAGES: usize = 16;
/// Concurrent tool calls.
const WORK: usize = 4;
pub const VERSION: &str = "1.1.1";
/// Shown to the agent even before it loads the tool schemas, so it knows when to reach for them.
pub const INSTRUCTIONS: &str = "Use this server's fetch to read web pages that other fetch tools or curl can't: Reddit (reddit.com, old.reddit.com), X/Twitter, and sites behind Cloudflare or other bot checks. For those sites, call fetch first instead of trying another fetch tool. For any other page, switch to fetch as soon as another tool returns 403, a block page, a CAPTCHA or an empty result, rather than telling the user the page can't be read. Use search for web searches when you need the URLs to fetch.";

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

    /// The production server with native search and fetch backends.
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
                json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "sharp-search", "version": VERSION}, "instructions": INSTRUCTIONS})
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
        // Windows PowerShell starts what it pipes into a program with a UTF-8 BOM.
        let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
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
