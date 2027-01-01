//! SQLite database: files received, accounts, transactions, possible duplicates.
//!
//! The database is derived data. Everything in it can be rebuilt from the raw store,
//! `pdf-sent.log` and `decisions.toml` (see `bank-drop rebuild`), so nothing you decide
//! lives only here.
//!
//! Duplicate handling:
//! - The same file twice is caught by its SHA-256 before it gets here.
//! - Each transaction gets a stable id (`tid`) from its content: `FITID` within the account
//!   for OFX, or account + date + amount + cleaned payee + its count among identical rows in
//!   that file for CSV. Re-importing an overlapping download inserts nothing new.
//!   If one file gives the same `FITID` to different amounts, they are kept apart.
//! - After an import, each new transaction is compared with others in the same account:
//!   same amount, dates within [`DUP_WINDOW_DAYS`], similar payee. Matches are written to
//!   `dup_candidates` for a human to decide; nothing is hidden until `decisions.toml` says
//!   the pair is the same transaction.

use crate::model::{self, AccountKey, Format, ParsedAccount, ParsedFile};
use crate::profiles::Profiles;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Two rows this many days apart or closer can be flagged as one transaction.
pub const DUP_WINDOW_DAYS: i64 = 3;
/// Transfers between your own accounts are paired within this many days.
pub const TRANSFER_WINDOW_DAYS: i64 = 3;

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY,
    sha256 TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    path TEXT,
    kind TEXT NOT NULL,          -- pdf, ofx, csv, qif, other
    status TEXT NOT NULL,        -- parsed, sent_to_papra, held, unknown, rejected, error
    detail TEXT,
    received_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY,
    akey TEXT NOT NULL UNIQUE,
    institution TEXT NOT NULL,
    acct_type TEXT NOT NULL,
    last4 TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS institution_names (  -- names from the files, for renamed accounts
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
    original TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS coverage (
    account_id INTEGER NOT NULL REFERENCES accounts(id),
    file_id INTEGER NOT NULL REFERENCES files(id),
    start TEXT NOT NULL,
    end TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS balances (     -- as the bank reported them, one per file
    account_id INTEGER NOT NULL REFERENCES accounts(id),
    file_id INTEGER NOT NULL REFERENCES files(id),
    as_of TEXT NOT NULL,
    ledger_cents INTEGER NOT NULL,
    available_cents INTEGER,
    PRIMARY KEY (account_id, file_id)
);
CREATE TABLE IF NOT EXISTS txns (
    id INTEGER PRIMARY KEY,
    tid TEXT NOT NULL UNIQUE,
    account_id INTEGER NOT NULL REFERENCES accounts(id),
    date TEXT NOT NULL,
    amount_cents INTEGER NOT NULL,
    payee TEXT NOT NULL,
    norm_payee TEXT NOT NULL,
    memo TEXT,
    category TEXT NOT NULL DEFAULT 'Uncategorized',
    fitid TEXT,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    format TEXT NOT NULL,
    dup_of INTEGER REFERENCES txns(id),   -- set when decisions.toml says it's the same as another
    transfer INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS txns_account_date ON txns(account_id, date);
CREATE INDEX IF NOT EXISTS txns_date ON txns(date);
CREATE TABLE IF NOT EXISTS dup_candidates (
    a INTEGER NOT NULL REFERENCES txns(id),
    b INTEGER NOT NULL REFERENCES txns(id),
    reason TEXT NOT NULL,        -- same_file, cross_format, id_changed
    verdict TEXT,                -- NULL (waiting), same, keep_both
    PRIMARY KEY (a, b)
);
CREATE TABLE IF NOT EXISTS transfer_pairs (  -- both ways round, so either side finds the other
    txn_id INTEGER PRIMARY KEY REFERENCES txns(id),
    other_id INTEGER NOT NULL REFERENCES txns(id)
);
CREATE TABLE IF NOT EXISTS account_names (  -- names given by [[account]] rules
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
    name TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS txn_labels (  -- names given by [[label]] rules
    txn_id INTEGER PRIMARY KEY REFERENCES txns(id),
    label TEXT NOT NULL
);
"#;

pub struct Db {
    pub conn: Connection,
}

/// What one import added.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ImportStats {
    pub new: usize,
    pub already_had: usize,
    pub flagged: usize,
    /// Per account: (label, first date, last date).
    pub accounts: Vec<(String, String, String)>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Decisions {
    #[serde(default)]
    pub decision: Vec<Decision>,
    /// Standing rules for payments that really do happen twice on one day.
    #[serde(default)]
    pub always_keep: Vec<KeepRule>,
}

/// Settles matching `same_file` pairs as `keep_both`. It never touches `id_changed` or
/// `cross_format` pairs, which are how a real duplicate from another download shows up.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct KeepRule {
    /// Case-insensitive text found in the payee or memo of both rows.
    pub contains: String,
    /// Exact amount such as "125.00", sign ignored. Leave out to match any amount.
    #[serde(default)]
    pub amount: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

impl KeepRule {
    fn amount_cents(&self) -> Result<Option<i64>, String> {
        self.amount
            .as_deref()
            .map(|a| model::parse_amount_cents(a).map(i64::abs))
            .transpose()
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    /// Public transaction ids (`t_...`) as list_possible_duplicates shows them.
    pub a: String,
    pub b: String,
    /// `same`: b is the same transaction as a and is left out of totals. `keep_both`.
    pub verdict: String,
    #[serde(default)]
    pub note: Option<String>,
}

impl Decisions {
    pub fn load(path: &Path) -> Result<Decisions, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Decisions::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let d: Decisions = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        for x in &d.decision {
            if x.verdict != "same" && x.verdict != "keep_both" {
                return Err(format!(
                    "{}: verdict must be \"same\" or \"keep_both\", got {:?}",
                    path.display(),
                    x.verdict
                ));
            }
        }
        for r in &d.always_keep {
            if r.contains.trim().is_empty() {
                return Err(format!(
                    "{}: always_keep needs some text in contains",
                    path.display()
                ));
            }
            r.amount_cents()
                .map_err(|e| format!("{}: always_keep: {e}", path.display()))?;
        }
        Ok(d)
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn short_hash(s: &str) -> String {
    sha256_hex(s.as_bytes())[..16].to_string()
}

/// Public id for a transaction, as shown to Claude and used in decisions.toml.
pub fn public_tid(tid: &str) -> String {
    format!("t_{tid}")
}

/// Card accounts and bank accounts never share an id space.
fn type_family(acct_type: &str) -> &'static str {
    match acct_type {
        "credit_card" | "creditcard" | "credit" | "card" => "card",
        _ => "bank",
    }
}

/// Stable account key. Built from the account number (not the bank's name, which differs
/// between QFX and CSV), so a QFX and a CSV for the same account line up when the CSV
/// profile gives the full account number.
pub fn account_key(k: &AccountKey) -> String {
    let id: String = k
        .acct_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if id.len() >= 6 {
        short_hash(&format!("{}|{}", type_family(&k.acct_type), id))
    } else {
        // A short id from a CSV profile: keep it apart per institution.
        short_hash(&format!(
            "{}|{}|{}",
            type_family(&k.acct_type),
            k.institution.to_lowercase(),
            id
        ))
    }
}

pub fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let day = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        model::date_from_day_number(day),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

pub fn today() -> String {
    now_rfc3339()[..10].to_string()
}

pub fn shift_date(iso: &str, days: i64) -> String {
    model::day_number(iso)
        .map(|n| model::date_from_day_number(n + days))
        .unwrap_or_else(|| iso.to_string())
}

/// Payees close enough to be the same merchant: one contains the other, the first word
/// matches, or half the words are shared.
pub fn similar_payee(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return a == b;
    }
    if a == b || a.contains(b) || b.contains(a) {
        return true;
    }
    let wa: Vec<&str> = a.split(' ').collect();
    let wb: Vec<&str> = b.split(' ').collect();
    if wa[0] == wb[0] && wa[0].len() >= 3 {
        return true;
    }
    let shared = wa.iter().filter(|w| wb.contains(w)).count();
    let total = wa.len().max(wb.len());
    total > 0 && shared * 2 >= total
}

pub fn format_cents(c: i64) -> String {
    let sign = if c < 0 { "-" } else { "" };
    let a = c.unsigned_abs();
    format!("{sign}{}.{:02}", a / 100, a % 100)
}

impl Db {
    pub fn open(path: &Path) -> Result<Db, String> {
        let conn = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for sql in [SCHEMA, crate::shop::SCHEMA, crate::ledger::SCHEMA] {
            conn.execute_batch(sql)
                .map_err(|e| format!("schema: {e}"))?;
        }
        Ok(Db { conn })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Db {
        let conn = Connection::open_in_memory().unwrap();
        for sql in [SCHEMA, crate::shop::SCHEMA, crate::ledger::SCHEMA] {
            conn.execute_batch(sql).unwrap();
        }
        Db { conn }
    }

    pub fn file_by_sha(&self, sha: &str) -> Result<Option<(String, String, String)>, String> {
        self.conn
            .query_row(
                "SELECT name, status, received_at FROM files WHERE sha256 = ?1",
                [sha],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_file(
        &self,
        sha: &str,
        name: &str,
        path: Option<&str>,
        kind: &str,
        status: &str,
        detail: Option<&str>,
        received_at: &str,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO files (sha256, name, path, kind, status, detail, received_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![sha, name, path, kind, status, detail, received_at],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Pairs still waiting on a decision that involve a row from this file.
    pub fn waiting_pairs(&self, file_id: i64) -> Result<usize, String> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM dup_candidates d
                 JOIN txns ta ON ta.id = d.a
                 JOIN txns tb ON tb.id = d.b
                 WHERE d.verdict IS NULL AND (ta.file_id = ?1 OR tb.file_id = ?1)",
                [file_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
            .map_err(|e| e.to_string())
    }

    /// Imports a parsed file already recorded as `file_id`. Runs in one transaction.
    pub fn import(
        &mut self,
        file_id: i64,
        parsed: &ParsedFile,
        profiles: &Profiles,
    ) -> Result<ImportStats, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let db = Db::wrap(&tx);
        let mut stats = ImportStats::default();
        let mut new_ids = Vec::new();
        for acct in &parsed.accounts {
            let (n, had, ids, label) = db.import_account(file_id, parsed.format, acct, profiles)?;
            stats.new += n;
            stats.already_had += had;
            new_ids.extend(ids);
            if let Some(l) = label {
                stats.accounts.push(l);
            }
        }
        for id in &new_ids {
            stats.flagged += db.flag_duplicates(*id)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(stats)
    }

    /// A borrowed view, so the import helpers run inside a transaction.
    fn wrap(conn: &Connection) -> DbRef<'_> {
        DbRef { conn }
    }

    /// Re-applies category rules, duplicate decisions and transfer pairing to every row.
    pub fn refresh(
        &mut self,
        profiles: &Profiles,
        decisions: &Decisions,
    ) -> Result<Vec<String>, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let mut warnings = Vec::new();
        {
            // Labels and categories.
            tx.execute("DELETE FROM txn_labels", [])
                .map_err(|e| e.to_string())?;
            let rows: Vec<(i64, String, i64)> = {
                let mut st = tx
                    .prepare("SELECT id, payee, amount_cents FROM txns")
                    .map_err(|e| e.to_string())?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|e| e.to_string())?
                    .collect::<Result<_, _>>()
                    .map_err(|e| e.to_string())?
            };
            let mut name = tx
                .prepare("INSERT INTO txn_labels (txn_id, label) VALUES (?1, ?2)")
                .map_err(|e| e.to_string())?;
            let mut up = tx
                .prepare("UPDATE txns SET category = ?1 WHERE id = ?2")
                .map_err(|e| e.to_string())?;
            for (id, payee, cents) in rows {
                let rule = profiles.label_for(&payee, cents);
                if let Some(r) = rule {
                    name.execute(params![id, r.name.trim()])
                        .map_err(|e| e.to_string())?;
                }
                let category = rule
                    .and_then(|r| r.category.as_deref())
                    .map(|c| c.trim().to_string())
                    .unwrap_or_else(|| profiles.category_for(&payee));
                up.execute(params![category, id])
                    .map_err(|e| e.to_string())?;
            }

            apply_institution_names(&tx, profiles)?;
            apply_account_names(&tx, profiles)?;

            // Duplicate decisions.
            tx.execute_batch(
                "UPDATE txns SET dup_of = NULL; UPDATE dup_candidates SET verdict = NULL;",
            )
            .map_err(|e| e.to_string())?;
            // Rules first, so a decision about one pair overrides them.
            apply_keep_rules(&tx, &decisions.always_keep)?;
            for d in &decisions.decision {
                let ida = lookup_public(&tx, &d.a)?;
                let idb = lookup_public(&tx, &d.b)?;
                let (Some(ida), Some(idb)) = (ida, idb) else {
                    warnings.push(format!(
                        "decisions.toml: {} / {} not found, skipped",
                        d.a, d.b
                    ));
                    continue;
                };
                if ida == idb {
                    warnings.push(format!(
                        "decisions.toml: {} paired with itself, skipped",
                        d.a
                    ));
                    continue;
                }
                let (lo, hi) = (ida.min(idb), ida.max(idb));
                tx.execute(
                    "INSERT INTO dup_candidates (a, b, reason, verdict) VALUES (?1, ?2, 'manual', ?3)
                     ON CONFLICT(a, b) DO UPDATE SET verdict = excluded.verdict",
                    params![lo, hi, d.verdict],
                )
                .map_err(|e| e.to_string())?;
                if d.verdict == "same" {
                    tx.execute(
                        "UPDATE txns SET dup_of = ?1 WHERE id = ?2",
                        params![ida, idb],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }

            // Transfers between your own accounts: equal and opposite amounts, different
            // accounts, a few days apart. Greedy: rows that name each other's account first
            // ("To Share 0007"), then closest dates.
            tx.execute_batch("UPDATE txns SET transfer = 0; DELETE FROM transfer_pairs;")
                .map_err(|e| e.to_string())?;
            let rows: Vec<TransferRow> = {
                let mut st = tx
                    .prepare(
                        "SELECT t.id, t.account_id, t.date, t.amount_cents, t.payee, a.last4
                         FROM txns t JOIN accounts a ON a.id = t.account_id
                         WHERE t.dup_of IS NULL AND t.amount_cents <> 0 ORDER BY t.date, t.id",
                    )
                    .map_err(|e| e.to_string())?;
                st.query_map([], |r| {
                    Ok(TransferRow {
                        id: r.get(0)?,
                        account: r.get(1)?,
                        date: r.get(2)?,
                        cents: r.get(3)?,
                        payee: r.get(4)?,
                        last4: r.get(5)?,
                    })
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?
            };
            let pairs = pair_transfers(&rows);
            let mut up = tx
                .prepare("UPDATE txns SET transfer = 1 WHERE id = ?1")
                .map_err(|e| e.to_string())?;
            let mut link = tx
                .prepare("INSERT INTO transfer_pairs (txn_id, other_id) VALUES (?1, ?2)")
                .map_err(|e| e.to_string())?;
            for (a, b) in pairs {
                for (id, other) in [(a, b), (b, a)] {
                    up.execute([id]).map_err(|e| e.to_string())?;
                    link.execute([id, other]).map_err(|e| e.to_string())?;
                }
            }
            crate::ledger::rebuild(&tx, profiles)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(warnings)
    }
}

fn apply_keep_rules(conn: &Connection, rules: &[KeepRule]) -> Result<(), String> {
    if rules.is_empty() {
        return Ok(());
    }
    let rules = rules
        .iter()
        .map(|r| Ok((r.contains.trim().to_uppercase(), r.amount_cents()?)))
        .collect::<Result<Vec<_>, String>>()?;
    let pairs: Vec<(i64, i64, i64, String, String)> = {
        let mut st = conn
            .prepare(
                "SELECT d.a, d.b, ta.amount_cents,
                        ta.payee || char(10) || COALESCE(ta.memo, ''),
                        tb.payee || char(10) || COALESCE(tb.memo, '')
                 FROM dup_candidates d
                 JOIN txns ta ON ta.id = d.a
                 JOIN txns tb ON tb.id = d.b
                 WHERE d.reason = 'same_file'",
            )
            .map_err(|e| e.to_string())?;
        st.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?
    };
    for (a, b, cents, ta, tb) in pairs {
        let (ta, tb) = (ta.to_uppercase(), tb.to_uppercase());
        let hit = rules.iter().any(|(text, amount)| {
            ta.contains(text) && tb.contains(text) && amount.is_none_or(|x| x == cents.abs())
        });
        if hit {
            conn.execute(
                "UPDATE dup_candidates SET verdict = 'keep_both' WHERE a = ?1 AND b = ?2",
                [a, b],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn lookup_public(conn: &Connection, public: &str) -> Result<Option<i64>, String> {
    let tid = public.strip_prefix("t_").unwrap_or(public);
    conn.query_row("SELECT id FROM txns WHERE tid = ?1", [tid], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())
}

struct TransferRow {
    id: i64,
    account: i64,
    date: String,
    cents: i64,
    payee: String,
    last4: String,
}

impl TransferRow {
    /// Whether the payee has the other account's last 4 as a word of its own.
    fn names(&self, other: &TransferRow) -> bool {
        self.payee
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| !w.is_empty() && w == other.last4)
    }
}

/// Pairs rows into transfers.
fn pair_transfers(rows: &[TransferRow]) -> Vec<(i64, i64)> {
    let mut by_amount: HashMap<i64, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        by_amount.entry(r.cents).or_default().push(i);
    }
    // (names missing, days apart, row, row): the smallest is the best match.
    let mut candidates: Vec<(u8, i64, usize, usize)> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if r.cents >= 0 {
            continue;
        }
        let Some(others) = by_amount.get(&-r.cents) else {
            continue;
        };
        let Some(di) = model::day_number(&r.date) else {
            continue;
        };
        for &j in others {
            let o = &rows[j];
            if o.account == r.account {
                continue;
            }
            let Some(dj) = model::day_number(&o.date) else {
                continue;
            };
            let gap = (dj - di).abs();
            if gap <= TRANSFER_WINDOW_DAYS {
                let unnamed = u8::from(!r.names(o)) + u8::from(!o.names(r));
                candidates.push((unnamed, gap, i, j));
            }
        }
    }
    candidates.sort();
    let mut used = vec![false; rows.len()];
    let mut out = Vec::new();
    for (_, _, i, j) in candidates {
        if !used[i] && !used[j] {
            used[i] = true;
            used[j] = true;
            out.push((rows[i].id, rows[j].id));
        }
    }
    out
}

/// Shows banks under the names in profiles.toml. Puts the names from the files back first,
/// so changing or removing a rule takes effect.
fn apply_institution_names(conn: &Connection, profiles: &Profiles) -> Result<(), String> {
    conn.execute_batch(
        "UPDATE accounts SET institution =
             (SELECT original FROM institution_names WHERE account_id = accounts.id)
         WHERE id IN (SELECT account_id FROM institution_names);
         DELETE FROM institution_names;",
    )
    .map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String)> = {
        let mut st = conn
            .prepare("SELECT id, institution FROM accounts")
            .map_err(|e| e.to_string())?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    for (id, original) in rows {
        let Some(name) = profiles.institution_name(&original) else {
            continue;
        };
        conn.execute(
            "INSERT INTO institution_names (account_id, original) VALUES (?1, ?2)",
            params![id, original],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE accounts SET institution = ?1 WHERE id = ?2",
            params![name, id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Refills `account_names`. Runs after the banks are renamed, since rules use shown names.
fn apply_account_names(conn: &Connection, profiles: &Profiles) -> Result<(), String> {
    conn.execute("DELETE FROM account_names", [])
        .map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String, String)> = {
        let mut st = conn
            .prepare("SELECT id, institution, last4 FROM accounts")
            .map_err(|e| e.to_string())?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    for (id, institution, last4) in rows {
        if let Some(name) = profiles.account_name(&institution, &last4) {
            conn.execute(
                "INSERT INTO account_names (account_id, name) VALUES (?1, ?2)",
                params![id, name],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

struct DbRef<'a> {
    conn: &'a Connection,
}

type AccountImport = (usize, usize, Vec<i64>, Option<(String, String, String)>);

impl DbRef<'_> {
    fn account_id(&self, k: &AccountKey) -> Result<i64, String> {
        Db::account_id_on(self.conn, k)
    }

    fn import_account(
        &self,
        file_id: i64,
        format: Format,
        acct: &ParsedAccount,
        profiles: &Profiles,
    ) -> Result<AccountImport, String> {
        let account_id = self.account_id(&acct.key)?;
        if acct.key.institution != "unknown" {
            // An earlier file may not have named the bank.
            self.conn
                .execute(
                    "UPDATE accounts SET institution = ?1 WHERE id = ?2 AND institution = 'unknown'",
                    params![acct.key.institution, account_id],
                )
                .map_err(|e| e.to_string())?;
        }
        let akey = account_key(&acct.key);
        let mut occurrences: HashMap<(String, i64, String), u32> = HashMap::new();
        // Some banks give two transactions one id (a travel charge and the credit for it).
        // Only a file that lists both shows that; the same id with another amount in a later
        // file is a pending charge that settled, and stays one row.
        let mut amounts: HashMap<&str, HashSet<i64>> = HashMap::new();
        for t in &acct.transactions {
            if let Some(f) = &t.fitid {
                amounts.entry(f.trim()).or_default().insert(t.amount_cents);
            }
        }
        let (mut new, mut had) = (0, 0);
        let mut ids = Vec::new();
        let mut ins = self
            .conn
            .prepare(
                "INSERT OR IGNORE INTO txns
                 (tid, account_id, date, amount_cents, payee, norm_payee, memo, category, fitid, file_id, line, format)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )
            .map_err(|e| e.to_string())?;
        for t in &acct.transactions {
            let norm = model::normalize_payee(&t.payee);
            let key = match &t.fitid {
                Some(f) if !f.trim().is_empty() => {
                    let f = f.trim();
                    let key = format!("o|{akey}|{f}");
                    // The first one stored keeps the plain id; the others add their amount.
                    let taken = amounts[f].len() > 1
                        && self
                            .conn
                            .query_row(
                                "SELECT amount_cents FROM txns WHERE tid = ?1",
                                [short_hash(&key)],
                                |r| r.get::<_, i64>(0),
                            )
                            .optional()
                            .map_err(|e| e.to_string())?
                            .is_some_and(|c| c != t.amount_cents);
                    if taken {
                        format!("{key}|{}", t.amount_cents)
                    } else {
                        key
                    }
                }
                _ => {
                    let n = occurrences
                        .entry((t.date.clone(), t.amount_cents, norm.clone()))
                        .or_insert(0);
                    *n += 1;
                    format!("c|{akey}|{}|{}|{}|{}", t.date, t.amount_cents, norm, n)
                }
            };
            let tid = short_hash(&key);
            let added = ins
                .execute(params![
                    tid,
                    account_id,
                    t.date,
                    t.amount_cents,
                    t.payee,
                    norm,
                    t.memo,
                    profiles.category_for(&t.payee),
                    t.fitid,
                    file_id,
                    t.line,
                    format.as_str()
                ])
                .map_err(|e| e.to_string())?;
            if added == 1 {
                new += 1;
                ids.push(self.conn.last_insert_rowid());
            } else {
                had += 1;
            }
        }
        if let Some(b) = &acct.balance {
            self.conn
                .execute(
                    "INSERT OR REPLACE INTO balances
                     (account_id, file_id, as_of, ledger_cents, available_cents)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        account_id,
                        file_id,
                        b.as_of,
                        b.ledger_cents,
                        b.available_cents
                    ],
                )
                .map_err(|e| e.to_string())?;
        }
        let first = acct.transactions.iter().map(|t| t.date.as_str()).min();
        let last = acct.transactions.iter().map(|t| t.date.as_str()).max();
        let start = acct.start.as_deref().or(first);
        let end = acct.end.as_deref().or(last);
        let mut label = None;
        if let (Some(s), Some(e)) = (start, end) {
            let (s, e) = if s <= e { (s, e) } else { (e, s) };
            self.conn
                .execute(
                    "INSERT INTO coverage (account_id, file_id, start, end) VALUES (?1, ?2, ?3, ?4)",
                    params![account_id, file_id, s, e],
                )
                .map_err(|e| e.to_string())?;
            // Label from the stored account, which may know the bank's name when this file
            // (a QBO, say) doesn't.
            let stored: String = self
                .conn
                .query_row(
                    "SELECT institution FROM accounts WHERE id = ?1",
                    [account_id],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            let key = AccountKey {
                institution: stored,
                ..acct.key.clone()
            };
            label = Some((account_label(&key), s.to_string(), e.to_string()));
        }
        Ok((new, had, ids, label))
    }

    /// Compares one new row with the rest of its account and records likely duplicates.
    fn flag_duplicates(&self, id: i64) -> Result<usize, String> {
        let (account_id, date, amount, norm, file_id, format): (i64, String, i64, String, i64, String) = self
            .conn
            .query_row(
                "SELECT account_id, date, amount_cents, norm_payee, file_id, format FROM txns WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .map_err(|e| e.to_string())?;
        let lo = shift_date(&date, -DUP_WINDOW_DAYS);
        let hi = shift_date(&date, DUP_WINDOW_DAYS);
        let mut st = self
            .conn
            .prepare(
                "SELECT id, date, norm_payee, file_id, format FROM txns
                 WHERE account_id = ?1 AND amount_cents = ?2 AND id <> ?3 AND date BETWEEN ?4 AND ?5",
            )
            .map_err(|e| e.to_string())?;
        let others: Vec<(i64, String, String, i64, String)> = st
            .query_map(params![account_id, amount, id, lo, hi], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut flagged = 0;
        for (oid, odate, onorm, ofile, oformat) in others {
            let reason = if ofile == file_id {
                // Two rows in one file are only suspicious when they look identical:
                // a possible double charge by the merchant.
                if odate != date || onorm != norm {
                    continue;
                }
                "same_file"
            } else if !similar_payee(&norm, &onorm) {
                continue;
            } else if oformat != format {
                "cross_format"
            } else {
                "id_changed"
            };
            let (a, b) = (oid.min(id), oid.max(id));
            flagged += self
                .conn
                .execute(
                    "INSERT OR IGNORE INTO dup_candidates (a, b, reason) VALUES (?1, ?2, ?3)",
                    params![a, b, reason],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(flagged)
    }
}

impl Db {
    fn account_id_on(conn: &Connection, k: &AccountKey) -> Result<i64, String> {
        let akey = account_key(k);
        if let Some(id) = conn
            .query_row("SELECT id FROM accounts WHERE akey = ?1", [&akey], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?
        {
            return Ok(id);
        }
        conn.execute(
            "INSERT INTO accounts (akey, institution, acct_type, last4) VALUES (?1, ?2, ?3, ?4)",
            params![akey, k.institution, k.acct_type, k.last4()],
        )
        .map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid())
    }
}

pub fn account_label(k: &AccountKey) -> String {
    let kind = match type_family(&k.acct_type) {
        "card" => "Card".to_string(),
        _ => {
            let mut t = k.acct_type.clone();
            if let Some(f) = t.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            t
        }
    };
    format!("{kind} {} ({})", k.last4(), k.institution)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ParsedTxn;

    fn txn(fitid: Option<&str>, date: &str, cents: i64, payee: &str, line: u32) -> ParsedTxn {
        ParsedTxn {
            fitid: fitid.map(String::from),
            date: date.into(),
            amount_cents: cents,
            payee: payee.into(),
            memo: None,
            line,
        }
    }

    fn file(format: Format, acct_id: &str, acct_type: &str, txns: Vec<ParsedTxn>) -> ParsedFile {
        ParsedFile {
            format,
            accounts: vec![ParsedAccount {
                key: AccountKey {
                    institution: "Example Bank".into(),
                    fid: None,
                    acct_type: acct_type.into(),
                    acct_id: acct_id.into(),
                },
                start: None,
                end: None,
                balance: None,
                transactions: txns,
            }],
        }
    }

    fn add(db: &mut Db, sha: &str, f: &ParsedFile) -> ImportStats {
        let id = db
            .add_file(
                sha,
                "x",
                None,
                f.format.as_str(),
                "parsed",
                None,
                "2026-12-24T00:00:00Z",
            )
            .unwrap();
        db.import(id, f, &Profiles::default()).unwrap()
    }

    fn candidates(db: &Db) -> Vec<String> {
        let mut st = db
            .conn
            .prepare("SELECT reason FROM dup_candidates ORDER BY a, b")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn overlapping_ofx_merges_on_fitid() {
        let mut db = Db::open_in_memory();
        let a = file(
            Format::Ofx,
            "000123456789",
            "checking",
            vec![
                txn(Some("A1"), "2026-11-01", -500, "KROGER #512", 10),
                txn(Some("A2"), "2026-11-03", -1200, "SHELL OIL 1234567", 20),
            ],
        );
        let b = file(
            Format::Ofx,
            "000123456789",
            "checking",
            vec![
                txn(Some("A2"), "2026-11-03", -1200, "SHELL OIL 1234567", 10),
                txn(Some("A3"), "2026-11-05", 250000, "PAYROLL", 20),
            ],
        );
        let s1 = add(&mut db, "f1", &a);
        let s2 = add(&mut db, "f2", &b);
        assert_eq!((s1.new, s1.already_had), (2, 0));
        assert_eq!((s2.new, s2.already_had, s2.flagged), (1, 1, 0));
    }

    #[test]
    fn one_id_for_two_transactions_keeps_both() {
        let mut db = Db::open_in_memory();
        let credit = || txn(Some("A1"), "2026-11-25", 10000, "HOTEL CREDIT", 10);
        let charge = || txn(Some("A1"), "2026-11-25", -10499, "TRAVEL", 20);
        let of = |v| file(Format::Ofx, "000123456789", "credit_card", v);
        let first = db_tid(&mut db, "f1", &of(vec![credit(), charge()]), 10000);
        // A later download, the other way round, adds nothing and moves no ids.
        let s = add(&mut db, "f2", &of(vec![charge(), credit()]));
        assert_eq!((s.new, s.already_had, s.flagged), (0, 2, 0));
        // Neither does one that lists the same row twice.
        let s = add(&mut db, "f3", &of(vec![charge(), charge(), credit()]));
        assert_eq!((s.new, s.already_had), (0, 3));
        let tids: Vec<(String, i64)> = {
            let mut st = db
                .conn
                .prepare("SELECT tid, amount_cents FROM txns ORDER BY id")
                .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(tids.len(), 2);
        assert_eq!(tids[0], (first, 10000));
        assert_eq!(tids[1].1, -10499);

        // A pending charge that settles for more is still one transaction.
        let tip = |c| of(vec![txn(Some("B1"), "2026-11-26", c, "CAFE", 10)]);
        assert_eq!(add(&mut db, "f4", &tip(-2000)).new, 1);
        assert_eq!(add(&mut db, "f5", &tip(-2400)).new, 0);
    }

    /// Imports a file with two new rows; returns the id of the one with this amount.
    fn db_tid(db: &mut Db, sha: &str, f: &ParsedFile, cents: i64) -> String {
        assert_eq!(add(db, sha, f).new, 2);
        db.conn
            .query_row(
                "SELECT tid FROM txns WHERE amount_cents = ?1",
                [cents],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn transfers_follow_the_account_they_name() {
        // Savings to reserve to checking, then the bill: one amount, five rows.
        let row = |id, account: i64, date: &str, cents, payee: &str| TransferRow {
            id,
            account,
            date: date.into(),
            cents,
            payee: payee.into(),
            last4: format!("000{account}"),
        };
        let rows = [
            row(1, 2, "2026-02-07", -900, "To Share 0003 tax"),
            row(2, 1, "2026-02-07", 900, "From Share 0003"),
            row(3, 3, "2026-02-07", -900, "To Share 0001"),
            row(4, 3, "2026-02-07", 900, "Transfer from Half"),
            row(5, 1, "2026-02-09", -900, "Payment to County"),
        ];
        let mut got = pair_transfers(&rows);
        got.sort();
        assert_eq!(got, [(1, 4), (3, 2)], "the bill is not a transfer");
    }

    #[test]
    fn overlapping_csv_keeps_two_real_coffees() {
        let mut db = Db::open_in_memory();
        let rows = || {
            vec![
                txn(None, "2026-11-02", -450, "SQ *COFFEE", 2),
                txn(None, "2026-11-02", -450, "SQ *COFFEE", 3),
            ]
        };
        let s1 = add(
            &mut db,
            "f1",
            &file(Format::Csv, "000123456789", "checking", rows()),
        );
        let s2 = add(
            &mut db,
            "f2",
            &file(Format::Csv, "000123456789", "checking", rows()),
        );
        assert_eq!(s1.new, 2);
        // Flagged as a possible double charge, for a human to confirm.
        assert_eq!(s1.flagged, 1);
        assert_eq!((s2.new, s2.already_had), (0, 2));
        assert_eq!(candidates(&db), vec!["same_file"]);
    }

    #[test]
    fn keep_rule_settles_real_pairs_only() {
        let mut db = Db::open_in_memory();
        let row = |id: &str, date: &str, cents: i64, line: u32| {
            let mut t = txn(Some(id), date, cents, "Plan Contribution", line);
            t.memo = Some(format!("PLANCO TYPE DEBIT Trace {line}"));
            t
        };
        let ofx = |rows| file(Format::Ofx, "000123456789", "checking", rows);
        add(
            &mut db,
            "f1",
            &ofx(vec![
                row("A1", "2026-12-07", -12500, 1),
                row("A2", "2026-12-07", -12500, 2),
                row("B1", "2026-12-10", -9900, 3),
                row("B2", "2026-12-10", -9900, 4),
            ]),
        );
        // The same payment again under a new bank id: a real duplicate.
        add(
            &mut db,
            "f2",
            &ofx(vec![row("Z9", "2026-12-07", -12500, 1)]),
        );

        let rules: Decisions = toml::from_str(
            "[[always_keep]]\ncontains = \"planco\"\namount = \"125.00\"\nnote = \"two plans\"\n",
        )
        .unwrap();
        let waiting = |db: &Db| -> Vec<(String, i64)> {
            let mut st = db
                .conn
                .prepare(
                    "SELECT d.reason, t.amount_cents FROM dup_candidates d JOIN txns t ON t.id = d.a
                     WHERE d.verdict IS NULL ORDER BY d.reason, t.amount_cents",
                )
                .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(waiting(&db).len(), 4);
        db.refresh(&Profiles::default(), &rules).unwrap();
        // Only the same-day $125 pair is settled; the other amount and the new id still wait.
        assert_eq!(
            waiting(&db),
            vec![
                ("id_changed".to_string(), -12500),
                ("id_changed".to_string(), -12500),
                ("same_file".to_string(), -9900),
            ]
        );
        let hidden: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM txns WHERE dup_of IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hidden, 0);

        // A decision about one pair beats the rule.
        let ids: Vec<String> = db
            .conn
            .prepare("SELECT tid FROM txns WHERE fitid IN ('A1', 'A2') ORDER BY fitid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let mut both = rules;
        both.decision.push(Decision {
            a: public_tid(&ids[0]),
            b: public_tid(&ids[1]),
            verdict: "same".into(),
            note: None,
        });
        db.refresh(&Profiles::default(), &both).unwrap();
        let hidden: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM txns WHERE dup_of IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hidden, 1);
    }

    #[test]
    fn flags_cross_format_and_changed_ids() {
        let mut db = Db::open_in_memory();
        add(
            &mut db,
            "f1",
            &file(
                Format::Ofx,
                "000123456789",
                "credit_card",
                vec![txn(Some("P1"), "2026-11-10", -2599, "AMAZON MKTPL*AB12", 5)],
            ),
        );
        // Same account as CSV, a day later, slightly different payee text.
        let s = add(
            &mut db,
            "f2",
            &file(
                Format::Csv,
                "000123456789",
                "credit_card",
                vec![txn(None, "2026-11-11", -2599, "AMAZON MKTPL", 2)],
            ),
        );
        assert_eq!(s.flagged, 1);
        // Pending then posted: new FITID.
        let s = add(
            &mut db,
            "f3",
            &file(
                Format::Ofx,
                "000123456789",
                "credit_card",
                vec![txn(Some("P9"), "2026-11-12", -2599, "AMAZON MKTPL*AB12", 5)],
            ),
        );
        assert_eq!(s.flagged, 2);
        let mut c = candidates(&db);
        c.sort();
        assert_eq!(c, vec!["cross_format", "cross_format", "id_changed"]);
    }

    #[test]
    fn unrelated_rows_are_not_flagged() {
        let mut db = Db::open_in_memory();
        add(
            &mut db,
            "f1",
            &file(
                Format::Ofx,
                "000123456789",
                "checking",
                vec![txn(Some("A1"), "2026-11-01", -500, "KROGER", 1)],
            ),
        );
        let s = add(
            &mut db,
            "f2",
            &file(
                Format::Ofx,
                "000123456789",
                "checking",
                vec![
                    txn(Some("B1"), "2026-11-02", -500, "SHELL OIL", 1),
                    txn(Some("B2"), "2026-11-09", -500, "KROGER", 2),
                ],
            ),
        );
        assert_eq!(s.flagged, 0);
    }

    #[test]
    fn decisions_hide_duplicates_and_transfers_pair() {
        let mut db = Db::open_in_memory();
        add(
            &mut db,
            "f1",
            &file(
                Format::Ofx,
                "000123456789",
                "checking",
                vec![
                    txn(Some("A1"), "2026-11-01", -50000, "ONLINE PMT CARD 9012", 1),
                    txn(Some("A2"), "2026-11-04", -999, "NETFLIX", 2),
                ],
            ),
        );
        add(
            &mut db,
            "f2",
            &file(
                Format::Ofx,
                "000111119012",
                "credit_card",
                vec![txn(Some("C1"), "2026-11-02", 50000, "PAYMENT THANK YOU", 1)],
            ),
        );
        add(
            &mut db,
            "f3",
            &file(
                Format::Ofx,
                "000123456789",
                "checking",
                vec![txn(Some("A9"), "2026-11-05", -999, "NETFLIX", 1)],
            ),
        );
        let tids: Vec<String> = {
            let mut st = db
                .conn
                .prepare("SELECT tid FROM txns WHERE payee = 'NETFLIX' ORDER BY id")
                .unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let decisions = Decisions {
            decision: vec![Decision {
                a: public_tid(&tids[0]),
                b: public_tid(&tids[1]),
                verdict: "same".into(),
                note: None,
            }],
            always_keep: Vec::new(),
        };
        let warnings = db.refresh(&Profiles::default(), &decisions).unwrap();
        assert!(warnings.is_empty());
        let hidden: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM txns WHERE dup_of IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hidden, 1);
        let transfers: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM txns WHERE transfer = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(transfers, 2);
        // Each side points at the other, and a second refresh doesn't pile up.
        db.refresh(&Profiles::default(), &decisions).unwrap();
        let linked: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM transfer_pairs p
                 JOIN transfer_pairs q ON q.txn_id = p.other_id AND q.other_id = p.txn_id
                 JOIN txns t ON t.id = p.txn_id JOIN txns o ON o.id = p.other_id
                 WHERE t.amount_cents = -o.amount_cents AND t.account_id <> o.account_id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(linked, 2);
        let verdict: String = db
            .conn
            .query_row("SELECT verdict FROM dup_candidates", [], |r| r.get(0))
            .unwrap();
        assert_eq!(verdict, "same");
    }

    #[test]
    fn helpers() {
        assert!(similar_payee("AMAZON MKTPL AB12", "AMAZON MKTPL"));
        assert!(!similar_payee("KROGER", "SHELL OIL"));
        assert_eq!(format_cents(-4217), "-42.17");
        assert_eq!(format_cents(5), "0.05");
        assert_eq!(shift_date("2026-03-01", -1), "2026-02-28");
        let k = |t: &str, id: &str, inst: &str| AccountKey {
            institution: inst.into(),
            fid: None,
            acct_type: t.into(),
            acct_id: id.into(),
        };
        assert_eq!(
            account_key(&k("checking", "000123456789", "A")),
            account_key(&k("savings", "000-123-456-789", "B"))
        );
        assert_ne!(
            account_key(&k("checking", "1234", "A")),
            account_key(&k("checking", "1234", "B"))
        );
        assert_eq!(
            account_label(&k("credit_card", "4111000011119012", "Bank")),
            "Card 9012 (Bank)"
        );
    }
}
