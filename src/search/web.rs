use std::time::{Duration, Instant};

use kuchikiki::{NodeRef, traits::TendrilSink};
use serde_json::json;
use url::Url;

use super::{
    BAD_RESPONSE, Engine, EngineResult, Hit, Query, Response, array, check, form, get, html_text,
    jsonp, query_url, string,
};
use crate::text::squash;

const DDG: &str = "https://html.duckduckgo.com/html/";
const CSE_ID: &str = "partner-pub-8993703457585266:4862972284";

pub(super) async fn duckduckgo(engine: &Engine, query: &Query) -> EngineResult {
    let region = query
        .locale
        .as_deref()
        .and_then(|locale| locale.split_once('-'))
        .map_or_else(
            || "wt-wt".to_string(),
            |(language, country)| format!("{country}-{language}").to_ascii_lowercase(),
        );
    // An unrecognized bang in our query may still be a DuckDuckGo redirect shortcut.
    let text = query
        .text
        .split_whitespace()
        .map(|word| {
            if word.starts_with('!') {
                format!("'{word}'")
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let (status, body) = get(form(
        engine.client.post(DDG).header("referer", DDG),
        &[("q", text.as_str()), ("b", ""), ("kl", &region)],
    ))
    .await?;
    if status.as_u16() == 303 {
        return Ok(Response::default());
    }
    check(status)?;
    parse_duckduckgo(&body)
}

fn parse_duckduckgo(body: &str) -> EngineResult {
    let doc = kuchikiki::parse_html().one(body).document_node;
    if doc.select_first("#challenge-form").is_ok() {
        return Err("CAPTCHA");
    }
    let mut response = Response::default();
    for row in doc.select("#links > div.web-result").unwrap() {
        let row = row.as_node();
        let Some(link) = node(row, "h2 a") else {
            continue;
        };
        let Some(url) = attr(&link, "href").and_then(|href| ddg_url(&href)) else {
            continue;
        };
        if let Some(hit) = Hit::new(
            &url,
            squash(&link.text_contents()),
            content(row, "a.result__snippet"),
        ) {
            response.hits.push(hit);
        }
    }
    if let Some(answer) = node(&doc, "#zero_click_abstract") {
        let text = squash(&answer.text_contents());
        if !text.is_empty()
            && node(&answer, "a[href]").is_some()
            && !["Your IP address is", "Your user agent:", "URL Decoded:"]
                .iter()
                .any(|label| text.contains(label))
        {
            response.answers.push(json!({"answer": text}));
        }
    }
    Ok(response)
}

fn ddg_url(href: &str) -> Option<String> {
    let url = Url::parse(DDG).ok()?.join(href).ok()?;
    if matches!(
        url.host_str(),
        Some("duckduckgo.com" | "html.duckduckgo.com")
    ) && url.path() == "/l/"
    {
        url.query_pairs()
            .find(|(key, _)| key == "uddg")
            .map(|(_, url)| url.into_owned())
    } else {
        Some(url.into())
    }
}

#[derive(Clone)]
struct Token {
    value: String,
    version: String,
    experiment: String,
}

pub(super) struct CachedToken {
    token: Token,
    expires: Instant,
}

async fn token(engine: &Engine) -> Result<Token, &'static str> {
    let mut cache = engine.google_token.lock().await;
    if let Some(cached) = cache
        .as_ref()
        .filter(|cached| cached.expires > Instant::now())
    {
        return Ok(cached.token.clone());
    }
    let (status, body) = get(engine.client.get(query_url(
        "https://www.google.com/cse/cse.js",
        &[("cx", CSE_ID)],
    )))
    .await?;
    check(status)?;
    let token = parse_token(&body)?;
    *cache = Some(CachedToken {
        token: token.clone(),
        expires: Instant::now() + Duration::from_secs(3600),
    });
    Ok(token)
}

fn parse_token(body: &str) -> Result<Token, &'static str> {
    let start = body.rfind("({").ok_or(BAD_RESPONSE)?;
    let end = body
        .rfind("});")
        .filter(|&end| end > start)
        .ok_or(BAD_RESPONSE)?;
    let data = jsonp(&body[start + 1..=end])?;
    let value = string(&data["cse_token"]);
    if value.is_empty() {
        return Err(BAD_RESPONSE);
    }
    Ok(Token {
        value: value.to_string(),
        version: string(&data["cselibVersion"]).to_string(),
        experiment: array(&data["exp"])
            .iter()
            .filter_map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| value.as_u64().map(|id| id.to_string()))
            })
            .collect::<Vec<_>>()
            .join(","),
    })
}

pub(super) async fn google_cse(engine: &Engine, query: &Query) -> EngineResult {
    let token = token(engine).await?;
    let language = query.language();
    let mut params = vec![
        ("rsz", "filtered_cse"),
        ("num", "20"),
        ("hl", language),
        ("cselibv", &token.version),
        ("cx", CSE_ID),
        ("q", query.text.as_str()),
        ("safe", "off"),
        ("cse_tok", &token.value),
        ("callback", "_"),
        ("rurl", ""),
        ("searchtype", ""),
    ];
    if let Some((_, country)) = query
        .locale
        .as_deref()
        .and_then(|locale| locale.split_once('-'))
    {
        params.push(("gl", country));
    }
    if !token.experiment.is_empty() {
        params.push(("exp", &token.experiment));
    }
    let (status, body) = get(engine
        .client
        .get(query_url("https://cse.google.com/cse/element/v1", &params))
        .header("referer", "https://cse.google.com/"))
    .await?;
    check(status)?;
    parse_cse(&body)
}

fn parse_cse(body: &str) -> EngineResult {
    let data = jsonp(body)?;
    if data["error"].is_object() {
        return Err(if data["error"]["code"].as_u64() == Some(429) {
            "too many requests"
        } else {
            "server API error"
        });
    }
    let hits = array(&data["results"])
        .iter()
        .filter_map(|item| {
            let mut hit = Hit::new(
                string(&item["unescapedUrl"]),
                html_text(string(&item["titleNoFormatting"])),
                html_text(string(&item["contentNoFormatting"])),
            )?;
            hit.thumbnail = !string(&item["richSnippet"]["cseThumbnail"]["src"]).is_empty();
            Some(hit)
        })
        .collect();
    Ok(Response {
        hits,
        ..Response::default()
    })
}

pub(super) async fn yahoo(engine: &Engine, query: &Query) -> EngineResult {
    let language = query
        .locale
        .as_ref()
        .map_or("any", |_| match query.language() {
            "zh" => "zh_chs",
            language => language,
        });
    let (status, body) = get(engine.client.get(query_url("https://search.yahoo.com/search", &[("p", &query.text), ("iscqry", "")]))
        .header("cookie", format!("sB=v%3D1%26vm%3Dp%26fl%3D1%26vl%3Dlang_{language}%26pn%3D10%26rw%3Dnew%26userset%3D1"))).await?;
    check(status)?;
    parse_yahoo(&body)
}

fn parse_yahoo(body: &str) -> EngineResult {
    let doc = kuchikiki::parse_html().one(body).document_node;
    let mut hits = Vec::new();
    for row in doc.select("div.algo-sr").unwrap() {
        let row = row.as_node();
        let Some(link) = node(row, "div.compTitle a[href]") else {
            continue;
        };
        let Some(url) = attr(&link, "href") else {
            continue;
        };
        let title = attr(&link, "aria-label")
            .filter(|label| !label.is_empty())
            .or_else(|| node(row, "h3").map(|heading| heading.text_contents()))
            .unwrap_or_default();
        if let Some(hit) = Hit::new(
            &yahoo_url(&url),
            html_text(&title),
            content(row, "div.compText"),
        ) {
            hits.push(hit);
        }
    }
    Ok(Response {
        hits,
        ..Response::default()
    })
}

fn yahoo_url(href: &str) -> String {
    if let Some((_, suffix)) = href.split_once("/RU=") {
        if let Some(end) = ["/RK", "/RS"]
            .iter()
            .filter_map(|marker| suffix.rfind(marker))
            .min()
        {
            return percent_encoding::percent_decode_str(&suffix[..end])
                .decode_utf8_lossy()
                .into_owned();
        }
    }
    href.to_string()
}

pub(super) fn node(doc: &NodeRef, selector: &str) -> Option<NodeRef> {
    doc.select_first(selector)
        .ok()
        .map(|node| node.as_node().clone())
}

fn attr(node: &NodeRef, key: &str) -> Option<String> {
    node.as_element()?
        .attributes
        .borrow()
        .get(key)
        .map(str::to_string)
}

fn content(doc: &NodeRef, selector: &str) -> String {
    node(doc, selector)
        .map(|child| squash(&child.text_contents()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duckduckgo_fixture() {
        let response =
            parse_duckduckgo(include_str!("../../tests/fixtures/search/duckduckgo.html")).unwrap();
        assert_eq!(response.hits.len(), 1);
        assert_eq!(
            response.hits[0].url.as_str(),
            "https://www.rust-lang.org/learn"
        );
        assert_eq!(response.hits[0].title, "Learn Rust");
        assert_eq!(response.hits[0].content, "Documentation & examples");
        assert_eq!(
            response.answers[0]["answer"],
            "Rust is a programming language."
        );
        assert_eq!(
            parse_duckduckgo(include_str!(
                "../../tests/fixtures/search/duckduckgo-captcha.html"
            ))
            .err(),
            Some("CAPTCHA"),
        );
    }

    #[test]
    fn google_cse_fixtures() {
        let token = parse_token(include_str!(
            "../../tests/fixtures/search/google-cse-token.js"
        ))
        .unwrap();
        assert_eq!(token.value, "fixture-token");
        assert_eq!(token.version, "fixture-version");
        assert_eq!(token.experiment, "test1,test2");
        let response =
            parse_cse(include_str!("../../tests/fixtures/search/google-cse.js")).unwrap();
        assert_eq!(response.hits.len(), 1);
        assert_eq!(
            response.hits[0].url.as_str(),
            "https://doc.rust-lang.org/book/"
        );
        assert_eq!(response.hits[0].content, "Ownership & borrowing");
        assert!(response.hits[0].thumbnail);
        assert_eq!(
            parse_cse(r#"_({"error":{"code":429}});"#).err(),
            Some("too many requests")
        );
    }

    #[test]
    fn yahoo_fixture() {
        let response = parse_yahoo(include_str!("../../tests/fixtures/search/yahoo.html")).unwrap();
        assert_eq!(response.hits.len(), 2);
        assert_eq!(
            response.hits[0].url.as_str(),
            "https://rust-lang.org/learn?key=c++"
        );
        assert_eq!(response.hits[0].content, "Tools & resources for Rust.");
        assert_eq!(response.hits[1].title, "Rust Book");
    }
}
