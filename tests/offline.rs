//! Offline tests, run inside the image with networking disabled (make test). A port of the
//! original project's tests/test.py: each test here has the name of the test it ports.

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sharp_search::fetch::{self, Fetcher, Page, Unreadable};
use sharp_search::search::Engine;
use sharp_search::server::Server;
use sharp_search::{address, markdown};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn call(server: &Server, name: &str, arguments: Value) -> Value {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    server.answer(&object(message)).await.unwrap()["result"].clone()
}

fn text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap().to_string()
}

fn unused_fetch() -> sharp_search::server::FetchBackend {
    Arc::new(|_| Box::pin(async { Err("not used".to_string()) }))
}

fn unused_search() -> sharp_search::server::SearchBackend {
    Arc::new(|_| Box::pin(async { Err("not used".to_string()) }))
}

// MARK: Protocol

#[test]
fn test_messages() {
    rt().block_on(async {
        let server = Server::new(unused_search(), unused_fetch());
        let initialized = server.answer(&object(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}))).await.unwrap();
        assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
        assert!(initialized["result"]["instructions"].as_str().is_some_and(|s| s.contains("Reddit")), "instructions tell the agent when to use fetch");
        assert!(server.answer(&object(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))).await.is_none(), "notifications get no response");
        assert_eq!(server.answer(&object(json!({"jsonrpc": "2.0", "id": "a", "method": "server/discover"}))).await.unwrap()["error"]["code"], -32601);
        assert_eq!(server.answer(&object(json!({"jsonrpc": "2.0", "id": 0, "method": "ping"}))).await.unwrap(), json!({"jsonrpc": "2.0", "id": 0, "result": {}}));
        assert_eq!(server.answer_line(b"{").await.unwrap()["error"]["code"], -32700);
        assert_eq!(server.answer_line(b"[]").await.unwrap()["error"]["code"], -32600);
        assert!(server.answer_line(b"\xef\xbb\xbf{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"tools/list\"}").await.unwrap()["result"]["tools"].is_array());
    });
}

#[test]
fn test_tools() {
    rt().block_on(async {
        let server = Server::new(unused_search(), unused_fetch());
        let tools = server.answer(&object(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))).await.unwrap()["result"]["tools"].clone();
        let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["search", "fetch"]);
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["query"]));
        assert_eq!(tools[1]["inputSchema"]["properties"]["offset"]["type"], "number");
        assert_eq!(text(&call(&server, "delete", json!({})).await), "Unknown tool: delete");
        assert_eq!(call(&server, "delete", json!({})).await["isError"], true);
    });
}

// MARK: Search

async fn search(answer: Value, arguments: Value) -> (Value, Vec<String>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let body = match &answer {
        Value::String(s) => s.clone().into_bytes(),
        other => serde_json::to_vec(other).unwrap(),
    };
    let record = asked.clone();
    let backend: sharp_search::server::SearchBackend = Arc::new(move |query| {
        record.lock().unwrap().push(query);
        let body = body.clone();
        Box::pin(async move { Ok(body) })
    });
    let server = Server::new(backend, unused_fetch());
    let result = call(&server, "search", arguments).await;
    let asked = asked.lock().unwrap().clone();
    (result, asked)
}

#[test]
fn test_results() {
    rt().block_on(async {
        let answer = json!({
            "answers": ["42", {"answer": "forty-two", "url": "https://a.example"}],
            "infoboxes": [{"infobox": "Rust", "content": "A  language\nfor systems."}],
            "results": [{"title": " First ", "url": "https://one.example", "content": "One\n  two"}, {"title": "No address"},
                        {"url": "https://three.example"}, {"title": "Fourth", "url": "https://four.example"}],
            "unresponsive_engines": [["duckduckgo", "CAPTCHA"]],
        });
        let (result, asked) = search(answer.clone(), json!({"query": " rust ", "limit": 2})).await;
        assert_eq!(asked, ["rust"]);
        assert_eq!(text(&result), "42\n\nforty-two\n\nRust: A language for systems.\n\n1. First\n   https://one.example\n   One two\n\n2. https://three.example\n   https://three.example");
        let (result, _) = search(answer, json!({"query": "rust", "limit": 0})).await;
        assert!(text(&result).contains("1. First"));
        assert!(!text(&result).contains("2. "));
    });
}

#[test]
fn test_snippets_are_truncated() {
    rt().block_on(async {
        let (result, _) = search(json!({"results": [{"url": "https://x.example", "content": "a".repeat(900)}]}), json!({"query": "x"})).await;
        assert_eq!(text(&result), format!("1. https://x.example\n   https://x.example\n   {}…", "a".repeat(500)));
    });
}

#[test]
fn test_nothing_found() {
    rt().block_on(async {
        let (result, _) = search(json!({"results": [], "unresponsive_engines": [["duckduckgo", "CAPTCHA"], ["google", "timeout"]]}), json!({"query": "x"})).await;
        assert_eq!(text(&result), "No results found. Engines that failed: duckduckgo: CAPTCHA; google: timeout");
        let (result, _) = search(json!({"results": []}), json!({"query": "x"})).await;
        assert_eq!(text(&result), "No results found");
    });
}

#[test]
fn test_errors() {
    rt().block_on(async {
        let (result, asked) = search(json!({"results": []}), json!({"query": "  "})).await;
        assert_eq!((text(&result), result["isError"].clone(), asked), ("The query is empty".to_string(), json!(true), vec![]));
        let (result, _) = search(json!("<html>403</html>"), json!({"query": "x"})).await;
        assert_eq!((text(&result), result["isError"].clone()), ("the search engine returned an invalid response".to_string(), json!(true)));
    });
}

#[test]
fn test_search_shortcut_cannot_redirect() {
    rt().block_on(async {
        let server = Server::standard(Engine::new(), Fetcher::default());
        let result = call(&server, "search", json!({"query": "!!g rust"})).await;
        assert_eq!(text(&result), "\"!!\" shortcuts are not supported. Remove \"!!\" from the query");
        assert_eq!(result["isError"], true);
    });
}

// MARK: Chunks

#[test]
fn test_chunks() {
    rt().block_on(async {
        let loads = Arc::new(Mutex::new(Vec::new()));
        let record = loads.clone();
        let load: sharp_search::server::FetchBackend = Arc::new(move |address: String| {
            record.lock().unwrap().push(address.clone());
            Box::pin(async move {
                if address != "https://one.example/" {
                    return Err("could not load the page".to_string());
                }
                Ok(Page { url: address, title: "One".into(), text: "a".repeat(40010) })
            })
        });
        let server = Server::new(unused_search(), load);
        let first = text(&call(&server, "fetch", json!({"url": " https://one.example/ "})).await);
        let rest = text(&call(&server, "fetch", json!({"url": "https://one.example/", "offset": 40000})).await);
        let past = text(&call(&server, "fetch", json!({"url": "https://one.example/", "offset": 50000})).await);
        let again = text(&call(&server, "fetch", json!({"url": "https://one.example/"})).await);
        let refused = call(&server, "fetch", json!({"url": "https://other.example/", "offset": 10})).await;
        assert!(first.starts_with("# One\nhttps://one.example/\n\naaa"), "{}", &first[..40]);
        assert!(first.ends_with("[Characters 0-40000 of 40010. Use offset=40000 to continue]"), "{}", &first[first.len() - 80..]);
        assert_eq!((rest.as_str(), past.as_str(), again.as_str()), ("aaaaaaaaaa", "(offset is past the end of the page)", first.as_str()));
        assert_eq!((text(&refused), refused["isError"].clone()), ("could not load the page".to_string(), json!(true)));
        assert_eq!(*loads.lock().unwrap(), ["https://one.example/", "https://one.example/", "https://other.example/"], "later chunks come from the cache");
    });
}

// MARK: Markdown

fn page_text(body: &[u8], base: &str) -> (String, String) {
    markdown::page_text(&fetch::decode(body, fetch::charset_of(None, body)), base)
}

#[test]
fn test_content_after_html_and_in_templates_with_undeclared_utf8() {
    let body = "<html><body><main><p>Post</p></main></body></html><template><p>A reply, sent after the page ✓</p></template>".as_bytes();
    assert!(page_text(body, "https://site.test/").1.contains("A reply, sent after the page ✓"));
}

#[test]
fn test_templates_with_only_text_are_dropped() {
    let body = br#"<html><body><p>Docs</p><template id="config">{"theme": "dark", "name": "Docs"}</template></body></html>"#;
    assert_eq!(page_text(body, "https://site.test/").1, "Docs");
}

#[test]
fn test_react_streamed_content() {
    let body = br#"<html><body><main><h1>Post</h1><!--$?--><template id="B:0"></template><p>Loading</p><!--/$--></main><div hidden id="S:0"><p>A reply</p></div><script>$RC("B:0","S:0")</script></body></html>"#;
    assert_eq!(page_text(body, "https://site.test/").1.replace("\n\n", " / "), "# Post / A reply");
}

#[test]
fn test_links() {
    let body = format!(
        r##"<html><body><p><a href="#details">Details</a> of this page, <a href="/other#top">another page</a>, <a href="//site.test//cdn.test/x">an odd one</a>, <a href="https://else.test/">another site</a> and <a href="/ad?t={}">an ad</a></p></body></html>"##,
        "x".repeat(600)
    );
    assert_eq!(
        markdown::page_text(&body, "https://site.test/page").1,
        "Details of this page, [another page](/other#top), [an odd one](https://site.test//cdn.test/x), [another site](https://else.test/) and an ad"
    );
}

#[test]
fn test_elements() {
    let body = b"<html><title>T</title><nav>Menu</nav><h2>Steps</h2><ul><li>One</li><li>Two</li></ul><table><tr><td>a</td><td>b</td></tr></table><pre>x  = 1\n  y</pre><footer>Legal</footer></html>";
    assert_eq!(page_text(body, "https://site.test/"), ("T".into(), "## Steps\n\n- One\n- Two\n\n| a | b\n\n```\nx  = 1\n  y\n```".into()));
}

#[test]
fn test_table_row_is_one_line() {
    let body = br#"<html><body><table><tr><th><p>Name</p></th><th>Size<br>(MB)</th></tr><tr><td></td><td> </td></tr><tr><td><ul><li>a</li><li>b</li></ul></td><td><a href="/x">1</a></td></tr></table></body></html>"#;
    assert_eq!(page_text(body, "https://site.test/").1, "| Name | Size (MB)\n| - a - b | [1](/x)");
}

#[test]
fn test_table_that_lays_out_a_page_is_blocks() {
    let words = "word ".repeat(300);
    let body = format!("<html><body><table><tr><td>Menu</td><td><table><tr><td>a</td><td>b</td></tr></table></td></tr><tr><td>1<br>2</td><td><pre>x  = 1\n  y</pre></td></tr><tr><td><p>{words}</p><p>End</p></td></tr></table></body></html>");
    assert_eq!(page_text(body.as_bytes(), "https://site.test/").1, format!("Menu\n\n| a | b\n\n1\n2\n\n```\nx  = 1\n  y\n```\n\n{}\n\nEnd", words.trim()));
}

#[test]
fn test_form_content_is_kept() {
    // Some sites wrap the whole page in a form.
    let body = br#"<html><body>Shop<form><h1>Board</h1><label>Price <b>10</b></label><input value="1"><select><option>IT</option></select><textarea>Note</textarea><button>Buy</button></form></body></html>"#;
    assert_eq!(page_text(body, "https://site.test/").1, "Shop\n\n# Board\n\nPrice 10");
}

// MARK: Challenge

const BOT_CHECK: &str = r#"<form method="GET" action="/checked"><input type="hidden" name="solution"></form><script>document.cookie = "passed=1";document.addEventListener("DOMContentLoaded", async () => { const form = document.forms[0];form.elements.namedItem("solution").value = await (async (e) => e + e)("ab"); form.requestSubmit() })</script>"#;

async fn run_scripts(html: &str, seconds: u64) -> Option<Value> {
    fetch::run_scripts(fetch::challenge_path(), seconds, "https://site.test/checked".into(), html.into()).await
}

fn falsy(step: &Option<Value>) -> bool {
    step.as_ref().is_none_or(|s| s.as_object().is_some_and(|o| o.is_empty()))
}

#[test]
fn test_solves_bot_check() {
    rt().block_on(async {
        assert_eq!(run_scripts(BOT_CHECK, 10).await, Some(json!({"method": "GET", "url": "https://site.test/checked?solution=abab", "cookie": "passed=1"})));
    });
}

#[test]
fn test_memory_is_limited() {
    rt().block_on(async {
        // Arrays are on the JavaScript heap; typed arrays are outside it.
        for script in ["const kept = []; for (;;) kept.push(new Array(1e6).fill(Math.random()))", "const kept = []; for (;;) kept.push(new Uint8Array(5e7).fill(1))"] {
            let started = std::time::Instant::now();
            assert!(falsy(&run_scripts(&format!("<script>{script}</script>"), 10).await), "{script}");
            // Stopped by the memory limit, not by the 10 second timeout.
            assert!(started.elapsed() < std::time::Duration::from_secs(8), "{script}: {:?}", started.elapsed());
        }
        #[cfg(unix)]
        {
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) };
            // ru_maxrss is in bytes on macOS and in KiB elsewhere.
            let (peak, limit) = if cfg!(target_os = "macos") { (usage.ru_maxrss as u64, 2 * fetch::CHALLENGE_FOOTPRINT) } else { (usage.ru_maxrss as u64, fetch::CHALLENGE_KB) };
            assert!(peak < limit, "peak {peak}, limit {limit}");
        }
    });
}

#[test]
fn test_time_is_limited() {
    rt().block_on(async {
        assert_eq!(run_scripts("<script>for (;;);</script>", 1).await, None);
    });
}

#[test]
fn test_no_file_or_network_access_after_escaping_vm() {
    rt().block_on(async {
        let html = r#"<script>const host = document.constructor.constructor("return globalThis")(); const tried = [];try { host.Deno.readTextFileSync("/etc/hostname"); tried.push("read") } catch (e) { tried.push(e.name) }host.fetch("https://example.com/").then(() => tried.push("fetched"), (e) => tried.push(e.name)).then(() => location.href = "/?" + tried.join(","))</script>"#;
        assert_eq!(run_scripts(html, 10).await.unwrap()["url"], "https://site.test/?NotCapable,NotCapable");
    });
}

// MARK: Addresses

fn err(result: Result<Page, Unreadable>) -> String {
    result.expect_err("the fetch should fail").message
}

#[test]
fn test_rejects_non_public_ips() {
    rt().block_on(async {
        for address in [
            "http://127.0.0.1/", "http://localhost:8080/", "http://10.0.0.1/", "http://172.17.0.1/", "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/", "http://100.64.0.1/", "http://224.0.0.1/", "http://0.0.0.0/",
            "http://[::1]/", "http://[::ffff:127.0.0.1]/", "http://[fe80::1]/", "http://[64:ff9b::7f00:1]/", "http://[64:ff9b::a9fe:a9fe]/",
        ] {
            let message = err(Fetcher::default().fetch(address).await);
            assert!(message.contains("is not a public address"), "{address}: {message}");
        }
    });
}

#[test]
fn test_accepts_public_ips() {
    for ip in ["93.184.215.14", "2606:4700:4700::1111", "::ffff:8.8.8.8", "64:ff9b::808:808"] {
        assert!(address::public(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn test_rejects_non_http_urls() {
    rt().block_on(async {
        for address in ["file:///etc/passwd", "ftp://example.com/", "example.com", "http:///path", "http://example.com:99999/", ""] {
            let message = err(Fetcher::default().fetch(address).await);
            assert!(message.starts_with("not an http(s) URL"), "{address}: {message}");
        }
    });
}

// MARK: Fetching

/// Local stand-in for a public website.
async fn serve_site(request: Request<Body>) -> Response<Body> {
    let path = request.uri().path().to_string();
    let query = request.uri().query().unwrap_or("").to_string();
    let port = request.headers().get("host").and_then(|h| h.to_str().ok()).and_then(|h| h.rsplit(':').next()).unwrap_or("80").to_string();
    let agent = request.headers().get("user-agent").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    let cookie = request.headers().get("cookie").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    let answer = |status: u16, body: &[u8], kind: &str, location: Option<String>| {
        let mut response = Response::builder().status(status).header("content-type", kind).header("content-length", body.len());
        if let Some(location) = location {
            response = response.header("location", location);
        }
        response.body(Body::from(body.to_vec())).unwrap()
    };
    let html = "text/html";
    match path.as_str() {
        "/hop" => answer(302, b"", html, Some("/page".into())),
        "/loop" => answer(302, b"", html, Some("/loop".into())),
        "/away" => answer(302, b"", html, Some(format!("http://127.0.0.2:{port}/page"))),
        "/page" => answer(200, b"<title>Arrived</title><p>Arrived</p>", html, None),
        "/checked" => {
            let passed = query == "solution=abab" && cookie.contains("passed=1");
            answer(200, if passed { b"<p>Welcome</p>" } else { BOT_CHECK.as_bytes() }, html, None)
        }
        "/shell" => {
            let body = if agent.starts_with("Slackbot") { "<p>Welcome to the page</p>".to_string() } else { format!("<nav>{}</nav><p>Loading...</p><script></script>", "<a href=\"/page\">Page</a>".repeat(10)) };
            answer(200, body.as_bytes(), html, None)
        }
        "/splash" => answer(200, if agent.starts_with("Slackbot") { b"<p>Welcome to the page</p>" } else { b"<p>Checking</p><script></script>" }, html, None),
        "/anubis" => answer(200, if agent.contains("Mozilla") { b"<script id=\"anubis_version\">\"v1\"</script><p>Making sure you're not a bot!</p>" } else { b"<p>Welcome</p>" }, html, None),
        "/previews" => answer(if agent.starts_with("Slackbot") { 200 } else { 403 }, b"<p>Welcome</p>", html, None),
        "/refused" => answer(if agent.contains("Safari") { 403 } else { 200 }, b"", html, None),
        "/picture" => answer(200, b"\x89PNG", "image/png", None),
        "/search" => answer(302, b"", html, Some("/page".into())),
        "/drip" => {
            let stream = futures_util::stream::unfold(0, |n| async move {
                if n >= 200 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"<p>Drop</p>")), n + 1))
            });
            Response::builder().status(200).header("content-type", html).body(Body::from_stream(stream)).unwrap()
        }
        _ => answer(404, b"<p>Not here</p>", html, None),
    }
}

async fn site() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(serve_site)).await });
    port
}

/// Only the site on 127.0.0.1 counts as public.
fn fetcher() -> Fetcher {
    Fetcher { public: Arc::new(|ip: IpAddr| ip == IpAddr::from([127, 0, 0, 1])), ..Fetcher::default() }
}

#[test]
fn test_page() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        assert_eq!(fetcher().fetch(&format!("{base}/page")).await.unwrap(), Page { url: format!("{base}/page"), title: "Arrived".into(), text: "Arrived".into() });
    });
}

#[test]
fn test_redirects() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        assert_eq!(fetcher().fetch(&format!("{base}/hop")).await.unwrap().url, format!("{base}/page"));
        assert!(err(fetcher().fetch(&format!("{base}/away")).await).contains("127.0.0.2 is not a public address"));
        assert!(err(fetcher().fetch(&format!("{base}/loop")).await).contains("too many redirects"));
    });
}

#[test]
fn test_curl_uses_the_checked_ip() {
    rt().block_on(async {
        // The client can't resolve site.test without network.
        let port = site().await;
        let lookup: fetch::Lookup = Arc::new(|host: String, _port| -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> {
            Box::pin(async move { Ok(if host == "site.test" { vec![IpAddr::from([127, 0, 0, 1])] } else { vec![] }) })
        });
        let fetcher = Fetcher { lookup, ..fetcher() };
        assert_eq!(fetcher.fetch(&format!("http://site.test:{port}/page")).await.unwrap().text, "Arrived");
    });
}

#[test]
fn test_bot_check() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        assert_eq!(fetcher().fetch(&format!("{base}/checked")).await.unwrap(), Page { url: format!("{base}/checked"), title: String::new(), text: "Welcome".into() });
    });
}

#[test]
fn test_short_page_with_links_is_not_a_bot_check() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        assert_eq!(fetcher().fetch(&format!("{base}/shell")).await.unwrap().text, "Loading...");
        assert_eq!(markdown::links(r##"<a href="/a">A</a><a href="#top">Top</a><a href=" ">None</a><a>None</a><a href="mailto:a@site.test">Mail</a>"##), 1);
    });
}

#[test]
fn test_short_page_without_links_retries_as_link_previews() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let solver: fetch::Solver = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        });
        assert_eq!(Fetcher { solver, ..fetcher() }.fetch(&format!("{base}/splash")).await.unwrap().text, "Welcome to the page");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "the solver is not called");
        assert_eq!(Fetcher { agents: vec![], ..fetcher() }.fetch(&format!("{base}/splash")).await.unwrap().text, "Checking");
        assert_eq!(Fetcher { fallbacks: false, ..fetcher() }.fetch(&format!("{base}/splash")).await.unwrap().text, "Checking");
    });
}

#[test]
fn test_blocked_fetch_retries_as_link_previews() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        for path in ["/anubis", "/previews"] {
            assert_eq!(fetcher().fetch(&format!("{base}{path}")).await.unwrap().text, "Welcome", "{path}");
        }
        assert!(err(fetcher().fetch(&format!("{base}/refused")).await).contains("HTTP 403"));
        assert!(err(Fetcher { agents: vec![], ..fetcher() }.fetch(&format!("{base}/anubis")).await).contains("blocked by a bot check"));
    });
}

#[test]
fn test_fallbacks_can_be_turned_off() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        let off = Fetcher { fallbacks: false, ..fetcher() };
        assert_eq!(off.fetch(&format!("{base}/anubis")).await.unwrap().text, "Making sure you're not a bot!");
        assert!(err(off.fetch(&format!("{base}/previews")).await).contains("HTTP 403"));
    });
}

#[test]
fn test_slow_page_times_out() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        let fetcher = Fetcher { timeout: Duration::from_secs(1), ..fetcher() };
        assert!(err(fetcher.fetch(&format!("{base}/drip")).await).contains("timed out"));
    });
}

#[test]
fn test_unreadable() {
    rt().block_on(async {
        let base = format!("http://127.0.0.1:{}", site().await);
        assert!(err(fetcher().fetch(&format!("{base}/missing")).await).contains("HTTP 404"));
        assert!(err(fetcher().fetch(&format!("{base}/picture")).await).contains("not a text page: image/png"));
    });
}
