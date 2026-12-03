//! HTML to Markdown: the page's text, without menus, scripts and other page furniture.

use std::collections::HashMap;
use std::sync::LazyLock;

use kuchikiki::traits::TendrilSink;
use kuchikiki::{NodeData, NodeRef};
use regex::Regex;

use crate::text::{chars, defrag, inline, rstrip, strip, urljoin};

/// The longest link address written out. Longer ones are usually ads or trackers.
pub const MAX_ADDRESS: usize = 500;
/// The most text in a table cell for its row to be one line. A table that lays out a page has cells with more.
const CELL: usize = 1000;

const DROPPED: &[&str] = &[
    "script", "style", "noscript", "svg", "canvas", "iframe", "object", "head", "nav", "footer", "aside", "button", "select", "textarea",
];
const DROPPED_ROLES: &[&str] = &["navigation", "banner", "contentinfo", "complementary", "search", "dialog"];
const HEADINGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];
const BLOCKS: &[&str] = &[
    "address", "article", "blockquote", "details", "div", "dl", "dd", "dt", "fieldset", "figcaption", "figure", "form", "header", "hr",
    "main", "ol", "p", "section", "summary", "table", "td", "th", "ul",
];

// React's streaming SSR moves late content into place with $RC(boundary, content) and
// $RS(segment, placeholder).
static STREAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\$(RC|RS)\("([^"]+)","([^"]+)"\)"#).unwrap());
static MULTIPLE_BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

pub fn parse(html: &str) -> NodeRef {
    kuchikiki::parse_html().one(html).document_node
}

fn tag(node: &NodeRef) -> Option<String> {
    node.as_element().map(|e| e.name.local.to_string())
}

fn attr(node: &NodeRef, name: &str) -> Option<String> {
    node.as_element().and_then(|e| e.attributes.borrow().get(name).map(str::to_string))
}

/// The children of a node. A `<template>`'s are in its contents, as an HTML parser that isn't a
/// browser (lxml) would have them.
fn kids(node: &NodeRef) -> Vec<NodeRef> {
    match node.as_element().and_then(|e| e.template_contents.clone()) {
        Some(contents) => contents.children().collect(),
        None => node.children().collect(),
    }
}

/// Every node, in document order, template contents included.
fn all_nodes(node: &NodeRef, out: &mut Vec<NodeRef>) {
    out.push(node.clone());
    for child in kids(node) {
        all_nodes(&child, out);
    }
}

fn elements_named(root: &NodeRef, names: &[&str]) -> Vec<NodeRef> {
    let mut all = Vec::new();
    all_nodes(root, &mut all);
    all.into_iter().filter(|n| tag(n).is_some_and(|t| names.contains(&t.as_str()))).collect()
}

fn text_content(node: &NodeRef) -> String {
    let mut all = Vec::new();
    all_nodes(node, &mut all);
    all.iter().filter_map(|n| n.as_text().map(|t| t.borrow().clone())).collect()
}

fn render_children(node: &NodeRef, base: &str, out: &mut Vec<String>) {
    for child in kids(node) {
        match child.data() {
            NodeData::Text(text) => out.push(inline(&text.borrow())),
            NodeData::Element(_) | NodeData::Document(_) | NodeData::DocumentFragment => render(&child, base, out),
            _ => {}
        }
    }
}

fn render(node: &NodeRef, base: &str, out: &mut Vec<String>) {
    let Some(tag) = tag(node) else {
        if matches!(node.data(), NodeData::Document(_) | NodeData::DocumentFragment) {
            render_children(node, base, out);
        }
        return;
    };
    let tag = tag.as_str();
    if DROPPED.contains(&tag)
        || attr(node, "role").is_some_and(|r| DROPPED_ROLES.contains(&r.as_str()))
        || attr(node, "hidden").is_some()
        || attr(node, "aria-hidden").as_deref() == Some("true")
    {
        return;
    }
    // Streamed pages put content in <template>, but one with only text holds data, like a site's settings as JSON.
    if tag == "template" && kids(node).iter().all(|k| k.as_text().is_some()) {
        return;
    }
    if tag == "pre" {
        out.push(format!("\n\n```\n{}\n```\n\n", text_content(node).trim_matches('\n')));
        return;
    }
    if tag == "tr" {
        if let Some(row) = cells(node, base) {
            if row.iter().any(|c| !c.is_empty()) {
                out.push(format!("\n| {}", row.join(" | ")));
            }
            return;
        }
    }
    if tag == "br" {
        out.push("\n".into());
    } else if BLOCKS.contains(&tag) {
        out.push("\n\n".into());
    } else if HEADINGS.contains(&tag) {
        let level: usize = tag[1..].parse().unwrap_or(1);
        out.push(format!("\n\n{} ", "#".repeat(level)));
    } else if tag == "li" {
        out.push("\n- ".into());
    }

    let start = out.len();
    render_children(node, base, out);
    if tag == "a" {
        let href = urljoin(base, &attr(node, "href").unwrap_or_default());
        let label = strip(&out[start..].concat()).to_string();
        if let Some(href) = href {
            if !label.is_empty()
                && (href.starts_with("http://") || href.starts_with("https://"))
                && defrag(&href) != defrag(base)
                && chars(&href) <= MAX_ADDRESS
            {
                // A link within the site is written from the site's root, when that leads back to the same address.
                let root = urljoin(base, "/").unwrap_or_default();
                let origin = root.strip_suffix('/').unwrap_or(&root);
                let path = href.strip_prefix(origin).unwrap_or(&href);
                let shown = if !path.is_empty() && urljoin(base, path).as_deref() == Some(href.as_str()) { path } else { href.as_str() };
                let link = format!("[{label}]({shown})");
                out.truncate(start);
                out.push(link);
            }
        }
    }
    if BLOCKS.contains(&tag) || HEADINGS.contains(&tag) {
        out.push("\n\n".into());
    }
}

/// The cells of a table row, when the row is one line. None for a row that lays out a page, with
/// a long text, code or another table: its cells are blocks.
fn cells(row: &NodeRef, base: &str) -> Option<Vec<String>> {
    let mut inside = Vec::new();
    for child in kids(row) {
        all_nodes(&child, &mut inside);
    }
    let found: Vec<_> = inside.iter().filter(|n| matches!(tag(n).as_deref(), Some("td" | "th"))).cloned().collect();
    if found.is_empty()
        || inside.iter().any(|n| matches!(tag(n).as_deref(), Some("pre" | "table")))
        || found.iter().any(|c| chars(&inline(&text_content(c))) > CELL)
    {
        return None;
    }
    Some(found.iter().map(|c| inline(&text_of(std::slice::from_ref(c), base))).collect())
}

fn move_into_place(source: &NodeRef, anchor: &NodeRef) {
    for child in kids(source) {
        anchor.insert_before(child);
    }
    source.detach();
}

fn comment(node: &NodeRef) -> Option<String> {
    node.as_comment().map(|c| c.borrow().clone())
}

fn place_streamed(document: &NodeRef) {
    let mut nodes = Vec::new();
    all_nodes(document, &mut nodes);
    let mut found: HashMap<String, NodeRef> = HashMap::new();
    for node in &nodes {
        if let Some(id) = attr(node, "id").filter(|id| !id.is_empty()) {
            found.insert(id, node.clone());
        }
    }
    for script in nodes.iter().filter(|n| tag(n).as_deref() == Some("script")) {
        let code = script.first_child().and_then(|c| c.as_text().map(|t| t.borrow().clone())).unwrap_or_default();
        for call in STREAMED.captures_iter(&code) {
            let (kind, first, second) = (&call[1], &call[2], &call[3]);
            let (moved, there) = if kind == "RS" { (found.get(first), found.get(second)) } else { (found.get(second), found.get(first)) };
            let (Some(moved), Some(there)) = (moved, there) else { continue };
            if moved.parent().is_none() || there.parent().is_none() {
                continue;
            }
            if kind == "RS" {
                move_into_place(moved, there);
                there.detach();
                continue;
            }
            // The loading fallback runs up to the matching <!--/$--> comment.
            let mut loading = vec![there.clone()];
            let (mut depth, mut end) = (0i32, None);
            let mut sibling = there.next_sibling();
            while let Some(node) = sibling {
                if let Some(text) = comment(&node) {
                    if text == "/$" && depth == 0 {
                        end = Some(node);
                        break;
                    }
                    depth += match text.as_str() {
                        "$" | "$?" | "$!" => 1,
                        "/$" => -1,
                        _ => 0,
                    };
                }
                sibling = node.next_sibling();
                loading.push(node);
            }
            if let Some(end) = end {
                for node in loading {
                    node.detach();
                }
                move_into_place(moved, &end);
            }
        }
    }
}

pub fn text_of(nodes: &[NodeRef], base: &str) -> String {
    let mut out = Vec::new();
    for node in nodes {
        render(node, base, &mut out);
    }
    let joined = out.concat();
    let mut lines = Vec::new();
    let mut code = false;
    for line in joined.split('\n') {
        let mut line = line;
        if strip(line) == "```" {
            line = "```";
            code = !code;
        }
        lines.push(if code { rstrip(line) } else { strip(line) });
    }
    strip(&MULTIPLE_BLANKS.replace_all(&lines.join("\n"), "\n\n")).to_string()
}

/// The page's title and its text as Markdown.
pub fn page_text(html: &str, base: &str) -> (String, String) {
    let document = parse(html);
    let title = elements_named(&document, &["title"]).first().map(text_content).unwrap_or_default();
    place_streamed(&document);
    let mut text = text_of(std::slice::from_ref(&document), base);
    let mut mains = elements_named(&document, &["main"]);
    if mains.is_empty() {
        mains = elements_named(&document, &["article"]);
    }
    if mains.len() == 1 {
        let main = text_of(&mains, base);
        if chars(&main) * 2 > chars(&text) {
            text = main;
        }
    }
    (strip(&inline(&title)).to_string(), text)
}

/// How many links lead to other pages, menus included. A bot check has next to none.
pub fn links(html: &str) -> usize {
    let document = parse(html);
    elements_named(&document, &["a"])
        .iter()
        .filter(|a| {
            let address = strip(&attr(a, "href").unwrap_or_default()).to_lowercase();
            !address.is_empty() && !["#", "javascript:", "mailto:", "tel:"].iter().any(|p| address.starts_with(p))
        })
        .count()
}
