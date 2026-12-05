use std::sync::LazyLock;

use kuchikiki::{NodeRef, traits::TendrilSink};
use regex::Regex;
use serde_json::json;
use url::Url;

use super::{
    BAD_RESPONSE, Engine, EngineResult, Hit, Infobox, Query, Response, Source, array, check, form,
    get, html_text, jsonp, query_url, read_json, string,
};
use crate::text::{quote_plus, squash};

const WIKIMEDIA_AGENT: &str = "sharp-search-rs/0.1 (https://github.com/hoveychen/sharp-search-rs)";
const LOCALES: &str = include_str!("data/locales.tsv");
const CURRENCIES: &str = include_str!("data/currencies.tsv");

fn languages() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    LOCALES.lines().filter_map(|line| {
        let (tag, names) = line.split_once('\t')?;
        let (native, english) = names.split_once('\t')?;
        Some((tag, native, english))
    })
}

pub(super) fn locale(value: &str) -> Option<String> {
    let value = value.replace('_', "-").to_lowercase();
    languages()
        .find(|(tag, native, english)| {
            tag.eq_ignore_ascii_case(&value)
                || native.to_lowercase() == value
                || english.to_lowercase() == value
        })
        .map(|(tag, _, _)| tag.to_string())
}

pub(super) async fn wikipedia(engine: &Engine, query: &Query) -> EngineResult {
    let language = query.language();
    let mut url = Url::parse(&format!(
        "https://{language}.wikipedia.org/api/rest_v1/page/summary/"
    ))
    .unwrap();
    let title = if !query.text.chars().any(char::is_uppercase) {
        query
            .text
            .split_whitespace()
            .map(|word| {
                let mut chars = word.chars();
                chars
                    .next()
                    .into_iter()
                    .flat_map(char::to_uppercase)
                    .chain(chars)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        query.text.clone()
    };
    url.path_segments_mut().unwrap().pop_if_empty().push(&title);
    let (status, body) = get(engine
        .client
        .get(url.as_str())
        .header("user-agent", WIKIMEDIA_AGENT))
    .await?;
    if status.as_u16() == 404
        || (status.as_u16() == 400
            && read_json(&body).is_ok_and(|d| d["detail"] == "title-invalid-characters"))
    {
        return Ok(Response::default());
    }
    check(status)?;
    parse_wikipedia(&body)
}

fn parse_wikipedia(body: &str) -> EngineResult {
    let data = read_json(body)?;
    let display = string(&data["titles"]["display"]);
    let title = html_text(if display.is_empty() {
        string(&data["title"])
    } else {
        display
    });
    let url = data["content_urls"]["desktop"]["page"]
        .as_str()
        .ok_or(BAD_RESPONSE)?;
    let mut response = Response::default();
    if data["type"] == "standard" {
        response.infoboxes.push(Infobox {
            id: url.to_string(),
            title,
            content: string(&data["extract"]).to_string(),
            image: data["thumbnail"]["source"].is_string(),
        });
    } else if let Some(hit) = Hit::new(url, title, string(&data["description"]).to_string()) {
        response.hits.push(hit);
    }
    Ok(response)
}

pub(super) async fn wikidata(engine: &Engine, query: &Query) -> EngineResult {
    let language = query.language();
    // Only the label, description, canonical ID and image ordering affect rendered MCP text.
    let text = serde_json::to_string(&query.text).unwrap();
    let sparql = format!(
        r#"
SELECT ?item ?itemLabel ?itemDescription ?article ?image WHERE {{
    SERVICE wikibase:mwapi {{
        bd:serviceParam wikibase:endpoint "www.wikidata.org";
            wikibase:api "EntitySearch";
            wikibase:limit 1;
            mwapi:search {text};
            mwapi:language "{language}".
        ?item wikibase:apiOutputItem mwapi:item.
    }}
    OPTIONAL {{ ?article schema:about ?item; schema:isPartOf <https://{language}.wikipedia.org/>. }}
    OPTIONAL {{ ?item wdt:P18 ?image. }}
    SERVICE wikibase:label {{ bd:serviceParam wikibase:language "{language},en". }}
}}
LIMIT 1
"#
    );
    let (status, body) = get(form(
        engine
            .client
            .post("https://query.wikidata.org/sparql")
            .header("user-agent", WIKIMEDIA_AGENT)
            .header("accept", "application/sparql-results+json"),
        &[("query", &sparql)],
    ))
    .await?;
    check(status)?;
    parse_wikidata(&body)
}

fn parse_wikidata(body: &str) -> EngineResult {
    let data = read_json(body)?;
    let bindings = data["results"]["bindings"].as_array().ok_or(BAD_RESPONSE)?;
    let infoboxes = bindings
        .iter()
        .filter_map(|item| {
            let id = string(&item["item"]["value"]);
            let content = string(&item["itemDescription"]["value"]);
            if id.is_empty()
                || content.is_empty()
                || ["Q4115189", "Q13406268", "Q15397819", "Q17339402"]
                    .iter()
                    .any(|dummy| id.rsplit('/').next() == Some(dummy))
            {
                return None;
            }
            let article = string(&item["article"]["value"]);
            let canonical = if article.is_empty() { id } else { article };
            Some(Infobox {
                id: canonical.replacen("http://", "https://", 1),
                title: string(&item["itemLabel"]["value"]).to_string(),
                content: content.to_string(),
                image: item["image"]["value"].is_string(),
            })
        })
        .collect();
    Ok(Response {
        infoboxes,
        ..Response::default()
    })
}

pub(super) struct Currency {
    amount: f64,
    from: (&'static str, &'static str),
    to: (&'static str, &'static str),
}

impl Currency {
    pub(super) fn parse(text: &str) -> Option<Self> {
        static SYNTAX: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)([0-9]+(?:\.[0-9]+)?) ([^.\p{N}]+?) (?:in|to) ([^.\p{N}]+)").unwrap()
        });
        let captures = SYNTAX.captures(text)?;
        let amount: f64 = captures[1].parse().ok()?;
        amount.is_finite().then_some(Self {
            amount,
            from: currency_code(&captures[2])?,
            to: currency_code(&captures[3])?,
        })
    }
}

fn currency_code(value: &str) -> Option<(&'static str, &'static str)> {
    let normalized = value.trim().to_lowercase();
    let value = match normalized.as_str() {
        "$" | "$ us" | "dollar" | "dollars" | "us dollars" => "usd",
        "euros" | "€" => "eur",
        "pounds" | "pound" | "£" => "gbp",
        "yen" => "jpy",
        "yuan" | "renminbi" | "rmb" => "cny",
        value => value,
    };
    CURRENCIES
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(code, name)| code.eq_ignore_ascii_case(value) || name.to_lowercase() == value)
}

pub(super) async fn currency(engine: &Engine, query: &Currency) -> EngineResult {
    let url = format!(
        "https://duckduckgo.com/js/spice/currency/1/{}/{}",
        query.from.0, query.to.0
    );
    let (status, body) = get(engine.client.get(url.as_str())).await?;
    check(status)?;
    parse_currency(&body, query)
}

fn parse_currency(body: &str, query: &Currency) -> EngineResult {
    let data = jsonp(body)?;
    let rates = data["to"].as_array().ok_or(BAD_RESPONSE)?;
    let mut response = Response::default();
    if let Some(rate) = rates.first() {
        let rate = &rate["mid"];
        let rate: f64 = rate
            .as_f64()
            .or_else(|| rate.as_str()?.parse().ok())
            .filter(|rate| rate.is_finite())
            .ok_or(BAD_RESPONSE)?;
        let (from, from_name) = query.from;
        let (to, to_name) = query.to;
        let amount = query.amount;
        let converted = amount * rate;
        response.answers.push(json!({"answer": format!("{amount:?} {from} = {converted:?} {to} (1 {from_name} : {rate:?} {to_name})")}));
    }
    Ok(response)
}

pub(super) struct Translation {
    from: (&'static str, String),
    to: (&'static str, String),
    text: String,
}

impl Translation {
    pub(super) fn parse(text: &str) -> Option<Self> {
        static SYNTAX: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)([a-z]+)-([a-z]+) (.+)$").unwrap());
        let captures = SYNTAX.captures(text)?;
        let language = |value: &str| {
            languages().find_map(|(tag, native, english)| {
                let code = tag.split('-').next()?;
                (code.eq_ignore_ascii_case(value)
                    || native.eq_ignore_ascii_case(value)
                    || english.eq_ignore_ascii_case(value))
                .then(|| (code, english.to_lowercase()))
            })
        };
        Some(Self {
            from: language(&captures[1])?,
            to: language(&captures[2])?,
            text: captures[3].to_string(),
        })
    }
}

pub(super) async fn translate(
    engine: &Engine,
    source: Source,
    query: &Translation,
) -> EngineResult {
    let (from, to) = (query.from.0, query.to.0);
    let (status, body) = match source {
        Source::Lingva => {
            let mut url = Url::parse("https://lingva.ml/api/v1/").unwrap();
            url.path_segments_mut()
                .unwrap()
                .pop_if_empty()
                .extend([from, to, &query.text]);
            get(engine.client.get(url.as_str())).await?
        }
        Source::DictZone => {
            let url = format!(
                "https://dictzone.com/{}-{}-dictionary/{}",
                query.from.1,
                query.to.1,
                quote_plus(&query.text)
            );
            get(engine.client.get(url.as_str())).await?
        }
        Source::MyMemory => {
            let pair = format!("{from}|{to}");
            get(engine.client.get(query_url(
                "https://api.mymemory.translated.net/get",
                &[("q", query.text.as_str()), ("langpair", &pair)],
            )))
            .await?
        }
        _ => unreachable!("translation engine"),
    };
    check(status)?;
    match source {
        Source::Lingva => parse_lingva(&body),
        Source::DictZone => parse_dictzone(&body),
        Source::MyMemory => parse_mymemory(&body),
        _ => unreachable!("translation engine"),
    }
}

// SearXNG serializes these as objects in answers. The existing MCP formatter only reads
// objects with an "answer" string, so translation objects are intentionally invisible there.
fn translations(items: Vec<String>) -> Response {
    let answers = if items.is_empty() {
        Vec::new()
    } else {
        vec![
            json!({"translations": items.into_iter().map(|text| json!({"text": text})).collect::<Vec<_>>()}),
        ]
    };
    Response {
        answers,
        ..Response::default()
    }
}

fn parse_lingva(body: &str) -> EngineResult {
    let data = read_json(body)?;
    let text = string(&data["translation"]);
    if text.is_empty() {
        return Ok(Response::default());
    }
    let mut items = vec![text.to_string()];
    items.extend(
        array(&data["info"]["extraTranslations"])
            .iter()
            .flat_map(|group| array(&group["list"]))
            .filter_map(|item| item["word"].as_str().map(str::to_string)),
    );
    Ok(translations(items))
}

fn parse_mymemory(body: &str) -> EngineResult {
    let data = read_json(body)?;
    if data["responseStatus"].as_u64() == Some(429) {
        return Err("too many requests");
    }
    let text = data["responseData"]["translatedText"]
        .as_str()
        .ok_or(BAD_RESPONSE)?;
    Ok(translations(vec![html_text(text)]))
}

fn parse_dictzone(body: &str) -> EngineResult {
    let doc = kuchikiki::parse_html().one(body).document_node;
    let mut items = Vec::new();
    for row in doc.select("#r tr").unwrap() {
        let cells = row
            .as_node()
            .children()
            .filter(|child| {
                child
                    .as_element()
                    .is_some_and(|element| element.name.local.as_ref() == "td")
            })
            .collect::<Vec<_>>();
        let [from, to] = cells.as_slice() else {
            continue;
        };
        let term = dictzone_text(from);
        let definition = super::web::node(to, "p")
            .map(|entry| dictzone_text(&entry))
            .unwrap_or_default();
        if !term.is_empty() {
            items.push(if definition.is_empty() {
                term
            } else {
                format!("{term} : {definition}")
            });
        }
    }
    Ok(translations(items))
}

fn dictzone_text(node: &NodeRef) -> String {
    for child in node.children() {
        if child
            .as_element()
            .is_some_and(|element| matches!(element.name.local.as_ref(), "i" | "span" | "button"))
        {
            child.detach();
        }
    }
    squash(&node.text_contents())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wikipedia_fixture() {
        let response =
            parse_wikipedia(include_str!("../../tests/fixtures/search/wikipedia.json")).unwrap();
        assert!(response.hits.is_empty());
        assert_eq!(response.infoboxes[0].title, "Eiffel Tower");
        assert!(
            response.infoboxes[0]
                .content
                .starts_with("The Eiffel Tower is a lattice tower")
        );
        assert_eq!(
            response.infoboxes[0].id,
            "https://en.wikipedia.org/wiki/Eiffel_Tower"
        );
    }

    #[test]
    fn wikidata_fixture() {
        let response =
            parse_wikidata(include_str!("../../tests/fixtures/search/wikidata.json")).unwrap();
        assert_eq!(response.infoboxes.len(), 1);
        assert_eq!(response.infoboxes[0].title, "Eiffel Tower");
        assert_eq!(response.infoboxes[0].content, "tower in Paris, France");
        assert_eq!(
            response.infoboxes[0].id,
            "https://en.wikipedia.org/wiki/Eiffel_Tower"
        );
    }

    #[test]
    fn currency_fixture() {
        let query = Currency::parse("convert 10 usd to EUR").unwrap();
        let response = parse_currency(
            include_str!("../../tests/fixtures/search/currency.js"),
            &query,
        )
        .unwrap();
        assert_eq!(
            response.answers[0]["answer"],
            "10.0 USD = 9.235362691999999 EUR (1 US Dollar : 0.9235362692 Euro)"
        );
        assert!(Currency::parse("5 km to m").is_none());
    }

    #[test]
    fn lingva_fixture() {
        let response =
            parse_lingva(include_str!("../../tests/fixtures/search/lingva.json")).unwrap();
        assert_eq!(
            response.answers[0]["translations"],
            json!([{"text": "Hallo"}, {"text": "Guten Tag"}])
        );
    }

    #[test]
    fn dictzone_fixture() {
        let response =
            parse_dictzone(include_str!("../../tests/fixtures/search/dictzone.html")).unwrap();
        assert_eq!(
            response.answers[0]["translations"],
            json!([{"text": "hello : hallo"}])
        );
    }

    #[test]
    fn mymemory_fixture() {
        let response =
            parse_mymemory(include_str!("../../tests/fixtures/search/mymemory.json")).unwrap();
        assert_eq!(
            response.answers[0]["translations"],
            json!([{"text": "hallo"}])
        );
    }
}
