//! MCP tools and prompts. Every tool only reads the database.

use crate::db::{self, format_cents};
use crate::intake::App;
use crate::model;
use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use serde_json::{Value, json};
use std::collections::HashMap;

pub fn definitions() -> Value {
    let ro = json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    let range = json!({
        "month": { "type": "string", "description": "YYYY-MM; overrides since/until" },
        "since": { "type": "string", "description": "First day, YYYY-MM-DD" },
        "until": { "type": "string", "description": "Last day, YYYY-MM-DD" }
    });
    let with = |extra: Value| {
        let mut p = range.clone();
        if let (Some(p), Some(e)) = (p.as_object_mut(), extra.as_object()) {
            p.extend(e.clone());
        }
        p
    };
    json!([
        {
            "name": "list_accounts",
            "description": "Accounts seen in uploaded exports: bank, type, last 4 digits, first and last date covered, last file received, transaction count, and the latest balance the bank reported with its date (null if its files carry none). Balances keep the bank's sign: on cards and loans, negative usually means money owed. Full account numbers are never shown.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": ro
        },
        {
            "name": "balance_history",
            "description": "Balances the banks reported in uploaded files, newest first: one per account per file. These are snapshots, not worked out from transactions.",
            "inputSchema": { "type": "object", "properties": {
                "account": { "type": "string", "description": "Last 4 digits, or part of the bank or account name" },
                "limit": { "type": "integer", "description": "Default 100, max 1000" }
            } },
            "annotations": ro
        },
        {
            "name": "coverage",
            "description": "For one month, which days each account's uploaded files cover and which days are missing (up to today). Use it to check the monthly download checklist before summarizing.",
            "inputSchema": { "type": "object", "properties": {
                "month": { "type": "string", "description": "YYYY-MM (default: last month)" }
            } },
            "annotations": ro
        },
        {
            "name": "list_transactions",
            "description": "Transactions, newest first, with items and refunds from shops (Amazon, Costco) among them (kind shop_item, shop_refund). Amounts are negative for money out. Card charges in a category such as 'Amazon charges' are what those items cost: count one or the other, never both. Items marked not_counted were paid with someone else's card, or match no charge, and are in no total. Rows that decisions.toml marks as duplicates are left out unless include_duplicates is true.",
            "inputSchema": { "type": "object", "properties": with(json!({
                "account": { "type": "string", "description": "Last 4 digits, or part of the bank or account name" },
                "category": { "type": "string" },
                "text": { "type": "string", "description": "Case-insensitive match in payee, label or memo. An amount such as 53.99 also finds that exact amount, in or out; -53.99 only out, +53.99 only in" },
                "transfer_id": { "type": "string", "description": "Id of either side of a transfer between own accounts; returns both sides" },
                "min_amount": { "type": "number" },
                "max_amount": { "type": "number" },
                "include_duplicates": { "type": "boolean" },
                "include_transfers": { "type": "boolean", "description": "Default true" },
                "limit": { "type": "integer", "description": "Default 100, max 1000" },
                "offset": { "type": "integer" }
            })) },
            "annotations": ro
        },
        {
            "name": "summarize",
            "description": "Totals for a month or date range, from the ledger: money in, money out and transfers between your own accounts kept apart, grouped by category, payee or account. Purchases at shops with an order export or receipts (Amazon, Costco) are counted by item, net of refunds, and their card charges are not counted again. With account set, it lists what went through that account instead, those shops' charges included. Says how many rows are still waiting on a duplicate decision.",
            "inputSchema": { "type": "object", "properties": with(json!({
                "group_by": { "type": "string", "enum": ["category", "payee", "account"], "description": "Default category" },
                "account": { "type": "string" },
                "top": { "type": "integer", "description": "Groups to return per side (default 25)" }
            })) },
            "annotations": ro
        },
        {
            "name": "compare_months",
            "description": "Two months side by side by category (spending and income, transfers excluded), with the change.",
            "inputSchema": { "type": "object", "properties": {
                "a": { "type": "string", "description": "YYYY-MM" },
                "b": { "type": "string", "description": "YYYY-MM" }
            }, "required": ["a", "b"] },
            "annotations": ro
        },
        {
            "name": "ledger",
            "description": "Double-entry trial balance up to a day: every asset, liability, clearing, equity, income and expense account. Positive is a debit (money you have, or spent); negative is a credit (money you owe, or earned). The total is always zero. A clearing account such as 'Amazon clearing' holds card charges not explained by items, or the reverse.",
            "inputSchema": { "type": "object", "properties": {
                "until": { "type": "string", "description": "Last day, YYYY-MM-DD (default: everything)" }
            } },
            "annotations": ro
        },
        {
            "name": "ledger_entries",
            "description": "What makes up one ledger account's balance: its entries, newest first, each with the running balance and every side of the entry (sides add up to zero), plus the change per month. Signs are as in ledger: positive is a debit.",
            "inputSchema": { "type": "object", "properties": {
                "account": { "type": "string", "description": "Exact account name from ledger, e.g. 'Groceries' or 'Amazon clearing'" },
                "kind": { "type": "string", "description": "Kind from ledger; needed only when two accounts share a name, such as Uncategorized income and expense" },
                "month": { "type": "string", "description": "Only entries in this month, YYYY-MM" },
                "until": { "type": "string", "description": "Last day, YYYY-MM-DD (default: everything)" },
                "limit": { "type": "integer", "description": "Default 100, max 1000" },
                "offset": { "type": "integer" }
            }, "required": ["account"] },
            "annotations": ro
        },
        {
            "name": "shop_spending",
            "description": "What was bought at shops with an order export or receipts (Amazon, Costco) by category, net of refunds, over any period in the export, including orders paid with someone else's card.",
            "inputSchema": { "type": "object", "properties": range.clone() },
            "annotations": ro
        },
        {
            "name": "list_files",
            "description": "Files received, newest first: parsed, sent to Papra, waiting for a CSV profile (unknown), rejected, or failed, with the reason. Also shows problems in profiles.toml or decisions.toml.",
            "inputSchema": { "type": "object", "properties": {
                "status": { "type": "string", "description": "parsed, sent_to_papra, held, unknown, rejected, error" },
                "limit": { "type": "integer", "description": "Default 50" }
            } },
            "annotations": ro
        },
        {
            "name": "list_possible_duplicates",
            "description": "Pairs of transactions that may be the same one (same account and amount, similar payee, a few days apart) or a merchant charging twice. Each pair has ids for decisions.toml. Waiting pairs only unless include_decided is true.",
            "inputSchema": { "type": "object", "properties": {
                "include_decided": { "type": "boolean" },
                "limit": { "type": "integer", "description": "Default 50" }
            } },
            "annotations": ro
        }
    ])
}

pub fn call(app: &App, name: &str, args: &Value) -> Result<Value, String> {
    let c = &app.db.conn;
    match name {
        "list_accounts" => list_accounts(c),
        "balance_history" => balance_history(c, args),
        "coverage" => coverage(c, args),
        "list_transactions" => list_transactions(c, args),
        "summarize" => summarize(c, args),
        "compare_months" => compare_months(c, args),
        "ledger" => ledger(c, args),
        "ledger_entries" => ledger_entries(c, args),
        "shop_spending" => shop_spending(c, args),
        "list_files" => list_files(app, args),
        "list_possible_duplicates" => list_dups(c, args),
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn s<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn int(args: &Value, k: &str, default: i64, max: i64) -> i64 {
    args.get(k)
        .and_then(Value::as_i64)
        .unwrap_or(default)
        .clamp(0, max)
}

fn cents_arg(args: &Value, k: &str) -> Option<i64> {
    args.get(k)
        .and_then(Value::as_f64)
        .map(|f| (f * 100.0).round() as i64)
}

/// First and last day of `YYYY-MM`.
fn month_bounds(m: &str) -> Result<(String, String), String> {
    let bad = || format!("month must be YYYY-MM, got {m:?}");
    let (y, mo) = m.split_once('-').ok_or_else(bad)?;
    let y: i32 = y.parse().map_err(|_| bad())?;
    let mo: u32 = mo.parse().map_err(|_| bad())?;
    let first = model::iso_date(y, mo, 1).map_err(|_| bad())?;
    let last = model::iso_date(y, mo, model::days_in_month(y, mo)).map_err(|_| bad())?;
    Ok((first, last))
}

fn last_month() -> String {
    let t = db::today();
    let y: i32 = t[..4].parse().unwrap_or(2026);
    let m: u32 = t[5..7].parse().unwrap_or(1);
    if m == 1 {
        format!("{}-12", y - 1)
    } else {
        format!("{y}-{:02}", m - 1)
    }
}

fn check_date(d: &str) -> Result<String, String> {
    match model::day_number(d) {
        Some(n) if model::date_from_day_number(n) == d => Ok(d.to_string()),
        _ => Err(format!("dates must be YYYY-MM-DD, got {d:?}")),
    }
}

/// (since, until) from month / since / until.
fn range(args: &Value) -> Result<(Option<String>, Option<String>), String> {
    if let Some(m) = s(args, "month") {
        let (a, b) = month_bounds(m)?;
        return Ok((Some(a), Some(b)));
    }
    Ok((
        s(args, "since").map(check_date).transpose()?,
        s(args, "until").map(check_date).transpose()?,
    ))
}

/// Builds the shared WHERE clause for transaction queries.
struct Filter {
    sql: Vec<String>,
    params: Vec<SqlValue>,
}

impl Filter {
    fn new() -> Filter {
        Filter {
            sql: vec!["1 = 1".into()],
            params: Vec::new(),
        }
    }
    fn add(&mut self, clause: &str, vals: Vec<SqlValue>) {
        self.sql.push(clause.to_string());
        self.params.extend(vals);
    }
    fn range(&mut self, args: &Value) -> Result<(), String> {
        let (a, b) = range(args)?;
        if let Some(a) = a {
            self.add("t.date >= ?", vec![a.into()]);
        }
        if let Some(b) = b {
            self.add("t.date <= ?", vec![b.into()]);
        }
        Ok(())
    }
    fn account(&mut self, args: &Value) {
        if let Some(a) = s(args, "account") {
            self.add(
                "(a.last4 = ? OR lower(a.institution) LIKE ?
                  OR a.id IN (SELECT account_id FROM account_names WHERE lower(name) LIKE ?))",
                vec![
                    a.to_string().into(),
                    format!("%{}%", a.to_lowercase()).into(),
                    format!("%{}%", a.to_lowercase()).into(),
                ],
            );
        }
    }
    fn where_sql(&self) -> String {
        self.sql.join(" AND ")
    }
}

/// Names from `[[account]]` rules, by bank, type and last 4.
struct Names(HashMap<(String, String, String), String>);

impl Names {
    fn load(c: &Connection) -> Result<Names, String> {
        let mut st = c
            .prepare(
                "SELECT a.institution, a.acct_type, a.last4, n.name
                 FROM account_names n JOIN accounts a ON a.id = n.account_id",
            )
            .map_err(|e| e.to_string())?;
        st.query_map([], |r| Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map(Names)
            .map_err(|e| e.to_string())
    }

    /// "Household checking (1234)" if the owner named it, else "Checking 1234 (Bank)".
    fn label(&self, inst: &str, ty: &str, last4: &str) -> String {
        match self.0.get(&(inst.into(), ty.into(), last4.into())) {
            Some(name) => format!("{name} ({last4})"),
            None => label(inst, ty, last4),
        }
    }
}

fn label(inst: &str, ty: &str, last4: &str) -> String {
    crate::db::account_label(&model::AccountKey {
        institution: inst.into(),
        fid: None,
        acct_type: ty.into(),
        acct_id: last4.into(),
    })
}

fn list_accounts(c: &Connection) -> Result<Value, String> {
    let names = Names::load(c)?;
    let mut st = c
        .prepare(
            "SELECT a.id, a.institution, a.acct_type, a.last4,
                    (SELECT MIN(start) FROM coverage WHERE account_id = a.id),
                    (SELECT MAX(end) FROM coverage WHERE account_id = a.id),
                    (SELECT MAX(f.received_at) FROM coverage v JOIN files f ON f.id = v.file_id WHERE v.account_id = a.id),
                    (SELECT COUNT(*) FROM txns WHERE account_id = a.id AND dup_of IS NULL),
                    b.ledger_cents, b.available_cents, b.as_of
             FROM accounts a
             LEFT JOIN balances b ON b.account_id = a.id AND b.file_id =
                    (SELECT file_id FROM balances WHERE account_id = a.id
                     ORDER BY as_of DESC, file_id DESC LIMIT 1)
             ORDER BY a.institution, a.last4",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            let inst: String = r.get(1)?;
            let ty: String = r.get(2)?;
            let last4: String = r.get(3)?;
            Ok(json!({
                "account": names.label(&inst, &ty, &last4),
                "institution": inst, "type": ty, "last4": last4,
                "first_day": r.get::<_, Option<String>>(4)?,
                "last_day": r.get::<_, Option<String>>(5)?,
                "last_file_received": r.get::<_, Option<String>>(6)?,
                "transactions": r.get::<_, i64>(7)?,
                "balance": r.get::<_, Option<i64>>(8)?.map(db::format_cents),
                "available": r.get::<_, Option<i64>>(9)?.map(db::format_cents),
                "balance_as_of": r.get::<_, Option<String>>(10)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "accounts": rows }))
}

fn balance_history(c: &Connection, args: &Value) -> Result<Value, String> {
    let names = Names::load(c)?;
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(1, 1000);
    let account = s(args, "account").unwrap_or("").to_lowercase();
    let mut st = c
        .prepare(
            "SELECT a.institution, a.acct_type, a.last4, b.as_of, b.ledger_cents,
                    b.available_cents, f.name
             FROM balances b
             JOIN accounts a ON a.id = b.account_id
             JOIN files f ON f.id = b.file_id
             WHERE ?1 = '' OR instr(lower(a.last4), ?1) > 0 OR instr(lower(a.institution), ?1) > 0
                OR a.id IN (SELECT account_id FROM account_names WHERE instr(lower(name), ?1) > 0)
             ORDER BY b.as_of DESC, b.file_id DESC, a.last4 LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(rusqlite::params![account, limit], |r| {
            let inst: String = r.get(0)?;
            let ty: String = r.get(1)?;
            let last4: String = r.get(2)?;
            Ok(json!({
                "account": names.label(&inst, &ty, &last4),
                "as_of": r.get::<_, String>(3)?,
                "balance": db::format_cents(r.get(4)?),
                "available": r.get::<_, Option<i64>>(5)?.map(db::format_cents),
                "source": r.get::<_, String>(6)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "balances": rows }))
}

fn coverage(c: &Connection, args: &Value) -> Result<Value, String> {
    let names = Names::load(c)?;
    let month = s(args, "month")
        .map(String::from)
        .unwrap_or_else(last_month);
    let (first, last) = month_bounds(&month)?;
    let today = db::today();
    let stop = if last < today {
        last.clone()
    } else {
        today.clone()
    };
    if stop < first {
        return Err(format!("{month} hasn't started yet"));
    }
    let accounts: Vec<(i64, String, String, String)> = {
        let mut st = c
            .prepare("SELECT id, institution, acct_type, last4 FROM accounts ORDER BY institution, last4")
            .map_err(|e| e.to_string())?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    let (f0, f1) = (
        model::day_number(&first).unwrap(),
        model::day_number(&stop).unwrap(),
    );
    let mut out = Vec::new();
    for (id, inst, ty, last4) in accounts {
        let mut st = c
            .prepare("SELECT start, end FROM coverage WHERE account_id = ?1 AND end >= ?2 AND start <= ?3")
            .map_err(|e| e.to_string())?;
        let mut spans: Vec<(i64, i64)> = st
            .query_map(rusqlite::params![id, first, stop], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .filter_map(|(a, b)| {
                Some((
                    model::day_number(&a)?.max(f0),
                    model::day_number(&b)?.min(f1),
                ))
            })
            .collect();
        spans.sort();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (a, b) in spans {
            match merged.last_mut() {
                Some(m) if a <= m.1 + 1 => m.1 = m.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        let mut gaps = Vec::new();
        let mut cur = f0;
        for &(a, b) in &merged {
            if a > cur {
                gaps.push((cur, a - 1));
            }
            cur = cur.max(b + 1);
        }
        if cur <= f1 {
            gaps.push((cur, f1));
        }
        let fmt = |v: &[(i64, i64)]| -> Vec<String> {
            v.iter()
                .map(|&(a, b)| {
                    format!(
                        "{} to {}",
                        model::date_from_day_number(a),
                        model::date_from_day_number(b)
                    )
                })
                .collect()
        };
        out.push(json!({
            "account": names.label(&inst, &ty, &last4),
            "complete": gaps.is_empty(),
            "covered": fmt(&merged),
            "missing": fmt(&gaps),
        }));
    }
    Ok(json!({ "month": month, "through": stop, "accounts": out }))
}

/// Bank rows, Amazon items and refunds as one table. Items have no account, and ids below
/// zero so they never meet a bank row's.
const LINES: &str = "
    SELECT id, tid, date, amount_cents, payee, memo, category, transfer, dup_of, account_id,
           file_id, line, 'bank' AS kind, 1 AS in_ledger, NULL AS shop FROM txns
    UNION ALL
    SELECT -2 * id, 'item' || id, date, -amount_cents, product, 'Order ' || order_id, category, 0,
           NULL, NULL, file_id, line, 'shop_item', in_ledger, shop FROM shop_items
    UNION ALL
    SELECT -2 * id - 1, 'refund' || id, date, amount_cents, 'Refund: ' || product,
           'Order ' || order_id || ', ' || reason, category, 0,
           NULL, NULL, file_id, line, 'shop_refund', in_ledger, shop FROM shop_refunds";

fn list_transactions(c: &Connection, args: &Value) -> Result<Value, String> {
    let names = Names::load(c)?;
    let mut f = Filter::new();
    f.range(args)?;
    f.account(args);
    if let Some(cat) = s(args, "category") {
        f.add("lower(t.category) = ?", vec![cat.to_lowercase().into()]);
    }
    if let Some(text) = s(args, "text") {
        let like = format!("%{}%", text.to_lowercase());
        let mut clause = "(lower(t.payee) LIKE ? OR lower(coalesce(t.memo, '')) LIKE ?
             OR t.id IN (SELECT txn_id FROM txn_labels WHERE lower(label) LIKE ?)"
            .to_string();
        let mut vals: Vec<SqlValue> = vec![like.clone().into(), like.clone().into(), like.into()];
        if let Ok(cents) = model::parse_amount_cents(text) {
            // A sign means that direction only; a bare amount means both.
            let signed = cents < 0 || text.trim_start().starts_with('+');
            clause += if signed {
                " OR t.amount_cents = ?"
            } else {
                " OR abs(t.amount_cents) = ?"
            };
            vals.push(cents.into());
        }
        f.add(&(clause + ")"), vals);
    }
    if let Some(id) = s(args, "transfer_id") {
        let tid = id.strip_prefix("t_").unwrap_or(id).to_string();
        f.add(
            "t.id IN (SELECT x.id FROM txns k JOIN transfer_pairs p ON p.txn_id = k.id
                      JOIN txns x ON x.id IN (p.txn_id, p.other_id) WHERE k.tid = ?)",
            vec![tid.into()],
        );
    }
    if let Some(v) = cents_arg(args, "min_amount") {
        f.add("t.amount_cents >= ?", vec![v.into()]);
    }
    if let Some(v) = cents_arg(args, "max_amount") {
        f.add("t.amount_cents <= ?", vec![v.into()]);
    }
    if !args
        .get("include_duplicates")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        f.add("t.dup_of IS NULL", vec![]);
    }
    if !args
        .get("include_transfers")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        f.add("t.transfer = 0", vec![]);
    }
    let limit = int(args, "limit", 100, 1000);
    let offset = int(args, "offset", 0, i64::MAX);
    let sql = format!(
        "SELECT t.tid, t.date, t.amount_cents, t.payee, t.memo, t.category, t.transfer, t.dup_of IS NOT NULL,
                a.institution, a.acct_type, a.last4, f.name, t.line,
                EXISTS (SELECT 1 FROM dup_candidates d WHERE (d.a = t.id OR d.b = t.id) AND d.verdict IS NULL),
                oa.institution, oa.acct_type, oa.last4,
                (SELECT label FROM txn_labels WHERE txn_id = t.id)
                , t.kind, t.in_ledger, t.shop || ' orders'
         FROM ({LINES}) t LEFT JOIN accounts a ON a.id = t.account_id JOIN files f ON f.id = t.file_id
         LEFT JOIN transfer_pairs tp ON tp.txn_id = t.id
         LEFT JOIN txns o ON o.id = tp.other_id LEFT JOIN accounts oa ON oa.id = o.account_id
         WHERE {} ORDER BY t.date DESC, t.id DESC LIMIT {limit} OFFSET {offset}",
        f.where_sql()
    );
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params_from_iter(f.params.iter()), |r| {
            let mut v = json!({
                "id": db::public_tid(&r.get::<_, String>(0)?),
                "date": r.get::<_, String>(1)?,
                "amount": format_cents(r.get(2)?),
                "payee": r.get::<_, String>(3)?,
                "category": r.get::<_, String>(5)?,
                "account": match r.get::<_, Option<String>>(8)? {
                    Some(inst) => names.label(&inst, &r.get::<_, String>(9)?, &r.get::<_, String>(10)?),
                    None => r.get::<_, String>(20)?,
                },
                "source": format!("{} line {}", r.get::<_, String>(11)?, r.get::<_, i64>(12)?),
            });
            if let Some(m) = r.get::<_, Option<String>>(4)? {
                v["memo"] = json!(m);
            }
            if let Some(l) = r.get::<_, Option<String>>(17)? {
                v["label"] = json!(l);
            }
            let kind: String = r.get(18)?;
            if kind != "bank" {
                v["kind"] = json!(kind);
                if !r.get::<_, bool>(19)? {
                    v["not_counted"] = json!(true);
                }
            }
            if r.get::<_, i64>(6)? == 1 {
                v["transfer"] = json!(true);
                if let Some(inst) = r.get::<_, Option<String>>(14)? {
                    v["transfer_account"] =
                        json!(names.label(&inst, &r.get::<_, String>(15)?, &r.get::<_, String>(16)?));
                }
            }
            if r.get::<_, bool>(7)? {
                v["duplicate"] = json!(true);
            }
            if r.get::<_, bool>(13)? {
                v["possible_duplicate"] = json!(true);
            }
            Ok(v)
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "count": rows.len(), "offset": offset, "transactions": rows }))
}

/// Income and expense postings, one line each, signed like bank amounts.
const FLOWS: &str = "
    SELECT p.date, p.account AS category, -p.amount_cents AS amount_cents, p.money_in,
           p.txn_id, p.item_id, p.refund_id
    FROM postings p WHERE p.kind IN ('income', 'expense')";

fn summarize(c: &Connection, args: &Value) -> Result<Value, String> {
    let one_account = s(args, "account").is_some();
    let mut f = Filter::new();
    f.range(args)?;
    f.account(args);
    // Rows that count: ledger flows, or everything that went through one account.
    let flows = if one_account {
        "SELECT id AS txn_id, date, category, amount_cents, amount_cents > 0 AS money_in,
                NULL AS item_id, NULL AS refund_id
         FROM txns WHERE dup_of IS NULL AND transfer = 0"
    } else {
        FLOWS
    };
    let from = format!(
        "({flows}) t LEFT JOIN txns b ON b.id = t.txn_id LEFT JOIN accounts a ON a.id = b.account_id"
    );
    let group = match s(args, "group_by").unwrap_or("category") {
        "category" => "t.category",
        "payee" => {
            "coalesce((SELECT label FROM txn_labels WHERE txn_id = t.txn_id), b.norm_payee,
                      (SELECT product FROM shop_items WHERE id = t.item_id),
                      (SELECT product FROM shop_refunds WHERE id = t.refund_id), '')"
        }
        "account" => {
            "CASE WHEN a.id IS NULL THEN coalesce(
                (SELECT shop FROM shop_items WHERE id = t.item_id),
                (SELECT shop FROM shop_refunds WHERE id = t.refund_id)) || ' orders' ELSE
             coalesce((SELECT name || ' (' || a.last4 || ')' FROM account_names WHERE account_id = a.id),
                      a.institution || ' ' || a.acct_type || ' ' || a.last4) END"
        }
        other => {
            return Err(format!(
                "group_by must be category, payee or account, got {other:?}"
            ));
        }
    };
    let top = int(args, "top", 25, 500);
    let where_sql = f.where_sql();
    let (income, spending, uncategorized): (i64, i64, i64) = c
        .query_row(
            &format!(
                "SELECT coalesce(SUM(CASE WHEN t.money_in THEN t.amount_cents END), 0),
                        coalesce(SUM(CASE WHEN NOT t.money_in THEN t.amount_cents END), 0),
                        coalesce(SUM(t.category = 'Uncategorized'), 0)
                 FROM {from} WHERE {where_sql}"
            ),
            params_from_iter(f.params.iter()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    let (transfers, count, flagged): (i64, i64, i64) = c
        .query_row(
            &format!(
                "SELECT coalesce(SUM(CASE WHEN t.transfer = 1 AND t.amount_cents < 0 THEN t.amount_cents END), 0),
                        COUNT(*),
                        coalesce(SUM(EXISTS (SELECT 1 FROM dup_candidates d WHERE (d.a = t.id OR d.b = t.id) AND d.verdict IS NULL)), 0)
                 FROM txns t JOIN accounts a ON a.id = t.account_id WHERE t.dup_of IS NULL AND {where_sql}"
            ),
            params_from_iter(f.params.iter()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    let side = |test: &str| -> Result<Vec<Value>, String> {
        let sql = format!(
            "SELECT {group}, SUM(t.amount_cents), COUNT(*) FROM {from}
             WHERE {where_sql} AND {test}
             GROUP BY 1 ORDER BY ABS(SUM(t.amount_cents)) DESC LIMIT {top}"
        );
        let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
        st.query_map(params_from_iter(f.params.iter()), |r| {
            Ok(json!({ "group": r.get::<_, String>(0)?, "total": format_cents(r.get(1)?), "count": r.get::<_, i64>(2)? }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
    };
    let (since, until) = range(args)?;
    Ok(json!({
        "since": since, "until": until,
        "income": format_cents(income),
        "spending": format_cents(spending),
        "net": format_cents(income + spending),
        "transfers_between_own_accounts": format_cents(-transfers),
        "transactions": count,
        "rows_waiting_on_duplicate_decision": flagged,
        "uncategorized_rows": uncategorized,
        "spending_by_group": side("NOT t.money_in")?,
        "income_by_group": side("t.money_in")?,
    }))
}

fn ledger(c: &Connection, args: &Value) -> Result<Value, String> {
    let until = s(args, "until").map(check_date).transpose()?;
    let mut st = c
        .prepare(
            "SELECT kind, account, SUM(amount_cents), COUNT(*) FROM postings
             WHERE ?1 IS NULL OR date <= ?1 GROUP BY 1, 2
             ORDER BY CASE kind WHEN 'asset' THEN 0 WHEN 'liability' THEN 1 WHEN 'clearing' THEN 2
                      WHEN 'equity' THEN 3 WHEN 'income' THEN 4 ELSE 5 END, ABS(SUM(amount_cents)) DESC",
        )
        .map_err(|e| e.to_string())?;
    let mut total = 0;
    let rows = st
        .query_map([&until], |r| {
            let cents: i64 = r.get(2)?;
            total += cents;
            Ok(
                json!({ "kind": r.get::<_, String>(0)?, "account": r.get::<_, String>(1)?,
                       "balance": format_cents(cents), "postings": r.get::<_, i64>(3)? }),
            )
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "until": until, "total": format_cents(total), "accounts": rows }))
}

fn ledger_entries(c: &Connection, args: &Value) -> Result<Value, String> {
    let err = |e: rusqlite::Error| e.to_string();
    let account = s(args, "account").ok_or("account is required")?;
    let kind = s(args, "kind");
    let until = s(args, "until").map(check_date).transpose()?;
    let month = s(args, "month");
    if let Some(m) = month {
        month_bounds(m)?;
    }
    let limit = int(args, "limit", 100, 1000);
    let offset = int(args, "offset", 0, i64::MAX);

    let mut st = c
        .prepare(
            "SELECT substr(date, 1, 7), SUM(amount_cents), COUNT(*) FROM postings
             WHERE account = ?1 AND (?2 IS NULL OR kind = ?2) AND (?3 IS NULL OR date <= ?3)
             GROUP BY 1 ORDER BY 1 DESC",
        )
        .map_err(err)?;
    let mut balance = 0;
    let months = st
        .query_map(rusqlite::params![account, kind, until], |r| {
            let cents: i64 = r.get(1)?;
            balance += cents;
            Ok(
                json!({ "month": r.get::<_, String>(0)?, "change": format_cents(cents),
                       "postings": r.get::<_, i64>(2)? }),
            )
        })
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;

    // The running balance counts every posting, whichever month is shown.
    let mut st = c
        .prepare(
            "SELECT id, entry, date, amount_cents, balance FROM (
                 SELECT id, entry, date, amount_cents,
                        SUM(amount_cents) OVER (ORDER BY date, id ROWS UNBOUNDED PRECEDING) AS balance
                 FROM postings
                 WHERE account = ?1 AND (?2 IS NULL OR kind = ?2) AND (?3 IS NULL OR date <= ?3))
             WHERE ?4 IS NULL OR substr(date, 1, 7) = ?4
             ORDER BY date DESC, id DESC LIMIT ?5 OFFSET ?6",
        )
        .map_err(err)?;
    let found: Vec<(i64, i64, String, i64, i64)> = st
        .query_map(
            rusqlite::params![account, kind, until, month, limit, offset],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(err)?
        .collect::<Result<_, _>>()
        .map_err(err)?;

    // A side with no row of its own is a whole shipment or refund, or an opening balance.
    let mut st = c
        .prepare(
            "SELECT p.id, p.account, p.kind, p.amount_cents,
                    COALESCE((SELECT label FROM txn_labels WHERE txn_id = t.id), t.payee, i.product,
                             'Refund: ' || COALESCE(NULLIF(b.product, ''), 'order ' || b.order_id)),
                    COALESCE(t.date, i.date, b.date), t.payee, t.memo,
                    COALESCE(i.order_id, b.order_id), b.reason, f.name, COALESCE(t.line, i.line, b.line)
             FROM postings p
             LEFT JOIN txns t ON t.id = p.txn_id
             LEFT JOIN shop_items i ON i.id = p.item_id
             LEFT JOIN shop_refunds b ON b.id = p.refund_id
             LEFT JOIN files f ON f.id = COALESCE(t.file_id, i.file_id, b.file_id)
             WHERE p.entry = ?1 ORDER BY p.id",
        )
        .map_err(err)?;
    let mut entries = Vec::new();
    for (id, entry, date, cents, running) in found {
        let mut order: Option<String> = None;
        let mut refund = false;
        let mut sides = st
            .query_map([entry], |r| {
                let mut v = json!({
                    "account": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "amount": format_cents(r.get(3)?),
                });
                if r.get::<_, i64>(0)? == id {
                    v["this"] = json!(true);
                }
                let what: Option<String> = r.get(4)?;
                if let Some(payee) = r.get::<_, Option<String>>(6)?
                    && what.as_ref() != Some(&payee)
                {
                    v["payee"] = json!(payee);
                }
                for (key, col) in [
                    ("description", 4),
                    ("date", 5),
                    ("memo", 7),
                    ("order", 8),
                    ("reason", 9),
                ] {
                    if let Some(x) = r.get::<_, Option<String>>(col)?.filter(|x| !x.is_empty()) {
                        v[key] = json!(x);
                    }
                }
                if let Some(file) = r.get::<_, Option<String>>(10)? {
                    v["source"] = json!(format!("{file} line {}", r.get::<_, i64>(11)?));
                }
                if let Some(o) = r.get::<_, Option<String>>(8)? {
                    order = Some(o);
                    refund |= r.get::<_, Option<String>>(9)?.is_some();
                }
                Ok(v)
            })
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        let whole = match &order {
            Some(o) if refund => format!("Refund, order {o}"),
            Some(o) => format!("Order {o}"),
            None => "Opening balance".to_string(),
        };
        let mut description = Value::Null;
        for side in &mut sides {
            if side.get("description").is_none() {
                side["description"] = json!(whole);
            }
            if side.get("this").is_some() {
                description = side["description"].clone();
            }
        }
        entries.push(json!({
            "date": date, "description": description, "amount": format_cents(cents),
            "balance": format_cents(running), "sides": sides,
        }));
    }
    Ok(
        json!({ "account": account, "kind": kind, "until": until, "balance": format_cents(balance),
               "months": months, "count": entries.len(), "offset": offset, "entries": entries }),
    )
}

fn shop_spending(c: &Connection, args: &Value) -> Result<Value, String> {
    let (since, until) = range(args)?;
    let mut st = c
        .prepare(
            "SELECT category, SUM(cost), SUM(back), SUM(cost) - SUM(back), SUM(n) FROM (
                 SELECT date, category, amount_cents AS cost, 0 AS back, 1 AS n FROM shop_items
                 UNION ALL SELECT date, category, 0, amount_cents, 0 FROM shop_refunds)
             WHERE (?1 IS NULL OR date >= ?1) AND (?2 IS NULL OR date <= ?2)
             GROUP BY 1 ORDER BY 4 DESC",
        )
        .map_err(|e| e.to_string())?;
    let mut total = 0;
    let rows = st
        .query_map([&since, &until], |r| {
            let net: i64 = r.get(3)?;
            total += net;
            Ok(
                json!({ "category": r.get::<_, String>(0)?, "bought": format_cents(r.get(1)?),
                       "refunded": format_cents(r.get(2)?), "net": format_cents(net),
                       "items": r.get::<_, i64>(4)? }),
            )
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let first: Option<String> = c
        .query_row("SELECT MIN(date) FROM shop_items", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(
        json!({ "since": since, "until": until, "first_item": first, "total": format_cents(total), "categories": rows }),
    )
}

fn by_category(c: &Connection, month: &str) -> Result<Vec<(String, i64)>, String> {
    let (a, b) = month_bounds(month)?;
    let mut st = c
        .prepare(&format!(
            "SELECT category, SUM(amount_cents) FROM ({FLOWS}) WHERE date BETWEEN ?1 AND ?2 GROUP BY category"
        ))
        .map_err(|e| e.to_string())?;
    st.query_map([a, b], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

fn compare_months(c: &Connection, args: &Value) -> Result<Value, String> {
    let ma = s(args, "a").ok_or("a is required")?;
    let mb = s(args, "b").ok_or("b is required")?;
    let a = by_category(c, ma)?;
    let b = by_category(c, mb)?;
    let mut cats: Vec<String> = a.iter().chain(b.iter()).map(|x| x.0.clone()).collect();
    cats.sort();
    cats.dedup();
    let get = |v: &[(String, i64)], k: &str| v.iter().find(|x| x.0 == k).map_or(0, |x| x.1);
    let mut rows: Vec<(i64, Value)> = cats
        .iter()
        .map(|k| {
            let (x, y) = (get(&a, k), get(&b, k));
            ((y - x).abs(), json!({ "category": k, ma: format_cents(x), mb: format_cents(y), "change": format_cents(y - x) }))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    Ok(json!({ "categories": rows.into_iter().map(|r| r.1).collect::<Vec<_>>() }))
}

fn list_files(app: &App, args: &Value) -> Result<Value, String> {
    let limit = int(args, "limit", 50, 1000);
    let mut sql = String::from("SELECT name, kind, status, detail, received_at, path FROM files");
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(st) = s(args, "status") {
        sql.push_str(" WHERE status = ?");
        params.push(st.to_string().into());
    }
    sql.push_str(&format!(" ORDER BY id DESC LIMIT {limit}"));
    let mut st = app.db.conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params_from_iter(params.iter()), |r| {
            Ok(json!({
                "name": r.get::<_, String>(0)?,
                "kind": r.get::<_, String>(1)?,
                "status": r.get::<_, String>(2)?,
                "detail": r.get::<_, Option<String>>(3)?,
                "received_at": r.get::<_, String>(4)?,
                "stored_as": r.get::<_, Option<String>>(5)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "config_problems": app.warnings, "files": rows }))
}

fn list_dups(c: &Connection, args: &Value) -> Result<Value, String> {
    let names = Names::load(c)?;
    let limit = int(args, "limit", 50, 500);
    let decided = args
        .get("include_decided")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sql = format!(
        "SELECT d.reason, d.verdict,
                x.tid, x.date, x.amount_cents, x.payee, fx.name, x.line, x.format,
                y.tid, y.date, y.amount_cents, y.payee, fy.name, y.line, y.format,
                a.institution, a.acct_type, a.last4
         FROM dup_candidates d
         JOIN txns x ON x.id = d.a JOIN txns y ON y.id = d.b
         JOIN files fx ON fx.id = x.file_id JOIN files fy ON fy.id = y.file_id
         JOIN accounts a ON a.id = x.account_id
         {} ORDER BY y.date DESC LIMIT {limit}",
        if decided {
            ""
        } else {
            "WHERE d.verdict IS NULL"
        }
    );
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let row = |r: &rusqlite::Row, i: usize| -> rusqlite::Result<Value> {
        Ok(json!({
            "id": db::public_tid(&r.get::<_, String>(i)?),
            "date": r.get::<_, String>(i + 1)?,
            "amount": format_cents(r.get(i + 2)?),
            "payee": r.get::<_, String>(i + 3)?,
            "source": format!("{} line {} ({})", r.get::<_, String>(i + 4)?, r.get::<_, i64>(i + 5)?, r.get::<_, String>(i + 6)?),
        }))
    };
    let pairs = st
        .query_map([], |r| {
            let reason: String = r.get(0)?;
            let explain = match reason.as_str() {
                "same_file" => "two identical rows in one file: either two real purchases or the merchant charged twice",
                "cross_format" => "same account, amount and merchant from two kinds of export (QFX and CSV)",
                "id_changed" => "same account, amount and merchant a few days apart with different bank ids, often pending then posted",
                _ => "added by hand in decisions.toml",
            };
            Ok(json!({
                "account": names.label(&r.get::<_, String>(16)?, &r.get::<_, String>(17)?, &r.get::<_, String>(18)?),
                "reason": reason,
                "explanation": explain,
                "decision": r.get::<_, Option<String>>(1)?,
                "a": row(r, 2)?,
                "b": row(r, 9)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "pairs": pairs,
        "how_to_decide": "Add to decisions.toml in the store: [[decision]] a = \"<a id>\" b = \"<b id>\" verdict = \"same\" (b is left out of totals) or \"keep_both\". The service picks it up on the next request."
    }))
}

pub fn prompts() -> Value {
    json!([
        {
            "name": "monthly_review",
            "description": "Review a month: missing downloads, spending vs income, biggest changes, uncategorized rows and duplicates to decide.",
            "arguments": [{ "name": "month", "description": "YYYY-MM (default last month)", "required": false }]
        },
        {
            "name": "subscription_check",
            "description": "Find repeating charges (subscriptions and memberships) over the last few months.",
            "arguments": [{ "name": "months", "description": "How many months back (default 6)", "required": false }]
        }
    ])
}

pub fn get_prompt(name: &str, args: &Value) -> Result<Value, String> {
    let text = match name {
        "monthly_review" => {
            let m = s(args, "month")
                .map(String::from)
                .unwrap_or_else(last_month);
            month_bounds(&m)?;
            format!(
                "Review my finances for {m}.\n\
                 1. Call coverage for {m}. If any account has missing days, list them first: I need to download those before the numbers are complete.\n\
                 2. Call summarize for {m} grouped by category, and compare_months with the month before.\n\
                 3. Tell me money in, money out and the net, the three categories that changed most, and anything unusual.\n\
                 4. Call list_possible_duplicates and say which pairs look like real double charges and which look like the same transaction twice.\n\
                 5. List the biggest Uncategorized payees and suggest [[category]] rules for profiles.toml.\n\
                 Keep it short and lead with what needs me."
            )
        }
        "subscription_check" => {
            let n = args
                .get("months")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(6)
                .clamp(1, 24);
            let since = db::shift_date(&db::today(), -31 * n);
            format!(
                "Find my repeating charges since {since}. Call list_transactions with since={since}, include_transfers=false and a high limit, \
                 then group money-out rows by payee and look for ones that repeat monthly, yearly or weekly with similar amounts. \
                 List each with its amount, how often, the last date, and whether the amount went up. Flag any I might have forgotten."
            )
        }
        _ => return Err(format!("unknown prompt: {name}")),
    };
    Ok(json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_entries_explain_every_balance() {
        let db = db::Db::open_in_memory();
        db.conn
            .execute_batch(
                "INSERT INTO files (id, sha256, name, kind, status, received_at)
                     VALUES (1, 'x', 'f.qfx', 'ofx', 'parsed', '2026-01-31T00:00:00Z');
                 INSERT INTO accounts (id, akey, institution, acct_type, last4)
                     VALUES (1, 'k1', 'CU', 'checking', '1111'), (2, 'k2', 'Bank', 'credit_card', '2222');
                 INSERT INTO balances (account_id, as_of, ledger_cents, file_id)
                     VALUES (1, '2026-02-28', 10000, 1);
                 INSERT INTO txns (id, tid, account_id, date, amount_cents, payee, norm_payee, file_id, line, format, transfer)
                     VALUES (1, 'aa', 1, '2026-02-02', -5399, 'PAY CARD', '', 1, 1, 'ofx', 1),
                            (2, 'bb', 2, '2026-02-03', 5399, 'PAYMENT', '', 1, 2, 'ofx', 1),
                            (3, 'cc', 2, '2026-01-03', -5399, 'RING', '', 1, 3, 'ofx', 0),
                            (4, 'dd', 1, '2026-01-05', 700, 'FOUND', '', 1, 4, 'ofx', 0);
                 INSERT INTO transfer_pairs VALUES (1, 2), (2, 1);
                 INSERT INTO txn_labels VALUES (3, 'Doorbell plan');",
            )
            .unwrap();
        crate::ledger::rebuild(&db.conn, &Default::default()).unwrap();
        let get = |args: Value| ledger_entries(&db.conn, &args).unwrap();
        let all = ledger(&db.conn, &json!({})).unwrap();
        for a in all["accounts"].as_array().unwrap() {
            let v = get(json!({ "account": a["account"], "kind": a["kind"] }));
            assert_eq!(v["balance"], a["balance"]);
            assert_eq!(v["entries"][0]["balance"], a["balance"], "{v}");
            assert_eq!(v["count"], a["postings"]);
        }
        // Two accounts share this name.
        let spent = get(json!({ "account": "Uncategorized", "kind": "expense" }));
        let e = &spent["entries"][0];
        assert_eq!(
            (&e["description"], &e["amount"]),
            (&json!("Doorbell plan"), &json!("53.99"))
        );
        assert_eq!(e["sides"][0]["payee"], "RING");
        assert_eq!(e["sides"][0]["source"], "f.qfx line 3");
        assert_eq!(e["sides"][1]["this"], true);
        // One month, with the balance still counting what came before it.
        let card = e["sides"][0]["account"].clone();
        let feb = get(json!({ "account": card, "month": "2026-02" }));
        assert_eq!(
            (&feb["count"], &feb["entries"][0]["balance"]),
            (&json!(1), &json!("0.00"))
        );
        assert_eq!(feb["months"].as_array().unwrap().len(), 2);
        let jan = get(json!({ "account": card, "until": "2026-01-31" }));
        assert_eq!(jan["balance"], "-53.99");
        let opening = get(json!({ "account": "Opening balances" }));
        assert_eq!(opening["entries"][0]["description"], "Opening balance");
        assert_eq!(get(json!({ "account": "No such" }))["count"], 0);
        assert!(ledger_entries(&db.conn, &json!({})).is_err());
    }

    #[test]
    fn finds_amounts_and_both_sides_of_a_transfer() {
        let db = db::Db::open_in_memory();
        db.conn
            .execute_batch(
                "INSERT INTO files (id, sha256, name, kind, status, received_at)
                     VALUES (1, 'x', 'f.qfx', 'ofx', 'parsed', '2026-01-31T00:00:00Z');
                 INSERT INTO accounts (id, akey, institution, acct_type, last4)
                     VALUES (1, 'k1', 'CU', 'checking', '1111'), (2, 'k2', 'Bank', 'credit_card', '2222');
                 INSERT INTO txns (id, tid, account_id, date, amount_cents, payee, norm_payee, file_id, line, format, transfer)
                     VALUES (1, 'aa', 1, '2026-01-26', -5399, 'PAY CARD', '', 1, 1, 'ofx', 1),
                            (2, 'bb', 2, '2026-01-26', 5399, 'PAYMENT', '', 1, 2, 'ofx', 1),
                            (3, 'cc', 2, '2026-01-03', -5399, 'RING', '', 1, 3, 'ofx', 0),
                            (4, 'dd', 2, '2026-01-02', -100, 'REF 53.99', '', 1, 4, 'ofx', 0);
                 INSERT INTO transfer_pairs VALUES (1, 2), (2, 1);
                 INSERT INTO txn_labels VALUES (3, 'Doorbell plan');",
            )
            .unwrap();
        crate::ledger::rebuild(&db.conn, &Default::default()).unwrap();
        let ids = |args: Value| -> Vec<String> {
            list_transactions(&db.conn, &args).unwrap()["transactions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            ids(json!({ "text": "53.99" })),
            ["t_bb", "t_aa", "t_cc", "t_dd"]
        );
        assert_eq!(
            ids(json!({ "text": "$53.99", "account": "2222" })),
            ["t_bb", "t_cc"]
        );
        assert_eq!(ids(json!({ "text": "-53.99" })), ["t_aa", "t_cc"]);
        assert_eq!(ids(json!({ "text": "+53.99" })), ["t_bb"]);
        assert_eq!(ids(json!({ "text": "ring" })), ["t_cc"]);
        assert_eq!(ids(json!({ "text": "doorbell" })), ["t_cc"]);
        db.conn
            .execute("INSERT INTO account_names VALUES (1, 'Household')", [])
            .unwrap();
        assert_eq!(ids(json!({ "account": "household" })), ["t_aa"]);
        assert_eq!(ids(json!({ "account": "1111" })), ["t_aa"]);
        let accounts = list_accounts(&db.conn).unwrap().to_string();
        assert!(accounts.contains("Household (1111)"), "{accounts}");
        let by = summarize(
            &db.conn,
            &json!({ "group_by": "account", "month": "2026-01" }),
        )
        .unwrap()
        .to_string();
        assert!(!by.contains("CU checking 1111"), "{by}");
        let by_payee = summarize(
            &db.conn,
            &json!({ "group_by": "payee", "month": "2026-01" }),
        )
        .unwrap()
        .to_string();
        assert!(by_payee.contains("Doorbell plan"), "{by_payee}");
        assert_eq!(ids(json!({ "transfer_id": "t_aa" })), ["t_bb", "t_aa"]);
        assert_eq!(ids(json!({ "transfer_id": "t_bb" })), ["t_bb", "t_aa"]);
        assert!(ids(json!({ "transfer_id": "t_cc" })).is_empty());
        let v = list_transactions(&db.conn, &json!({ "transfer_id": "t_aa" })).unwrap();
        assert_eq!(
            v["transactions"][1]["transfer_account"],
            label("Bank", "credit_card", "2222")
        );
    }
}
