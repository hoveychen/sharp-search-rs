//! The two transports: stdio (newline-delimited JSON-RPC) and Streamable HTTP without streaming
//! or sessions, where each POST gets one JSON response.

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use tokio::io::AsyncBufReadExt;

use crate::pyjson::dumps;
use crate::server::Server;
use crate::text::urlsplit;

const MAX_BODY: usize = 1 << 20;

/// Points fd 1 at stderr, so that stray output stays out of the protocol stream, and returns the
/// protocol stream.
#[cfg(unix)]
pub fn protocol_output() -> std::fs::File {
    use std::os::fd::FromRawFd;
    unsafe {
        let out = libc::dup(1);
        libc::dup2(2, 1);
        std::fs::File::from_raw_fd(out)
    }
}

/// The protocol stream: a copy of the stdout handle.
#[cfg(windows)]
pub fn protocol_output() -> std::fs::File {
    use std::os::windows::io::AsHandle;
    let handle = std::io::stdout().as_handle().try_clone_to_owned().expect("stdout handle");
    std::fs::File::from(handle)
}

pub async fn serve_stdio(server: Arc<Server>, out: std::fs::File) {
    let out = Arc::new(Mutex::new(out));
    let mut input = tokio::io::BufReader::new(tokio::io::stdin());
    let mut calls = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let (server, out, data) = (server.clone(), out.clone(), line.clone());
        calls.push(tokio::spawn(async move {
            if let Some(message) = server.answer_line(&data).await {
                let mut out = out.lock().unwrap();
                let _ = writeln!(out, "{}", dumps(&message));
                let _ = out.flush();
            }
        }));
    }
    // At EOF, in-flight calls still finish.
    for call in calls {
        let _ = call.await;
    }
}

fn reply(status: u16, body: Vec<u8>) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    let headers = response.headers_mut();
    if !body.is_empty() {
        headers.insert("content-type", HeaderValue::from_static("application/json"));
    }
    if status == 405 {
        headers.insert("allow", HeaderValue::from_static("POST"));
    }
    headers.insert("content-length", HeaderValue::from(body.len()));
    *response.body_mut() = Body::from(body);
    response
}

/// Rejects other origins, so that websites can't reach the server through a browser.
fn refused(request: &Request<Body>) -> Option<Response<Body>> {
    let origin = request.headers().get("origin").and_then(|o| o.to_str().ok()).unwrap_or("http://localhost");
    let host = urlsplit(origin).hostname;
    let path = request.uri().path_and_query().map(|p| p.as_str()).unwrap_or("");
    if path != "/mcp" {
        Some(reply(404, vec![]))
    } else if !matches!(host.as_deref(), Some("localhost" | "127.0.0.1" | "::1")) {
        Some(reply(403, vec![]))
    } else {
        None
    }
}

async fn handle(server: Arc<Server>, request: Request<Body>) -> Response<Body> {
    match *request.method() {
        Method::POST => {}
        Method::GET | Method::DELETE => return refused(&request).unwrap_or_else(|| reply(405, vec![])),
        _ => return reply(501, vec![]),
    }
    if let Some(response) = refused(&request) {
        return response;
    }
    let length: usize = request.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    if !(1..=MAX_BODY).contains(&length) {
        return reply(400, vec![]);
    }
    let Ok(data) = to_bytes(request.into_body(), MAX_BODY).await else { return reply(400, vec![]) };
    match server.answer_line(&data).await {
        None => reply(202, vec![]),
        Some(message) => {
            let status = if message.get("id").is_none_or(|id| id.is_null()) { 400 } else { 200 };
            reply(status, dumps(&message).into_bytes())
        }
    }
}

pub async fn serve_http(server: Arc<Server>, address: std::net::SocketAddr) -> std::io::Result<()> {
    let app = axum::Router::new().fallback(move |request: Request<Body>| handle(server.clone(), request));
    let listener = tokio::net::TcpListener::bind(address).await?;
    axum::serve(listener, app).await
}
