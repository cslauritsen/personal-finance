//! What was bought at a shop, item by item, from the shop's own order export.
//!
//! These rows are not bank transactions, so they get tables of their own and never go through
//! duplicate or transfer matching. `ledger` turns them into double-entry postings. A shop
//! needs a reader that turns its files into [`Parsed`], as `amazon` does; nothing else here
//! or in the ledger depends on which shop it is.

use rusqlite::{Connection, params};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS shop_items (
    id INTEGER PRIMARY KEY,
    shop TEXT NOT NULL,          -- Amazon
    source TEXT NOT NULL,        -- which of the shop's files
    order_id TEXT NOT NULL,
    date TEXT NOT NULL,          -- when the card is charged, as near as the file says
    product TEXT NOT NULL,
    department TEXT NOT NULL,    -- the shop's own category, '' if it gives none
    card TEXT NOT NULL,          -- last 4 of the card used, '' if not said
    gift_card INTEGER NOT NULL,  -- a gift card paid all of it, or part if there is a card
    amount_cents INTEGER NOT NULL,
    category TEXT NOT NULL DEFAULT '',
    in_ledger INTEGER NOT NULL DEFAULT 0,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS shop_items_order ON shop_items(shop, order_id);
CREATE TABLE IF NOT EXISTS shop_refunds (
    id INTEGER PRIMARY KEY,
    shop TEXT NOT NULL,
    order_id TEXT NOT NULL,
    date TEXT NOT NULL,
    amount_cents INTEGER NOT NULL,
    reason TEXT NOT NULL,
    product TEXT NOT NULL DEFAULT '',   -- the item it was matched to
    category TEXT NOT NULL DEFAULT '',
    in_ledger INTEGER NOT NULL DEFAULT 0,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS shop_refund_destinations (
    shop TEXT NOT NULL,
    order_id TEXT NOT NULL,
    date TEXT NOT NULL,
    gift_card INTEGER NOT NULL
);
"#;

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub order_id: String,
    pub date: String,
    pub product: String,
    pub department: String,
    /// Last 4 of the card used, or empty.
    pub card: String,
    /// A gift card paid all of it, or part if there is a card.
    pub gift_card: bool,
    pub cents: i64,
    pub line: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Refund {
    pub order_id: String,
    pub date: String,
    pub cents: i64,
    pub reason: String,
    pub line: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    /// The file's kind (each kind replaces only its own rows), and what was bought.
    Items(&'static str, Vec<Item>),
    /// Whole receipts. A file can be one person's, so it replaces only the receipts in it.
    Receipts(Vec<Item>),
    Refunds(Vec<Refund>),
    /// Order id, day, and whether the money went to a gift card.
    Destinations(Vec<(String, String, bool)>),
}

/// Stores one file. An export holds the full history, so it replaces what earlier ones of the
/// same kind said about the days it covers; receipts replace only themselves. Returns (rows, first day, last day).
pub fn import(
    conn: &mut Connection,
    file_id: i64,
    shop: &str,
    parsed: &Parsed,
) -> Result<(usize, String, String), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let err = |e: rusqlite::Error| e.to_string();
    let dates: Vec<&str> = match parsed {
        Parsed::Items(_, v) | Parsed::Receipts(v) => v.iter().map(|x| x.date.as_str()).collect(),
        Parsed::Refunds(v) => v.iter().map(|x| x.date.as_str()).collect(),
        Parsed::Destinations(v) => v.iter().map(|x| x.1.as_str()).collect(),
    };
    let first = dates.iter().min().copied().unwrap_or("").to_string();
    let last = dates.iter().max().copied().unwrap_or("").to_string();
    match parsed {
        Parsed::Items(..) | Parsed::Receipts(_) => {
            let (source, v) = match parsed {
                Parsed::Items(source, v) => {
                    tx.execute(
                        "DELETE FROM shop_items WHERE shop = ?1 AND source = ?2 AND date BETWEEN ?3 AND ?4",
                        params![shop, source, first, last],
                    )
                    .map_err(err)?;
                    (*source, v)
                }
                Parsed::Receipts(v) => {
                    for x in v {
                        tx.execute(
                            "DELETE FROM shop_items WHERE shop = ?1 AND order_id = ?2",
                            params![shop, x.order_id],
                        )
                        .map_err(err)?;
                    }
                    ("receipts", v)
                }
                _ => unreachable!(),
            };
            for x in v {
                tx.execute(
                    "INSERT INTO shop_items (shop, source, order_id, date, product, department, card, gift_card, amount_cents, file_id, line)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![shop, source, x.order_id, x.date, x.product, x.department, x.card, x.gift_card, x.cents, file_id, x.line],
                )
                .map_err(err)?;
            }
        }
        Parsed::Refunds(v) => {
            tx.execute(
                "DELETE FROM shop_refunds WHERE shop = ?1 AND date BETWEEN ?2 AND ?3",
                params![shop, first, last],
            )
            .map_err(err)?;
            for x in v {
                tx.execute(
                    "INSERT INTO shop_refunds (shop, order_id, date, amount_cents, reason, file_id, line)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![shop, x.order_id, x.date, x.cents, x.reason, file_id, x.line],
                )
                .map_err(err)?;
            }
        }
        Parsed::Destinations(v) => {
            tx.execute(
                "DELETE FROM shop_refund_destinations WHERE shop = ?1 AND date BETWEEN ?2 AND ?3",
                params![shop, first, last],
            )
            .map_err(err)?;
            for (order, date, gift) in v {
                tx.execute(
                    "INSERT INTO shop_refund_destinations VALUES (?1, ?2, ?3, ?4)",
                    params![shop, order, date, gift],
                )
                .map_err(err)?;
            }
        }
    }
    tx.commit().map_err(err)?;
    Ok((dates.len(), first, last))
}
