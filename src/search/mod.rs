//! Native implementations of the engines enabled in the baseline SearXNG general category.

mod reference;
mod web;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;
use wreq::{Client, RequestBuilder, StatusCode};

use crate::fetch::BROWSER;
use crate::server::ToolError;
use crate::text::squash;

const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const SHORTCUT_ERROR: &str = "\"!!\" shortcuts are not supported. Remove \"!!\" from the query";
const BAD_RESPONSE: &str = "parsing error";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Wikipedia,
    Currency,
    Wikidata,
    DuckDuckGo,
    GoogleCse,
    Lingva,
    Yahoo,
    DictZone,
    MyMemory,
}

impl Source {
    const ALL: [Self; 9] = [
        Self::Wikipedia,
        Self::Currency,
        Self::Wikidata,
        Self::DuckDuckGo,
        Self::GoogleCse,
        Self::Lingva,
        Self::Yahoo,
        Self::DictZone,
        Self::MyMemory,
    ];

    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Wikipedia => ("wikipedia", "wp"),
            Self::Currency => ("currency", "cc"),
            Self::Wikidata => ("wikidata", "wd"),
            Self::DuckDuckGo => ("duckduckgo", "ddg"),
            Self::GoogleCse => ("google cse", "goc"),
            Self::Lingva => ("lingva", "lv"),
            Self::Yahoo => ("yahoo", "yh"),
            Self::DictZone => ("dictzone", "dc"),
            Self::MyMemory => ("mymemory translated", "tl"),
        }
    }

    fn accepts(self, query: &Query) -> bool {
        match self {
            Self::Currency => query.currency.is_some(),
            Self::Lingva | Self::DictZone | Self::MyMemory => query.translation.is_some(),
            Self::DuckDuckGo => query.text.chars().count() < 500,
            _ => true,
        }
    }

    fn timeout(self) -> Duration {
        Duration::from_secs(match self {
            Self::Lingva => 6,
            Self::MyMemory => 5,
            _ => 3,
        })
    }

    async fn search(self, engine: &Engine, query: &Query) -> EngineResult {
        match self {
            Self::Wikipedia => reference::wikipedia(engine, query).await,
            Self::Currency => reference::currency(engine, query.currency.as_ref().unwrap()).await,
            Self::Wikidata => reference::wikidata(engine, query).await,
            Self::DuckDuckGo => web::duckduckgo(engine, query).await,
            Self::GoogleCse => web::google_cse(engine, query).await,
            Self::Lingva | Self::DictZone | Self::MyMemory => {
                reference::translate(engine, self, query.translation.as_ref().unwrap()).await
            }
            Self::Yahoo => web::yahoo(engine, query).await,
        }
    }
}

struct Query {
    text: String,
    locale: Option<String>,
    selected: Vec<Source>,
    currency: Option<reference::Currency>,
    translation: Option<reference::Translation>,
}

impl Query {
    fn parse(raw: &str) -> Result<Self, ToolError> {
        let mut selected = Vec::new();
        let mut locale = None;
        let mut words = Vec::new();
        for word in raw.split_whitespace() {
            if word.starts_with("!!") {
                return Err(SHORTCUT_ERROR.into());
            }
            if let Some(tag) = word.strip_prefix(':').and_then(reference::locale) {
                locale = Some(tag);
                continue;
            }
            if let Some(bang) = word.strip_prefix('!') {
                let name = bang.to_ascii_lowercase().replace(['_', '-'], " ");
                let matches = Source::ALL
                    .into_iter()
                    .filter(|source| {
                        let (full, short) = source.names();
                        name == full
                            || name == short
                            || match name.as_str() {
                                "general" => true,
                                "web" => matches!(
                                    source,
                                    Source::DuckDuckGo | Source::GoogleCse | Source::Yahoo
                                ),
                                "translate" => matches!(
                                    source,
                                    Source::Lingva | Source::DictZone | Source::MyMemory
                                ),
                                _ => false,
                            }
                    })
                    .collect::<Vec<_>>();
                if !matches.is_empty() {
                    selected.extend(matches);
                    continue;
                }
            }
            words.push(word);
        }
        let text = words.join(" ");
        if text.is_empty() {
            return Err("the search engine failed: HTTP 400".into());
        }
        Ok(Self {
            currency: reference::Currency::parse(&text),
            translation: reference::Translation::parse(&text),
            text,
            locale,
            selected: if selected.is_empty() {
                Source::ALL.to_vec()
            } else {
                selected
            },
        })
    }

    fn language(&self) -> &str {
        self.locale
            .as_deref()
            .unwrap_or("en")
            .split('-')
            .next()
            .unwrap()
    }
}

pub struct Engine {
    client: Client,
    google_token: Mutex<Option<web::CachedToken>>,
}

impl Engine {
    pub fn new() -> Arc<Self> {
        let redirect = wreq::redirect::Policy::custom(|attempt| {
            let from = attempt.previous.first().and_then(|uri| uri.host());
            let Ok(to) = Url::parse(&attempt.uri.to_string()) else {
                return attempt.stop();
            };
            let allowed = match (from, to.host_str()) {
                (Some("search.yahoo.com"), Some(host)) => {
                    host == "search.yahoo.com"
                        || host.ends_with(".search.yahoo.com")
                        || host == "geo.yahoo.com"
                }
                (Some("www.google.com"), Some("cse.google.com")) => true,
                (Some("lingva.ml"), Some("lingva.ml" | "lingva.thedaviddelta.com")) => true,
                (a, b) => a.is_some() && a == b,
            };
            if allowed
                && to.scheme() == "https"
                && to.port().is_none()
                && to.username().is_empty()
                && to.password().is_none()
                && attempt.previous.len() <= 4
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let client = Client::builder()
            .emulation(BROWSER)
            .no_proxy()
            .cookie_store(true)
            .redirect(redirect)
            .build()
            .expect("search HTTP client");
        Arc::new(Self {
            client,
            google_token: Mutex::new(None),
        })
    }

    pub async fn search(self: Arc<Self>, raw: String) -> Result<Vec<u8>, ToolError> {
        let query = Query::parse(&raw)?;
        let mut running = FuturesUnordered::new();
        for source in Source::ALL
            .into_iter()
            .filter(|s| query.selected.contains(s) && s.accepts(&query))
        {
            let (query, engine) = (&query, &*self);
            running.push(async move {
                let outcome = tokio::time::timeout(source.timeout(), source.search(engine, query))
                    .await
                    .unwrap_or(Err("timeout"));
                (source, outcome)
            });
        }
        let mut outcomes = Vec::new();
        while let Some(outcome) = running.next().await {
            outcomes.push(outcome);
        }
        serde_json::to_vec(&aggregate(outcomes)).map_err(|error| error.to_string())
    }
}

#[derive(Default)]
struct Response {
    hits: Vec<Hit>,
    answers: Vec<Value>,
    infoboxes: Vec<Infobox>,
}

type EngineResult = Result<Response, &'static str>;

struct Hit {
    url: Url,
    title: String,
    content: String,
    thumbnail: bool,
}

impl Hit {
    fn new(url: &str, title: String, content: String) -> Option<Self> {
        let url = Url::parse(url).ok()?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return None;
        }
        Some(Self {
            url,
            title,
            content,
            thumbnail: false,
        })
    }
}

struct Infobox {
    id: String,
    title: String,
    content: String,
    image: bool,
}

struct Ranked {
    hit: Hit,
    positions: usize,
    reciprocal_sum: f64,
}

fn aggregate(outcomes: Vec<(Source, EngineResult)>) -> Value {
    let mut ranked = Vec::<Ranked>::new();
    let mut indices = HashMap::new();
    let mut failures = Vec::new();
    let mut answers = Vec::new();
    let mut answer_texts = HashSet::new();
    let mut infoboxes = Vec::<Infobox>::new();

    for (source, outcome) in outcomes {
        let response = match outcome {
            Ok(response) => response,
            Err(reason) => {
                failures.push([source.names().0, reason]);
                continue;
            }
        };
        answers.extend(response.answers.into_iter().filter(|answer| {
            answer["answer"]
                .as_str()
                .is_none_or(|text| answer_texts.insert(text.to_string()))
        }));
        for item in response.infoboxes {
            if let Some(existing) = infoboxes.iter_mut().find(|current| current.id == item.id) {
                if item.content.len() > existing.content.len() {
                    existing.content = item.content;
                }
                existing.image |= item.image;
            } else {
                infoboxes.push(item);
            }
        }
        for (index, hit) in response.hits.into_iter().enumerate() {
            let reciprocal = 1.0 / (index + 1) as f64;
            let key = hit.url[url::Position::BeforeHost..].to_string();
            let position = indices.entry(key).or_insert(ranked.len());
            if let Some(existing) = ranked.get_mut(*position) {
                existing.positions += 1;
                existing.reciprocal_sum += reciprocal;
                if hit.url.scheme() == "https" {
                    existing.hit.url = hit.url;
                }
                if hit.content.len() > existing.hit.content.len() {
                    existing.hit.content = hit.content;
                }
                if existing.hit.title.is_empty() {
                    existing.hit.title = hit.title;
                }
                existing.hit.thumbnail |= hit.thumbnail;
            } else {
                ranked.push(Ranked {
                    hit,
                    positions: 1,
                    reciprocal_sum: reciprocal,
                });
            }
        }
    }
    failures.sort_unstable();
    infoboxes.sort_by_key(|item| !item.image);
    ranked.sort_by(|a, b| {
        let score = |r: &Ranked| r.positions as f64 * r.reciprocal_sum;
        score(b).total_cmp(&score(a))
    });
    // SearXNG groups web results by the presence of a thumbnail after ranking them.
    let mut results = Vec::new();
    let mut groups = [None::<(usize, usize)>; 2];
    for Ranked { hit, .. } in ranked {
        let group = usize::from(hit.thumbnail);
        let item = json!({"url": hit.url.as_str(), "title": hit.title, "content": hit.content});
        if let Some((index, remaining)) =
            groups[group].filter(|&(i, n)| n > 0 && results.len() - i < 20)
        {
            results.insert(index, item);
            for (end, _) in groups.iter_mut().flatten() {
                if *end >= index {
                    *end += 1;
                }
            }
            groups[group] = Some((index + 1, remaining - 1));
        } else {
            results.push(item);
            groups[group] = Some((results.len(), 7));
        }
    }
    json!({
        "results": results,
        "answers": answers,
        "infoboxes": infoboxes.into_iter().map(|item| json!({"infobox": item.title, "content": item.content})).collect::<Vec<_>>(),
        "unresponsive_engines": failures,
    })
}

fn query_url(base: &str, params: &[(&str, &str)]) -> String {
    let mut url = Url::parse(base).unwrap();
    url.query_pairs_mut().extend_pairs(params.iter().copied());
    url.into()
}

fn form(request: RequestBuilder, fields: &[(&str, &str)]) -> RequestBuilder {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish();
    request
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
}

async fn get(request: RequestBuilder) -> Result<(StatusCode, String), &'static str> {
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "timeout"
        } else {
            "HTTP connection error"
        }
    })?;
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE as u64)
    {
        return Err(BAD_RESPONSE);
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "HTTP protocol error")?;
        if body.len() + chunk.len() > MAX_RESPONSE {
            return Err(BAD_RESPONSE);
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn check(status: StatusCode) -> Result<(), &'static str> {
    match status.as_u16() {
        200..=299 => Ok(()),
        401 | 403 => Err("access denied"),
        429 => Err("too many requests"),
        _ => Err("HTTP error"),
    }
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn read_json(body: &str) -> Result<Value, &'static str> {
    serde_json::from_str(body).map_err(|_| BAD_RESPONSE)
}

fn jsonp(body: &str) -> Result<Value, &'static str> {
    let start = body.find('{').ok_or(BAD_RESPONSE)?;
    let end = body.rfind('}').ok_or(BAD_RESPONSE)?;
    read_json(&body[start..=end])
}

fn html_text(text: &str) -> String {
    use kuchikiki::traits::TendrilSink;
    squash(
        &kuchikiki::parse_html()
            .one(text)
            .document_node
            .text_contents(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::search_text;

    #[test]
    fn query_engine_selection_and_encoding() {
        let query = Query::parse("!ddg :en-US C++ & Rust !wp").unwrap();
        assert!(query.selected == [Source::DuckDuckGo, Source::Wikipedia]);
        assert_eq!(query.text, "C++ & Rust");
        assert_eq!(query.locale.as_deref(), Some("en-US"));
        let url = query_url("https://example.com/search", &[("q", &query.text)]);
        assert_eq!(
            url.as_str(),
            "https://example.com/search?q=C%2B%2B+%26+Rust"
        );
        let query = Query::parse("en-de hello").unwrap();
        assert!(Source::Lingva.accepts(&query));
        assert!(!Source::Currency.accepts(&query));
    }

    #[test]
    fn merges_hits_and_formats_empty_failures() {
        let make_hit = |url, content: &str| Hit::new(url, "Rust".into(), content.into()).unwrap();
        let yahoo = Response {
            hits: vec![
                make_hit("https://example.com/other", "Other"),
                make_hit("http://example.org/", "Short"),
            ],
            ..Response::default()
        };
        let google = Response {
            hits: vec![make_hit("https://example.org/", "Longer snippet")],
            ..Response::default()
        };
        let result = aggregate(vec![
            (Source::Yahoo, Ok(yahoo)),
            (Source::GoogleCse, Ok(google)),
            (Source::DuckDuckGo, Err("CAPTCHA")),
        ]);
        assert_eq!(result["results"].as_array().unwrap().len(), 2);
        let text = search_text(&serde_json::to_vec(&result).unwrap(), 1).unwrap();
        assert_eq!(text, "1. Rust\n   https://example.org/\n   Longer snippet");
        let result = aggregate(vec![
            (Source::GoogleCse, Err("timeout")),
            (Source::DuckDuckGo, Err("CAPTCHA")),
        ]);
        let text = search_text(&serde_json::to_vec(&result).unwrap(), 8).unwrap();
        assert_eq!(
            text,
            "No results found. Engines that failed: duckduckgo: CAPTCHA; google cse: timeout"
        );
    }
}
