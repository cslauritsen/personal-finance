//! bank-drop: receives bank statement PDFs and export files, hands PDFs to Papra through
//! its ingestion folder, keeps exports as raw files, parses them into SQLite and serves
//! the transactions to Claude over a read-only MCP endpoint.
//!
//! ```text
//! bank-drop serve   --store DIR [--papra-dir DIR] [--keep-pdfs] [--http ADDR]
//! bank-drop ingest  --store DIR [--papra-dir DIR] [--institution NAME] FILE...
//! bank-drop rebuild --store DIR [--papra-dir DIR]
//! bank-drop health  [--http ADDR]
//! ```

mod amazon;
mod costco;
mod csvparse;
mod db;
mod http;
mod intake;
mod ledger;
mod model;
mod multipart;
mod ofx;
mod profiles;
mod shop;
mod tools;
mod ui;

use intake::{App, Config};
use serde_json::{Value, json};
use std::path::PathBuf;

const DEFAULT_PROTOCOL: &str = "2025-06-18";
const DEFAULT_ADDR: &str = "127.0.0.1:1214";
const DEFAULT_MAX_UPLOAD_MB: u64 = 25;

const USAGE: &str = "usage:
  bank-drop serve   --store DIR [--papra-dir DIR] [--keep-pdfs] [--http ADDR]
  bank-drop ingest  --store DIR [--papra-dir DIR] [--keep-pdfs] [--institution NAME] FILE...
  bank-drop rebuild --store DIR [--papra-dir DIR] [--keep-pdfs]
  bank-drop health  [--http ADDR]     (exit 0 if the server answers /health; for container health checks)

Options can also come from the environment:
  BANK_DROP_STORE, PAPRA_INGESTION_DIR, BANK_DROP_KEEP_PDFS=1, BANK_DROP_HTTP,
  BANK_DROP_MAX_UPLOAD_MB (default 25), UPLOAD_TOKEN, MCP_TOKEN,
  MCP_HTTP_ALLOWED_ORIGINS (comma-separated, or * behind Cloudflare Access),
  BANK_DROP_UI_HOSTS (comma-separated hostnames behind Cloudflare Access that may open the
  web page; without it the page answers only on this computer),
  BANK_DROP_BEHIND_PROXY=1 (allow a non-loopback bind without tokens, e.g. 0.0.0.0 inside a
  container whose port is published only on the host's loopback or to cloudflared)";

fn die(msg: &str, code: i32) -> ! {
    eprintln!("{msg}");
    std::process::exit(code);
}

fn env(k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    if matches!(cmd.as_str(), "" | "-h" | "--help" | "help") {
        println!("{USAGE}");
        return;
    }
    let mut store = env("BANK_DROP_STORE");
    let mut papra = env("PAPRA_INGESTION_DIR");
    let mut keep_pdfs = env("BANK_DROP_KEEP_PDFS").is_some_and(|v| v == "1" || v == "true");
    let mut addr = env("BANK_DROP_HTTP").unwrap_or_else(|| DEFAULT_ADDR.into());
    let mut institution = None;
    let mut files = Vec::new();
    while let Some(a) = args.next() {
        let mut val = |name: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{name} needs a value\n{USAGE}"), 2))
        };
        match a.as_str() {
            "--store" => store = Some(val("--store")),
            "--papra-dir" => papra = Some(val("--papra-dir")),
            "--http" => addr = val("--http"),
            "--institution" => institution = Some(val("--institution")),
            "--keep-pdfs" => keep_pdfs = true,
            _ if a.starts_with('-') => die(&format!("unknown option {a}\n{USAGE}"), 2),
            _ => files.push(PathBuf::from(a)),
        }
    }
    if cmd == "health" {
        health(&addr);
    }
    let Some(store) = store else {
        die(&format!("--store is required\n{USAGE}"), 2)
    };
    let cfg = Config {
        root: PathBuf::from(store),
        papra_dir: papra.map(PathBuf::from),
        keep_pdfs,
    };

    match cmd.as_str() {
        "serve" => serve(cfg, &addr),
        "ingest" => {
            if files.is_empty() {
                die(&format!("ingest needs at least one file\n{USAGE}"), 2);
            }
            let mut app = App::open(cfg).unwrap_or_else(|e| die(&format!("bank-drop: {e}"), 1));
            let mut ok = true;
            for f in files {
                let data =
                    std::fs::read(&f).unwrap_or_else(|e| die(&format!("{}: {e}", f.display()), 1));
                let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("upload");
                match app.receive(name, &data, institution.as_deref()) {
                    Ok(line) => println!("{line}"),
                    Err(e) => {
                        eprintln!("{}: {e}", f.display());
                        ok = false;
                    }
                }
            }
            for w in &app.warnings {
                eprintln!("warning: {w}");
            }
            if !ok {
                std::process::exit(1);
            }
        }
        "rebuild" => match App::rebuild(cfg) {
            Ok(out) => println!("{out}"),
            Err(e) => die(&format!("bank-drop: rebuild: {e}"), 1),
        },
        other => die(&format!("unknown command {other:?}\n{USAGE}"), 2),
    }
}

fn serve(cfg: Config, addr: &str) {
    let addr: std::net::SocketAddr = addr.parse().unwrap_or_else(|_| {
        die(
            &format!("--http: bad address {addr:?} (want e.g. {DEFAULT_ADDR})"),
            2,
        )
    });
    let upload_token = env("UPLOAD_TOKEN");
    let mcp_token = env("MCP_TOKEN");
    let behind_proxy = env("BANK_DROP_BEHIND_PROXY").is_some_and(|v| v == "1" || v == "true");
    if !addr.ip().is_loopback() && (upload_token.is_none() || mcp_token.is_none()) {
        if !behind_proxy {
            die(
                "refusing to listen on a non-loopback address without UPLOAD_TOKEN and MCP_TOKEN set \
                 (set BANK_DROP_BEHIND_PROXY=1 if only a proxy such as cloudflared can reach this port)",
                2,
            );
        }
        eprintln!(
            "bank-drop: listening on {addr} without tokens; only a trusted proxy must reach this port"
        );
    }
    let max_mb: u64 = env("BANK_DROP_MAX_UPLOAD_MB")
        .map(|v| {
            v.parse()
                .unwrap_or_else(|_| die("BANK_DROP_MAX_UPLOAD_MB must be a number", 2))
        })
        .unwrap_or(DEFAULT_MAX_UPLOAD_MB);
    let list = |k: &str| -> Vec<String> {
        env(k)
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let app = App::open(cfg).unwrap_or_else(|e| die(&format!("bank-drop: {e}"), 1));
    eprintln!(
        "bank-drop: store {}, PDFs to {}",
        app.cfg.root.display(),
        app.cfg
            .papra_dir
            .as_ref()
            .map_or("the store (no Papra folder)".into(), |p| p
                .display()
                .to_string())
    );
    for w in &app.warnings {
        eprintln!("bank-drop: warning: {w}");
    }
    let hcfg = http::Config {
        addr,
        upload_token,
        mcp_token,
        allowed_origins: list("MCP_HTTP_ALLOWED_ORIGINS"),
        ui_hosts: list("BANK_DROP_UI_HOSTS"),
        ui: addr.ip().is_loopback() || behind_proxy,
        max_upload: max_mb << 20,
    };
    if let Err(e) = http::serve(app, hcfg) {
        die(&format!("bank-drop: {e}"), 1);
    }
}

/// Asks a running server for /health and exits 0 if it answers 200.
fn health(addr: &str) -> ! {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let mut addr: SocketAddr = addr
        .parse()
        .unwrap_or_else(|_| die(&format!("bad address {addr:?}"), 2));
    // A server bound to all interfaces is reached on loopback.
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            [127, 0, 0, 1].into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let ok = (|| -> std::io::Result<bool> {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        write!(s, "GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf)?;
        Ok(buf.starts_with(b"HTTP/1.0 200") || buf.starts_with(b"HTTP/1.1 200"))
    })();
    match ok {
        Ok(true) => std::process::exit(0),
        Ok(false) => die("unhealthy: /health did not answer 200", 1),
        Err(e) => die(&format!("unhealthy: {e}"), 1),
    }
}

pub fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

const INSTRUCTIONS: &str = "Read-only access to bank transactions parsed from statement exports uploaded each month. \
Amounts are negative for money out. Start a monthly review with coverage to see missing downloads, then summarize. \
Transfers between the owner's own accounts are marked and kept out of income and spending. \
list_possible_duplicates shows pairs for the owner to decide in decisions.toml; this server cannot change data. \
Full account numbers are never shown, only the last 4 digits.";

pub fn handle_rpc(app: &App, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str);
    let id = msg.get("id").cloned();
    let (Some(method), Some(id)) = (method, id) else {
        return None;
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL);
            json!({
                "protocolVersion": ver,
                "capabilities": { "tools": { "listChanged": false }, "prompts": { "listChanged": false } },
                "serverInfo": { "name": "bank-drop", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools::definitions() }),
        "prompts/list" => json!({ "prompts": tools::prompts() }),
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::get_prompt(name, &args) {
                Ok(v) => v,
                Err(e) => return Some(rpc_error(id, -32602, &e)),
            }
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::call(app, name, &args) {
                Ok(v) => json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                    "isError": false
                }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            }
        }
        _ => {
            return Some(rpc_error(
                id,
                -32601,
                &format!("method not found: {method}"),
            ));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}
