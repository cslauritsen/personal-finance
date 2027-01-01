//! The read-only web page: `GET /` and its two assets, plus the JSON it reads from
//! `GET /api/...`. The JSON is what the MCP tools return, and nothing here can write.
//!
//! The page has no login of its own, so it answers only on this computer unless
//! `BANK_DROP_UI_HOSTS` names the hostname that Cloudflare Access protects. That keeps an
//! existing tunnel from exposing it by accident, and stops DNS-rebinding pages.

use crate::intake::App;
use crate::{db, tools};
use serde_json::{Map, Value, json};

/// Path, content type, body.
const ASSETS: &[(&str, &str, &str)] = &[
    (
        "",
        "text/html; charset=utf-8",
        include_str!("../ui/index.html"),
    ),
    (
        "/ui/app.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/app.js"),
    ),
    (
        "/ui/app.css",
        "text/css; charset=utf-8",
        include_str!("../ui/app.css"),
    ),
];

/// Nothing may load from, or be sent to, another site.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src data:; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub fn asset(path: &str) -> Option<(&'static str, &'static str)> {
    ASSETS.iter().find(|a| a.0 == path).map(|a| (a.1, a.2))
}

/// Host name without its port, lower case.
fn host_name(host: &str) -> String {
    let h = host.trim();
    let h = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    h.to_ascii_lowercase()
}

/// `local_peer`: the connection comes from this computer. `proxied`: a proxy such as
/// cloudflared passed it on, so it only looks local.
pub fn host_allowed(
    host: Option<&str>,
    local_peer: bool,
    proxied: bool,
    allowed: &[String],
) -> bool {
    let Some(host) = host.map(host_name).filter(|h| !h.is_empty()) else {
        return false;
    };
    if allowed.iter().any(|a| host_name(a) == host) {
        return true;
    }
    local_peer && !proxied && matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// Answers `/api/<name>`; `None` if there is no such name.
pub fn api(app: &App, name: &str, query: &str) -> Option<Result<Value, String>> {
    let args = match parse_query(query) {
        Ok(a) => a,
        Err(e) => return Some(Err(e)),
    };
    let tool = match name {
        "monthly" => return Some(monthly(app)),
        "accounts" => "list_accounts",
        "transactions" => "list_transactions",
        "files" => "list_files",
        "duplicates" => "list_possible_duplicates",
        "ledger" => "ledger",
        "ledger_entries" => "ledger_entries",
        "shops" => "shop_spending",
        _ => return None,
    };
    Some(tools::call(app, tool, &args))
}

/// Money in and out per month and category in whole cents, from the ledger like
/// `summarize`: no duplicates, no transfers between own accounts, shops by item.
fn monthly(app: &App) -> Result<Value, String> {
    let c = &app.db.conn;
    let mut st = c
        .prepare(
            "SELECT substr(date, 1, 7), account,
                    SUM(CASE WHEN money_in THEN -amount_cents ELSE 0 END),
                    SUM(CASE WHEN money_in THEN 0 ELSE -amount_cents END),
                    COUNT(*)
             FROM postings WHERE kind IN ('income', 'expense') GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({
                "month": r.get::<_, String>(0)?,
                "category": r.get::<_, String>(1)?,
                "in": r.get::<_, i64>(2)?,
                "out": r.get::<_, i64>(3)?,
                "count": r.get::<_, i64>(4)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut st = c
        .prepare("SELECT category FROM txns UNION SELECT category FROM shop_items ORDER BY 1")
        .map_err(|e| e.to_string())?;
    let categories = st
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "today": db::today(), "categories": categories, "rows": rows }))
}

/// Query string to tool arguments; only the ones the page uses.
fn parse_query(q: &str) -> Result<Value, String> {
    let mut m = Map::new();
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = decode(v)?;
        if v.is_empty() {
            continue;
        }
        let val = match k {
            "month" | "since" | "until" | "account" | "kind" | "category" | "text" | "status"
            | "transfer_id" => json!(v),
            "limit" | "offset" => {
                json!(
                    v.parse::<i64>()
                        .map_err(|_| format!("{k} must be a number"))?
                )
            }
            "include_transfers" | "include_duplicates" | "include_decided" => json!(v == "true"),
            _ => return Err(format!("unknown parameter {k:?}")),
        };
        m.insert(k.to_string(), val);
    }
    Ok(Value::Object(m))
}

fn decode(s: &str) -> Result<String, String> {
    let bad = || "bad encoding in the address".to_string();
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let digit = |n: usize| b.get(n).and_then(|c| (*c as char).to_digit(16));
                let (Some(h), Some(l)) = (digit(i + 1), digit(i + 2)) else {
                    return Err(bad());
                };
                out.push((h * 16 + l) as u8);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_or_named_hosts() {
        let none: &[String] = &[];
        assert!(host_allowed(Some("localhost:1214"), true, false, none));
        assert!(host_allowed(Some("[::1]:1214"), true, false, none));
        // DNS rebinding, a tunnel nobody opted in, a forged Host from the network.
        assert!(!host_allowed(Some("evil.example"), true, false, none));
        assert!(!host_allowed(Some("localhost"), true, true, none));
        assert!(!host_allowed(Some("localhost"), false, false, none));
        assert!(!host_allowed(None, true, false, none));
        let named = &["Bank.example.com".to_string()];
        assert!(host_allowed(Some("bank.example.com"), true, true, named));
        assert!(!host_allowed(
            Some("bank.example.com.evil.example"),
            true,
            true,
            named
        ));
    }

    #[test]
    fn queries() {
        let v =
            parse_query("text=caf%C3%A9+%26+bar&limit=5&include_transfers=false&month=").unwrap();
        assert_eq!(
            v,
            json!({ "text": "café & bar", "limit": 5, "include_transfers": false })
        );
        assert!(parse_query("text=%zz").is_err());
        assert!(parse_query("text=%e2%").is_err());
        assert!(parse_query("limit=x").is_err());
        assert!(parse_query("nope=1").is_err());
    }
}
