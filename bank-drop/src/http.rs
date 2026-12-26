//! HTTP: `POST /upload` for the Shortcut, `POST /mcp` for Claude, `GET /` for the web page
//! (see `ui`), `GET /health`.
//!
//! `/mcp` is MCP Streamable HTTP (2025-06-18), stateless, JSON responses only, like
//! maildir-mcp-server. Put the service behind Cloudflare Tunnel with two Access
//! applications on the same hostname: `/upload` allowing only the Shortcut's service token,
//! `/mcp` with your usual login policy. Optional bearer tokens (`UPLOAD_TOKEN`,
//! `MCP_TOKEN`) add a second check and are required when binding to a non-loopback address.

use crate::intake::App;
use crate::multipart;
use crate::ui;
use serde_json::Value;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server};

const MAX_MCP_BODY: u64 = 1 << 20;
const WORKERS: usize = 4;

pub struct Config {
    pub addr: SocketAddr,
    pub upload_token: Option<String>,
    pub mcp_token: Option<String>,
    pub allowed_origins: Vec<String>,
    /// Hostnames the web page may be opened under, besides this computer.
    pub ui_hosts: Vec<String>,
    /// Off when the port is open to the network, where the page would have no login.
    pub ui: bool,
    pub max_upload: u64,
}

pub fn serve(app: App, cfg: Config) -> Result<(), String> {
    let server = Arc::new(Server::http(cfg.addr).map_err(|e| format!("bind {}: {e}", cfg.addr))?);
    eprintln!(
        "bank-drop: listening on http://{} (/upload, /mcp{})",
        cfg.addr,
        if cfg.ui { ", web page at /" } else { "" }
    );
    let app = Mutex::new(app);
    std::thread::scope(|s| {
        for _ in 0..WORKERS {
            let server = Arc::clone(&server);
            let (app, cfg) = (&app, &cfg);
            s.spawn(move || {
                for req in server.incoming_requests() {
                    handle(app, cfg, req);
                }
            });
        }
    });
    Ok(())
}

fn handle(app: &Mutex<App>, cfg: &Config, req: Request) {
    let path = req
        .url()
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    match path.as_str() {
        "/health" => reply(req, text(200, "ok")),
        "/upload" => upload(app, cfg, req),
        "/mcp" => mcp(app, cfg, req),
        p if cfg.ui && (ui::asset(p).is_some() || p.starts_with("/api/")) => {
            web(app, cfg, req, &path)
        }
        _ => reply(req, text(404, "not found")),
    }
}

fn web(app: &Mutex<App>, cfg: &Config, req: Request, path: &str) {
    let local_peer = req.remote_addr().is_some_and(|a| a.ip().is_loopback());
    let proxied = ["Cf-Ray", "Cf-Connecting-Ip", "X-Forwarded-For", "Forwarded"]
        .iter()
        .any(|h| header(&req, h).is_some());
    if !ui::host_allowed(header(&req, "Host"), local_peer, proxied, &cfg.ui_hosts) {
        return reply(
            req,
            text(
                403,
                "the web page is not enabled for this address (BANK_DROP_UI_HOSTS)",
            ),
        );
    }
    if *req.method() != Method::Get {
        return reply(
            req,
            text(405, "method not allowed").with_header(hdr("Allow", "GET")),
        );
    }
    let resp = if let Some((kind, body)) = ui::asset(path) {
        Response::from_string(body).with_header(hdr("Content-Type", kind))
    } else {
        let query = req.url().split_once('?').map_or("", |(_, q)| q).to_string();
        let name = path.strip_prefix("/api/").unwrap_or("");
        let mut app = app.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = app.reload(false) {
            eprintln!("bank-drop: reload: {e}");
        }
        match ui::api(&app, name, &query) {
            Some(Ok(v)) => json(200, &v),
            Some(Err(e)) => json(400, &serde_json::json!({ "error": e })),
            None => json(404, &serde_json::json!({ "error": "not found" })),
        }
    };
    reply(
        req,
        resp.with_header(hdr("Content-Security-Policy", ui::CSP))
            .with_header(hdr("X-Content-Type-Options", "nosniff"))
            .with_header(hdr("Referrer-Policy", "no-referrer"))
            .with_header(hdr("Cache-Control", "no-store")),
    );
}

fn authorized(req: &Request, token: &Option<String>) -> bool {
    match token {
        None => true,
        Some(t) => header(req, "Authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|v| ct_eq(v.trim().as_bytes(), t.as_bytes())),
    }
}

fn upload(app: &Mutex<App>, cfg: &Config, mut req: Request) {
    if !authorized(&req, &cfg.upload_token) {
        return reply(
            req,
            text(401, "unauthorized").with_header(hdr("WWW-Authenticate", "Bearer")),
        );
    }
    if *req.method() != Method::Post {
        return reply(
            req,
            text(405, "method not allowed").with_header(hdr("Allow", "POST")),
        );
    }
    let Some(boundary) = header(&req, "Content-Type").and_then(multipart::boundary) else {
        return reply(
            req,
            text(400, "send multipart/form-data with a field named file"),
        );
    };
    if req.body_length().is_some_and(|n| n as u64 > cfg.max_upload) {
        return reply(req, text(413, "upload too large"));
    }
    let mut body = Vec::new();
    if req
        .as_reader()
        .take(cfg.max_upload + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        return reply(req, text(400, "could not read the upload"));
    }
    if body.len() as u64 > cfg.max_upload {
        return reply(req, text(413, "upload too large"));
    }
    let parts = match multipart::parse(&body, &boundary) {
        Ok(p) => p,
        Err(e) => return reply(req, text(400, &format!("bad form data: {e}"))),
    };
    let hint = parts
        .iter()
        .find(|p| p.name == "institution" && p.file_name.is_none())
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let files: Vec<_> = parts
        .iter()
        .filter(|p| p.file_name.is_some() || p.name == "file")
        .collect();
    if files.is_empty() {
        return reply(req, text(400, "no file in the upload (field name: file)"));
    }
    let mut lines = Vec::new();
    let mut failed = false;
    {
        let mut app = app.lock().unwrap_or_else(|e| e.into_inner());
        for p in files {
            let name = p.file_name.clone().unwrap_or_else(|| "upload".into());
            match app.receive(&name, &p.data, hint.as_deref()) {
                Ok(l) => lines.push(l),
                Err(e) => {
                    eprintln!("bank-drop: upload {name}: {e}");
                    lines.push(format!("{name}: could not store it ({e})"));
                    failed = true;
                }
            }
        }
        for w in &app.warnings {
            lines.push(format!("warning: {w}"));
        }
    }
    reply(req, text(if failed { 500 } else { 200 }, &lines.join("\n")));
}

fn mcp(app: &Mutex<App>, cfg: &Config, mut req: Request) {
    if let Some(origin) = header(&req, "Origin")
        && !origin_allowed(origin, &cfg.allowed_origins)
    {
        return reply(req, text(403, "origin not allowed"));
    }
    if !authorized(&req, &cfg.mcp_token) {
        return reply(
            req,
            text(401, "unauthorized").with_header(hdr("WWW-Authenticate", "Bearer")),
        );
    }
    if *req.method() != Method::Post {
        return reply(
            req,
            text(405, "method not allowed").with_header(hdr("Allow", "POST")),
        );
    }
    let mut body = String::new();
    if req
        .as_reader()
        .take(MAX_MCP_BODY + 1)
        .read_to_string(&mut body)
        .is_err()
    {
        return reply(req, text(400, "body must be UTF-8"));
    }
    if body.len() as u64 > MAX_MCP_BODY {
        return reply(req, text(413, "request too large"));
    }
    let msg: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return reply(
                req,
                json(
                    400,
                    &crate::rpc_error(Value::Null, -32700, &format!("parse error: {e}")),
                ),
            );
        }
    };
    let out = {
        let mut app = app.lock().unwrap_or_else(|e| e.into_inner());
        // Picks up edits to profiles.toml and decisions.toml.
        if let Err(e) = app.reload(false) {
            eprintln!("bank-drop: reload: {e}");
        }
        match msg {
            Value::Array(items) => {
                let r: Vec<Value> = items
                    .iter()
                    .filter_map(|m| crate::handle_rpc(&app, m))
                    .collect();
                (!r.is_empty()).then_some(Value::Array(r))
            }
            m => crate::handle_rpc(&app, &m),
        }
    };
    match out {
        Some(v) => reply(req, json(200, &v)),
        None => reply(req, Response::from_data(Vec::new()).with_status_code(202)),
    }
}

fn reply<R: Read>(req: Request, resp: Response<R>) {
    let _ = req.respond(resp);
}

fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("valid header")
}

fn text(code: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_status_code(code)
        .with_header(hdr("Content-Type", "text/plain; charset=utf-8"))
}

fn json(code: u16, v: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(v.to_string())
        .with_status_code(code)
        .with_header(hdr("Content-Type", "application/json"))
}

fn origin_allowed(origin: &str, allowed: &[String]) -> bool {
    if allowed.iter().any(|a| a == "*" || a == origin) {
        return true;
    }
    let host = origin
        .split_once("://")
        .map_or(origin, |(_, r)| r)
        .split('/')
        .next()
        .unwrap_or("");
    let host = if host.starts_with('[') {
        host.split(']').next().map(|h| &h[1..]).unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Constant-time comparison so a token can't be guessed byte by byte.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_and_tokens() {
        assert!(origin_allowed("http://localhost:3000", &[]));
        assert!(!origin_allowed("https://evil.example", &[]));
        assert!(origin_allowed(
            "https://claude.ai",
            &["https://claude.ai".into()]
        ));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}
