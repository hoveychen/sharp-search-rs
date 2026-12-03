//! String helpers with Python's notion of whitespace and length (code points), so that limits
//! and offsets match the original implementation.

/// `str.isspace()` in Python: Unicode White_Space plus the ASCII separators \x1c-\x1f.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `re.sub(r"\s+", " ", text)`.
pub fn inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// `str.strip()`.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `str.rstrip()`.
pub fn rstrip(text: &str) -> &str {
    text.trim_end_matches(is_space)
}

/// `" ".join(text.split())`.
pub fn squash(text: &str) -> String {
    text.split(is_space).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `len(text)` in Python.
pub fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `text[start:end]` in Python, by code points.
pub fn slice(text: &str, start: usize, end: usize) -> &str {
    let byte = |n: usize| text.char_indices().nth(n).map(|(i, _)| i).unwrap_or(text.len());
    let (s, e) = (byte(start), byte(end));
    if s >= e { "" } else { &text[s..e] }
}

/// The first `n` code points.
pub fn prefix(text: &str, n: usize) -> &str {
    slice(text, 0, n)
}

/// `urllib.parse.quote_plus`.
pub fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The parts of `urllib.parse.urlsplit` that the server relies on.
#[derive(Debug, Clone, PartialEq)]
pub struct Split {
    pub scheme: String,
    pub netloc: String,
    /// Lowercased, without brackets, like `SplitResult.hostname`.
    pub hostname: Option<String>,
    /// `Err` when the port isn't a number in 0-65535, where Python raises ValueError.
    pub port: Result<Option<u16>, ()>,
}

pub fn urlsplit(url: &str) -> Split {
    let url = url.trim_start_matches(|c: char| c <= ' ');
    let mut scheme = String::new();
    let mut rest = url;
    if let Some(colon) = url.find(':') {
        let candidate = &url[..colon];
        if !candidate.is_empty()
            && candidate.starts_with(|c: char| c.is_ascii_alphabetic())
            && candidate.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            scheme = candidate.to_ascii_lowercase();
            rest = &url[colon + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
    }
    let hostport = netloc.rsplit_once('@').map(|(_, h)| h).unwrap_or(&netloc);
    let (host, port_text) = if let Some(bracketed) = hostport.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((h, after)) => (h.to_string(), after.strip_prefix(':').map(str::to_string)),
            None => (String::new(), None),
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h.to_string(), Some(p.to_string())),
            None => (hostport.to_string(), None),
        }
    };
    let hostname = if host.is_empty() { None } else { Some(host.to_lowercase()) };
    let port = match port_text.as_deref() {
        None | Some("") => Ok(None),
        Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => p.parse::<u32>().ok().filter(|n| *n <= 65535).map(|n| Some(n as u16)).ok_or(()),
        Some(_) => Err(()),
    };
    Split { scheme, netloc, hostname, port }
}

/// `urllib.parse.urljoin`, through the WHATWG parser. None when the result isn't a valid URL.
pub fn urljoin(base: &str, href: &str) -> Option<String> {
    let base = url::Url::parse(base).ok()?;
    base.join(href).ok().map(String::from)
}

/// The URL without its fragment.
pub fn defrag(url: &str) -> &str {
    url.split_once('#').map(|(u, _)| u).unwrap_or(url)
}
