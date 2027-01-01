//! Double-entry ledger, worked out from the transactions and shop items.
//!
//! Every entry's postings add up to zero. Positive is a debit: more in an asset, less owed on
//! a liability, more spent. So a bank row's posting to its own account is its amount as
//! downloaded, and the other side is the same amount with the sign flipped.
//!
//! - A card charge from a shop goes to its clearing account (`Amazon clearing`), and each shipment moves
//!   its cost from there to the categories of its items. What is left there is unexplained.
//! - Where a shop gives whole receipts (Costco), each is matched to its own charge, which is then
//!   split by item. A charge without a receipt keeps its category, and a receipt without a
//!   charge isn't counted.
//! - Purchases from before an account's file begins count as spending, against equity.
//! - Part of an order can be paid from a gift card balance; see `gift_shares`.
//! - A transfer between own accounts is one entry with no category.
//! - Each account opens with the balance the bank reported, less the rows up to that day.
//!
//! Nothing here is input: `rebuild` runs after every import and settings change.

use crate::db::shift_date;
use crate::model::day_number;
use crate::profiles::{Profiles, ShopRules};
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, HashMap, HashSet};

const OPENING: &str = "Opening balances";
const UNCATEGORIZED: &str = "Uncategorized";
/// Holds a shop's card charges until its items explain them.
pub fn clearing(shop: &str) -> String {
    format!("{shop} clearing")
}
fn gift_card(shop: &str) -> String {
    format!("{shop} gift card balance")
}
/// The other side of purchases no uploaded account can show: from before its file begins, or
/// on a card that isn't here. Like an opening balance, it keeps the real accounts right.
fn paid_elsewhere(shop: &str) -> String {
    format!("{shop}, paid outside uploaded accounts")
}
/// Category of a bank row whose cost is counted through the items instead.
pub fn charges_category(shop: &str) -> String {
    format!("{shop} charges")
}
/// Charges newer than the shop's last order export.
fn not_itemized(shop: &str) -> String {
    format!("{shop}, not itemized yet")
}

/// Orders can ship and be charged a day apart.
const CHARGE_LAG_DAYS: i64 = 1;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS postings (
    id INTEGER PRIMARY KEY,
    entry INTEGER NOT NULL,
    date TEXT NOT NULL,
    account TEXT NOT NULL,       -- an account of yours, or a category
    kind TEXT NOT NULL,          -- asset, liability, equity, clearing, income, expense
    amount_cents INTEGER NOT NULL,   -- positive is a debit
    money_in INTEGER NOT NULL DEFAULT 0,  -- a posting to an income account
    txn_id INTEGER,
    item_id INTEGER,
    refund_id INTEGER
);
CREATE INDEX IF NOT EXISTS postings_date ON postings(date);
CREATE INDEX IF NOT EXISTS postings_entry ON postings(entry);
"#;

struct Row {
    id: i64,
    account: i64,
    date: String,
    cents: i64,
    payee: String,
    category: String,
    other: Option<i64>,
}

struct Item {
    id: i64,
    order: String,
    date: String,
    product: String,
    card: String,
    gift_card: bool,
    cents: i64,
    category: String,
    source: String,
}

/// One shop's items, and which days and accounts they can be checked against.
struct Shop<'a> {
    rules: &'a ShopRules,
    items: Vec<Item>,
    /// The last day the export explains charges for; `None` without items.
    end: Option<String>,
    /// Per account (last 4), the first day its file can show this shop's charges.
    first: HashMap<String, String>,
}

impl Shop<'_> {
    fn covers(&self, d: &str) -> bool {
        self.end.as_ref().is_some_and(|b| d <= b.as_str())
    }

    /// Whether a purchase on that day should show up as a charge on that account; on any
    /// account, if the shop doesn't name the card.
    fn charged(&self, last4: &str, d: &str) -> bool {
        let first = if last4.is_empty() {
            self.first.values().min()
        } else {
            self.first.get(last4)
        };
        first.is_some_and(|a| d >= a.as_str())
    }
}

struct Writer<'a> {
    st: rusqlite::Statement<'a>,
    entry: i64,
}

#[derive(Default, Clone, Copy)]
struct Source {
    txn: Option<i64>,
    item: Option<i64>,
    refund: Option<i64>,
    money_in: bool,
}

impl Writer<'_> {
    fn post(
        &mut self,
        date: &str,
        account: &str,
        kind: &str,
        cents: i64,
        s: Source,
    ) -> Result<(), String> {
        self.st
            .execute(params![
                self.entry, date, account, kind, cents, s.money_in, s.txn, s.item, s.refund
            ])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn all<T>(
    c: &Connection,
    sql: &str,
    f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, String> {
    let mut st = c.prepare(sql).map_err(|e| e.to_string())?;
    st.query_map([], f)
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

/// Which items of the order a refund is for: the one with that price, else two that add up
/// to it, else the cheapest that costs more (a fee was kept), else the dearest.
fn refunded(items: &[&Item], cents: i64) -> Vec<(usize, i64)> {
    if let Some(i) = items.iter().position(|x| x.cents == cents) {
        return vec![(i, cents)];
    }
    for i in 0..items.len() {
        for j in i + 1..items.len() {
            if items[i].cents + items[j].cents == cents {
                return vec![(i, items[i].cents), (j, items[j].cents)];
            }
        }
    }
    let above = (0..items.len())
        .filter(|&i| items[i].cents > cents)
        .min_by_key(|&i| items[i].cents);
    above
        .or_else(|| (0..items.len()).max_by_key(|&i| items[i].cents))
        .map(|i| vec![(i, cents)])
        .unwrap_or_default()
}

/// A shipment or a card charge, for working out gift card shares.
struct Amount {
    day: i64,
    cents: i64,
    /// Last 4 of the account; empty when the shop doesn't say.
    card: String,
    /// Paid by gift card and card together.
    mixed: bool,
}

/// How much of each shipment a gift card paid. The shop says that a gift card was used but
/// not for how much, so it is what the card charge falls short. Shipments charged in full are
/// matched first, alone and then in twos (some are joined); whatever part-gift-card
/// shipments are left take a smaller charge, or none if the gift card paid it all.
fn gift_shares(ships: &[Amount], charges: &[Amount]) -> Vec<i64> {
    let mut free = vec![true; charges.len()];
    let mut open = vec![true; ships.len()];
    let find = |free: &[bool], card: &str, day: i64, days: (i64, i64), ok: &dyn Fn(i64) -> bool| {
        (0..charges.len())
            .filter(|&i| {
                let c = &charges[i];
                free[i]
                    && ok(c.cents)
                    && (card.is_empty() || c.card == card)
                    && (days.0..=days.1).contains(&(c.day - day))
            })
            .min_by_key(|&i| ((charges[i].day - day).abs(), -charges[i].cents))
    };
    for (i, s) in ships.iter().enumerate() {
        if let Some(c) = find(&free, &s.card, s.day, (-3, 8), &|c| c == s.cents) {
            free[c] = false;
            open[i] = false;
        }
    }
    for i in 0..ships.len() {
        for j in i + 1..ships.len() {
            let (a, b) = (&ships[i], &ships[j]);
            if !open[i] || !open[j] || a.card != b.card || (a.day - b.day).abs() > 3 {
                continue;
            }
            let sum = a.cents + b.cents;
            if let Some(c) = find(&free, &a.card, a.day.max(b.day), (-3, 3), &|c| c == sum) {
                free[c] = false;
                open[i] = false;
                open[j] = false;
            }
        }
    }
    let mut out = vec![0; ships.len()];
    for (i, s) in ships.iter().enumerate() {
        if open[i] && s.mixed {
            let c = find(&free, &s.card, s.day, (-1, 3), &|c| c < s.cents);
            if let Some(c) = c {
                free[c] = false;
            }
            out[i] = s.cents - c.map_or(0, |c| charges[c].cents);
        }
    }
    out
}

/// How long after the receipt's date the bank may date its charge.
const RECEIPT_LAG_DAYS: i64 = 7;

/// Receipts by the bank row that paid for them: the same amount within a few days, from the
/// card on the receipt if there is a choice, then the closest date.
fn match_receipts(
    items: Vec<Item>,
    rules: &ShopRules,
    rows: &[Row],
    last4: impl Fn(&Row) -> String,
) -> HashMap<i64, Vec<Item>> {
    let mut receipts: BTreeMap<(String, String), Vec<Item>> = BTreeMap::new();
    for x in items {
        receipts
            .entry((x.date.clone(), x.order.clone()))
            .or_default()
            .push(x);
    }
    let mut out: HashMap<i64, Vec<Item>> = HashMap::new();
    for ((date, _), split) in receipts {
        let card = &split[0].card;
        if rules.not_mine.iter().any(|n| n.trim() == card) {
            continue;
        }
        let card = rules.cards.get(card).unwrap_or(card);
        let total: i64 = split.iter().map(|x| x.cents).sum();
        let day = day_number(&date).unwrap_or(0);
        let hit = rows
            .iter()
            .filter(|r| {
                total != 0
                    && r.cents == -total
                    && r.other.is_none()
                    && !out.contains_key(&r.id)
                    && rules.is_charge(&r.payee)
            })
            .map(|r| (r, day_number(&r.date).unwrap_or(0) - day))
            .filter(|(_, gap)| (-1..=RECEIPT_LAG_DAYS).contains(gap))
            .min_by_key(|(r, gap)| (last4(r) != card.trim(), gap.abs(), r.id));
        if let Some((r, _)) = hit {
            out.insert(r.id, split);
        }
    }
    out
}

/// Rewrites `postings`, the items' categories, and the category of Amazon charges.
pub fn rebuild(c: &Connection, profiles: &Profiles) -> Result<(), String> {
    let err = |e: rusqlite::Error| e.to_string();
    c.execute("DELETE FROM postings", []).map_err(err)?;

    // Own accounts: name and kind.
    let accounts: HashMap<i64, (String, &'static str, String)> = all(
        c,
        "SELECT a.id, a.institution, a.acct_type, a.last4, n.name
         FROM accounts a LEFT JOIN account_names n ON n.account_id = a.id",
        |r| {
            let (ty, last4): (String, String) = (r.get(2)?, r.get(3)?);
            let name = match r.get::<_, Option<String>>(4)? {
                Some(n) => format!("{n} ({last4})"),
                None => crate::db::account_label(&crate::model::AccountKey {
                    institution: r.get(1)?,
                    fid: None,
                    acct_type: ty.clone(),
                    acct_id: last4.clone(),
                }),
            };
            let kind = match ty.to_lowercase().as_str() {
                "checking" | "savings" | "moneymrkt" | "cd" => "asset",
                _ => "liability",
            };
            Ok((r.get(0)?, (name, kind, last4)))
        },
    )?
    .into_iter()
    .collect();

    let rows: Vec<Row> = all(
        c,
        "SELECT t.id, t.account_id, t.date, t.amount_cents, t.payee, t.category, p.other_id
         FROM txns t LEFT JOIN transfer_pairs p ON p.txn_id = t.id
         WHERE t.dup_of IS NULL ORDER BY t.date, t.id",
        |r| {
            Ok(Row {
                id: r.get(0)?,
                account: r.get(1)?,
                date: r.get(2)?,
                cents: r.get(3)?,
                payee: r.get(4)?,
                category: r.get(5)?,
                other: r.get(6)?,
            })
        },
    )?;

    let is_charge = |r: &Row, rules: &ShopRules| r.other.is_none() && rules.is_charge(&r.payee);
    let rules = profiles.shops();
    let mut paid: HashMap<i64, (&str, Vec<Item>)> = HashMap::new();
    for rules in rules.iter().filter(|r| r.by_receipt()) {
        let items = load_items(c, rules)?;
        for x in &items {
            c.execute(
                "UPDATE shop_items SET category = ?1, in_ledger = 0 WHERE id = ?2",
                params![x.category, x.id],
            )
            .map_err(err)?;
        }
        let found = match_receipts(items, rules, &rows, |r| accounts[&r.account].2.clone());
        paid.extend(
            found
                .into_iter()
                .map(|(id, v)| (id, (rules.name.as_str(), v))),
        );
    }
    let shops: Vec<Shop> = rules
        .iter()
        .filter(|r| !r.by_receipt())
        .map(|rules| {
            let items = load_items(c, rules)?;
            let last = items.iter().map(|x| x.date.as_str()).max();
            let mut first: HashMap<String, String> = HashMap::new();
            // Rows are in date order, so the first one seen is the earliest.
            for r in rows.iter().filter(|r| r.cents < 0 && is_charge(r, rules)) {
                first
                    .entry(accounts[&r.account].2.clone())
                    .or_insert_with(|| shift_date(&r.date, -CHARGE_LAG_DAYS));
            }
            Ok(Shop {
                rules,
                end: last.map(|d| shift_date(d, CHARGE_LAG_DAYS)),
                items,
                first,
            })
        })
        .collect::<Result<_, String>>()?;

    let mut set_txn = c
        .prepare("UPDATE txns SET category = ?1 WHERE id = ?2")
        .map_err(err)?;
    let mut w = Writer {
        st: c
            .prepare(
                "INSERT INTO postings (entry, date, account, kind, amount_cents, money_in, txn_id, item_id, refund_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(err)?,
        entry: 0,
    };

    // Opening balances.
    let balances: Vec<(i64, String, i64)> = all(
        c,
        "SELECT account_id, as_of, ledger_cents FROM balances ORDER BY as_of, file_id",
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let latest: BTreeMap<i64, (String, i64)> =
        balances.into_iter().map(|(a, d, b)| (a, (d, b))).collect();
    for (id, (as_of, ledger)) in &latest {
        let mine = || rows.iter().filter(|r| r.account == *id);
        let opening = ledger
            - mine()
                .filter(|r| r.date <= *as_of)
                .map(|r| r.cents)
                .sum::<i64>();
        if opening != 0 {
            let first = mine().map(|r| r.date.as_str()).min().unwrap_or(as_of);
            let date = shift_date(first, -1);
            let (name, kind, _) = &accounts[id];
            w.entry += 1;
            w.post(&date, name, kind, opening, Source::default())?;
            w.post(&date, OPENING, "equity", -opening, Source::default())?;
        }
    }

    // A category is income when more comes in than goes out.
    let mut net: HashMap<&str, i64> = HashMap::new();
    for r in rows.iter().filter(|r| r.other.is_none()) {
        *net.entry(&r.category).or_default() += r.cents;
    }

    for r in &rows {
        // A pair is written once, from the side money left, on the earlier day.
        let (name, kind, _) = &accounts[&r.account];
        let src = Source {
            txn: Some(r.id),
            ..Source::default()
        };
        if let Some(o) = r.other {
            if r.cents < 0
                && let Some(o) = rows.iter().find(|x| x.id == o)
            {
                let date = (&r.date).min(&o.date).clone();
                let (to, to_kind, _) = &accounts[&o.account];
                w.entry += 1;
                w.post(&date, name, kind, r.cents, src)?;
                let src = Source {
                    txn: Some(o.id),
                    ..src
                };
                w.post(&date, to, to_kind, o.cents, src)?;
            }
            continue;
        }
        w.entry += 1;
        w.post(&r.date, name, kind, r.cents, src)?;
        if let Some((shop, split)) = paid.get(&r.id) {
            set_txn
                .execute(params![charges_category(shop), r.id])
                .map_err(err)?;
            for x in split {
                c.execute("UPDATE shop_items SET in_ledger = 1 WHERE id = ?1", [x.id])
                    .map_err(err)?;
                let src = Source {
                    item: Some(x.id),
                    ..Source::default()
                };
                w.post(&r.date, &x.category, "expense", x.cents, src)?;
            }
            continue;
        }
        let shop = shops.iter().find(|s| is_charge(r, s.rules));
        let mut category = r.category.clone();
        if let Some(s) = shop {
            let name = &s.rules.name;
            if s.covers(&r.date) {
                set_txn
                    .execute(params![charges_category(name), r.id])
                    .map_err(err)?;
                w.post(&r.date, &clearing(name), "clearing", -r.cents, src)?;
                continue;
            }
            if category == UNCATEGORIZED && s.end.is_some() {
                category = not_itemized(name);
                set_txn.execute(params![category, r.id]).map_err(err)?;
            }
        }
        let category = category.as_str();
        if profiles.is_transfer_category(category) {
            let other_side = format!("{category} (other side not uploaded)");
            w.post(&r.date, &other_side, "clearing", -r.cents, src)?;
            continue;
        }
        let income = if category == UNCATEGORIZED {
            r.cents > 0
        } else {
            net.get(category).is_some_and(|n| *n > 0)
        };
        // A refund lowers spending rather than adding to income, and the reverse.
        let src = Source {
            money_in: income,
            ..src
        };
        let kind = if income { "income" } else { "expense" };
        w.post(&r.date, category, kind, -r.cents, src)?;
    }

    for shop in &shops {
        post_shop(c, &mut w, shop, &rows, &accounts)?;
    }
    Ok(())
}

/// A shop's items with their categories, less those listed in two of its files.
fn load_items(c: &Connection, rules: &ShopRules) -> Result<Vec<Item>, String> {
    let mut st = c
        .prepare(
            "SELECT id, order_id, date, product, card, gift_card, amount_cents, department, source
             FROM shop_items WHERE shop = ?1 ORDER BY date, id",
        )
        .map_err(|e| e.to_string())?;
    let mut items: Vec<Item> = st
        .query_map([&rules.name], |r| {
            let product: String = r.get(3)?;
            let department: String = r.get(7)?;
            Ok(Item {
                id: r.get(0)?,
                order: r.get(1)?,
                date: r.get(2)?,
                category: rules.category_for(&product, &department),
                product,
                card: r.get(4)?,
                gift_card: r.get(5)?,
                cents: r.get(6)?,
                source: r.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    // AppleCare and the like are in both Amazon's order and digital files, under different
    // order numbers. The row that names a card is the one to keep.
    let paid: HashSet<(String, i64, String, String)> = items
        .iter()
        .filter(|x| !x.card.is_empty() && x.cents != 0)
        .flat_map(|x| {
            (-2..=2).map(|d| {
                let day = shift_date(&x.date, d);
                (x.product.clone(), x.cents, day, x.source.clone())
            })
        })
        .collect();
    let sources: HashSet<String> = items.iter().map(|x| x.source.clone()).collect();
    let mut twice = Vec::new();
    items.retain(|x| {
        let dup = x.card.is_empty()
            && !x.gift_card
            && sources.iter().any(|s| {
                *s != x.source
                    && paid.contains(&(x.product.clone(), x.cents, x.date.clone(), s.clone()))
            });
        if dup {
            twice.push(x.id);
        }
        !dup
    });
    for id in twice {
        c.execute("DELETE FROM shop_items WHERE id = ?1", [id])
            .map_err(|e| e.to_string())?;
    }
    Ok(items)
}

type Accounts = HashMap<i64, (String, &'static str, String)>;

/// Writes one shop's shipments and refunds.
fn post_shop(
    c: &Connection,
    w: &mut Writer<'_>,
    shop: &Shop<'_>,
    rows: &[Row],
    accounts: &Accounts,
) -> Result<(), String> {
    let err = |e: rusqlite::Error| e.to_string();
    let (rules, items) = (shop.rules, &shop.items);
    let (clearing, gift_account) = (clearing(&rules.name), gift_card(&rules.name));

    // Shipments: one entry each, split by item.
    // The last 4 its bank file has.
    let bank_card = |card: &str| rules.cards.get(card).map_or(card, |s| s.trim()).to_string();
    let not_mine = |card: &str| rules.not_mine.iter().any(|n| n.trim() == card);
    let paid_from = |card: &str, gift: bool, date: &str| -> (String, &'static str) {
        if !shop.charged(&bank_card(card), date) {
            (paid_elsewhere(&rules.name), "equity")
        } else if card.is_empty() && gift {
            (gift_account.clone(), "asset")
        } else {
            (clearing.clone(), "clearing")
        }
    };
    let mut set_item = c
        .prepare("UPDATE shop_items SET category = ?1, in_ledger = ?2 WHERE id = ?3")
        .map_err(err)?;
    let mut shipments: BTreeMap<(&str, &str), Vec<&Item>> = BTreeMap::new();
    let mut orders: HashMap<&str, Vec<&Item>> = HashMap::new();
    for x in items {
        let counts = !not_mine(&x.card);
        set_item
            .execute(params![x.category, counts, x.id])
            .map_err(err)?;
        orders.entry(&x.order).or_default().push(x);
        if counts && x.cents != 0 {
            shipments.entry((&x.date, &x.order)).or_default().push(x);
        }
    }
    let ships: Vec<Amount> = shipments
        .iter()
        .map(|((date, _), split)| Amount {
            day: day_number(date).unwrap_or(0),
            cents: split.iter().map(|x| x.cents).sum(),
            card: bank_card(&split[0].card),
            mixed: split[0].gift_card && !split[0].card.is_empty(),
        })
        .collect();
    let charges: Vec<Amount> = rows
        .iter()
        .filter(|r| {
            r.cents < 0 && r.other.is_none() && rules.is_charge(&r.payee) && shop.covers(&r.date)
        })
        .map(|r| Amount {
            day: day_number(&r.date).unwrap_or(0),
            cents: -r.cents,
            card: accounts[&r.account].2.clone(),
            mixed: false,
        })
        .collect();
    let gifts = gift_shares(&ships, &charges);
    for (((date, _), split), (ship, gift)) in shipments.iter().zip(ships.iter().zip(gifts)) {
        let (from, kind) = paid_from(&split[0].card, split[0].gift_card, date);
        // Only a card whose charges are here can show the shortfall.
        let gift = if kind == "clearing" { gift } else { 0 };
        w.entry += 1;
        if gift != 0 {
            w.post(date, &gift_account, "asset", -gift, Source::default())?;
        }
        if ship.cents != gift {
            w.post(date, &from, kind, gift - ship.cents, Source::default())?;
        }
        for x in split {
            let src = Source {
                item: Some(x.id),
                ..Source::default()
            };
            w.post(date, &x.category, "expense", x.cents, src)?;
        }
    }

    // Refunds: back to the card or gift card, out of the category the item was in.
    let mut to_gift: HashMap<String, bool> = HashMap::new();
    let mut st = c
        .prepare("SELECT order_id, gift_card FROM shop_refund_destinations WHERE shop = ?1")
        .map_err(err)?;
    let found: Vec<(String, bool)> = st
        .query_map([&rules.name], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(err)?
        .collect::<Result<_, _>>()
        .map_err(err)?;
    for (order, gift) in found {
        // Only when every refund of the order went to a gift card.
        to_gift
            .entry(order)
            .and_modify(|g| *g &= gift)
            .or_insert(gift);
    }
    let mut st = c
        .prepare(
            "SELECT id, order_id, date, amount_cents FROM shop_refunds WHERE shop = ?1 ORDER BY date, id",
        )
        .map_err(err)?;
    let refunds: Vec<(i64, String, String, i64)> = st
        .query_map([&rules.name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map_err(err)?
        .collect::<Result<_, _>>()
        .map_err(err)?;
    let mut set_refund = c
        .prepare(
            "UPDATE shop_refunds SET product = ?1, category = ?2, in_ledger = ?3 WHERE id = ?4",
        )
        .map_err(err)?;
    for (id, order, date, cents) in &refunds {
        let (id, cents) = (*id, *cents);
        let left = orders.entry(order.as_str()).or_default();
        let hit = refunded(left, cents);
        let parts: Vec<(String, String, i64)> = if hit.is_empty() {
            vec![(String::new(), rules.category_for("", ""), cents)]
        } else {
            hit.iter()
                .map(|&(i, c)| (left[i].product.clone(), left[i].category.clone(), c))
                .collect()
        };
        // Every item of an order was paid the same way, so any of them says how.
        let (card, gift) = left
            .first()
            .map_or((String::new(), false), |x| (x.card.clone(), x.gift_card));
        let counts = shop.covers(date) && !not_mine(&card);
        let (to, kind) = if to_gift.get(order) == Some(&true) && shop.charged("", date) {
            (gift_account.clone(), "asset")
        } else {
            paid_from(&card, gift, date)
        };
        // An item is refunded once.
        let mut gone: Vec<usize> = hit.iter().map(|h| h.0).collect();
        gone.sort_unstable_by(|a, b| b.cmp(a));
        for i in gone {
            left.remove(i);
        }
        let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
        set_refund
            .execute(params![names.join("; "), parts[0].1, counts, id])
            .map_err(err)?;
        if !counts {
            continue;
        }
        w.entry += 1;
        w.post(date, &to, kind, cents, Source::default())?;
        for (_, category, c) in &parts {
            let src = Source {
                refund: Some(id),
                ..Source::default()
            };
            w.post(date, category, "expense", -c, src)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, Decisions};

    #[test]
    fn each_receipt_splits_its_own_charge() {
        use crate::costco::tests::receipt;
        let mut db = Db::open_in_memory();
        db.conn
            .execute_batch(
                "INSERT INTO files (id, sha256, name, kind, status, received_at)
                     VALUES (1, 'x', 'f.qfx', 'ofx', 'parsed', '2026-01-31T00:00:00Z');
                 INSERT INTO accounts (id, akey, institution, acct_type, last4)
                     VALUES (1, 'k1', 'CU', 'checking', '1111'), (2, 'k2', 'Bank', 'credit_card', '2222');
                 INSERT INTO txns (id, tid, account_id, date, amount_cents, payee, norm_payee, file_id, line, format)
                     VALUES (1, 'a', 1, '2026-01-02', -1500, 'COSTCO WHSE #1', '', 1, 1, 'ofx'),
                            (2, 'b', 2, '2026-01-03', -1500, 'COSTCO WHSE #1', '', 1, 2, 'ofx'),
                            (3, 'c', 2, '2026-01-02', -900, 'COSTCO GAS #1', '', 1, 3, 'ofx'),
                            (4, 'd', 2, '2026-01-09', 400, 'COSTCO WHSE #1', '', 1, 4, 'ofx');",
            )
            .unwrap();
        let mine = serde_json::json!([
            receipt(
                "A",
                "2026-01-02",
                0.0,
                15.0,
                &[("RICE", 5.0, "N"), ("SOCKS", 10.0, "Y")]
            ),
            receipt("B", "2026-01-02", 0.0, 9.0, &[("PEARS", 9.0, "N")]),
            receipt("C", "2026-01-08", 0.0, -4.0, &[("SOCKS", -4.0, "Y")]),
        ]);
        // Someone else's file, for days the first one covers too.
        let theirs =
            serde_json::json!([receipt("D", "2026-01-05", 0.0, 7.0, &[("NUTS", 7.0, "N")])]);
        for v in [&mine, &theirs, &mine] {
            let (parsed, _) = crate::costco::parse(v.to_string().as_bytes()).unwrap();
            crate::shop::import(&mut db.conn, 1, "Costco", &parsed).unwrap();
        }
        let p: Profiles = toml::from_str(
            "[[shop]]\nname = \"Costco\"\n[shop.departments]\n\"Costco, untaxed items\" = \"Groceries\"\n\
             [[shop.item]]\nname = \"Clothing\"\ncontains = [\"SOCKS\"]\n",
        )
        .unwrap();
        rebuild(&db.conn, &p).unwrap();
        let n = |sql: &str| -> i64 { db.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            n("SELECT COUNT(*) FROM shop_items"),
            5,
            "nothing twice, nothing lost"
        );
        let of = |a: &str| {
            n(&format!(
                "SELECT SUM(amount_cents) FROM postings WHERE account = '{a}'"
            ))
        };
        assert_eq!(of("Groceries"), 500);
        assert_eq!(of("Clothing"), 600, "the return is taken off");
        // The card on the receipt wins over the closer date; gas and the other trip stay whole.
        assert_eq!(
            n("SELECT COUNT(*) FROM txns WHERE category = 'Costco charges' AND id IN (2, 4)"),
            2
        );
        assert_eq!(of("Uncategorized"), 1500 + 900);
        assert_eq!(n("SELECT COUNT(*) FROM shop_items WHERE in_ledger"), 3);
        assert_eq!(
            n(
                "SELECT COUNT(*) FROM (SELECT 1 FROM postings GROUP BY entry HAVING SUM(amount_cents) <> 0)"
            ),
            0
        );
    }

    #[test]
    fn gift_shares_are_what_the_charge_falls_short() {
        let a = |day, cents, mixed| Amount {
            day,
            cents,
            card: "1111".into(),
            mixed,
        };
        // Charged in full; two joined into one charge; part gift card; all gift card.
        let ships = [
            a(1, 500, true),
            a(5, 300, false),
            a(6, 400, false),
            a(9, 1000, true),
            a(20, 250, true),
        ];
        let charges = [a(1, 500, false), a(6, 700, false), a(10, 750, false)];
        assert_eq!(gift_shares(&ships, &charges), [0, 0, 0, 250, 250]);
    }

    #[test]
    fn refunds_find_their_item() {
        let item = |id, cents| Item {
            id,
            order: "1".into(),
            date: "2026-01-01".into(),
            product: String::new(),
            card: String::new(),
            gift_card: false,
            cents,
            category: String::new(),
            source: String::new(),
        };
        let v = [item(1, 1725), item(2, 579), item(3, 1295)];
        let v: Vec<&Item> = v.iter().collect();
        assert_eq!(refunded(&v, 579), [(1, 579)]);
        assert_eq!(refunded(&v, 2304), [(0, 1725), (1, 579)]);
        assert_eq!(refunded(&v, 1195), [(2, 1195)]);
        assert!(refunded(&[], 100).is_empty());
    }

    #[test]
    fn shops_are_counted_once_and_everything_balances() {
        let mut db = Db::open_in_memory();
        db.conn
            .execute_batch(
                "INSERT INTO files (id, sha256, name, kind, status, received_at)
                     VALUES (1, 'x', 'f', 'ofx', 'parsed', '2026-02-01T00:00:00Z');
                 INSERT INTO accounts (id, akey, institution, acct_type, last4)
                     VALUES (1, 'k1', 'CU', 'checking', '1111'), (2, 'k2', 'Bank', 'credit_card', '2222');
                 INSERT INTO balances VALUES (1, 1, '2026-01-31', 10000, NULL);
                 INSERT INTO txns (id, tid, account_id, date, amount_cents, payee, norm_payee, file_id, line, format) VALUES
                     (1, 'a', 2, '2026-01-05', -5000, 'AMAZON MKTPL', '', 1, 1, 'ofx'),
                     (2, 'b', 2, '2026-01-06', -700, 'AMAZON WEB SERVICES', '', 1, 2, 'ofx'),
                     (3, 'c', 2, '2026-01-10', 2000, 'AMAZON MKTPLACE PMTS', '', 1, 3, 'ofx'),
                     (4, 'd', 1, '2026-01-12', -3700, 'CARD PAYMENT', '', 1, 4, 'ofx'),
                     (5, 'e', 2, '2026-01-13', 3700, 'THANK YOU', '', 1, 5, 'ofx'),
                     (6, 'f', 1, '2026-01-14', -900, 'OTHER CARD PAYMENT', '', 1, 6, 'ofx'),
                     (7, 'g', 2, '2026-01-25', -1234, 'AMAZON MKTPL', '', 1, 7, 'ofx'),
                     (8, 'h', 2, '2026-01-26', -150, 'TEMU.COM', '', 1, 8, 'ofx'),
                     (9, 'i', 2, '2026-01-27', -5000, 'GROCER', '', 1, 9, 'ofx'),
                     (10, 'j', 2, '2026-01-28', 1000, 'GROCER', '', 1, 10, 'ofx');
                 INSERT INTO shop_items (shop, source, order_id, date, product, department, card, gift_card, amount_cents, file_id, line) VALUES
                     ('Amazon', 'orders', 'old', '2019-01-01', 'Old', 'Kitchen', '', 0, 9900, 1, 1),
                     ('Amazon', 'orders', 'A', '2026-01-05', 'Pan', 'Kitchen', '9', 0, 3000, 1, 2),
                     ('Amazon', 'orders', 'A', '2026-01-05', 'Vitamins', 'Health', '9', 0, 2000, 1, 3),
                     ('Amazon', 'orders', 'B', '2026-01-15', 'Care plan', 'Software', '8', 0, 600, 1, 4),
                     ('Amazon', 'digital', 'D', '2026-01-15', 'Care plan', 'Digital content', '', 0, 600, 1, 5),
                     ('Amazon', 'orders', 'C', '2026-01-15', 'Sock', 'Apparel', '', 1, 400, 1, 6),
                     ('Amazon', 'orders', 'K', '2026-01-14', 'Game', 'Toy', '7', 0, 5500, 1, 7),
                     ('Temu', 'orders', 'T', '2026-01-26', 'Mug', 'Home', '2222', 0, 150, 1, 8);
                 INSERT INTO shop_refunds (shop, order_id, date, amount_cents, reason, file_id, line)
                     VALUES ('Amazon', 'A', '2026-01-10', 2000, 'Customer return', 1, 9),
                            ('Amazon', 'K', '2026-01-14', 5500, 'Customer return', 1, 10);",
            )
            .unwrap();
        let p: Profiles = toml::from_str(
            "[[category]]\nname = \"Card payments\"\ncontains = [\"CARD PAYMENT\"]\ntransfer = true\n\
             [[category]]\nname = \"Groceries\"\ncontains = [\"GROCER\"]\n\
             [[shop]]\nname = \"Amazon\"\ncards = { \"9\" = \"2222\" }\nnot_mine = [\"7\"]\n\
             [shop.departments]\nHealth = \"Health & beauty\"\n\
             [[shop]]\nname = \"Temu\"\ncharges = [\"TEMU\"]\n",
        )
        .unwrap();
        db.refresh(&p, &Decisions::default()).unwrap();
        // Running it again changes nothing.
        db.refresh(&p, &Decisions::default()).unwrap();

        let bad: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT entry FROM postings GROUP BY entry HAVING SUM(amount_cents) <> 0)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad, 0);
        let got: HashMap<String, i64> = all(
            &db.conn,
            "SELECT account, SUM(amount_cents) FROM postings GROUP BY 1",
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
        .into_iter()
        .collect();
        assert_eq!(got["Groceries"], 4000);
        let refund_in: bool = db
            .conn
            .query_row(
                "SELECT money_in FROM postings WHERE txn_id = 10 AND account = 'Groceries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!refund_in, "a refund is less spent, not money in");
        assert_eq!(got["Checking 1111 (CU)"], 10000, "the bank's own balance");
        assert_eq!(got["Amazon clearing"], 0);
        assert_eq!(got["Kitchen"], 3000 + 9900, "older purchases count too");
        assert_eq!(got["Health & beauty"], 0, "bought and refunded");
        assert_eq!(
            got["Amazon, paid outside uploaded accounts"],
            -(9900 + 600),
            "before the card file begins, and on a card that isn't here"
        );
        assert_eq!(got["Amazon gift card balance"], -400);
        assert_eq!(got["Software"], 600);
        assert!(!got.contains_key("Digital content"), "listed in both files");
        assert!(!got.contains_key("Toy"), "paid with someone else's card");
        assert_eq!((got["Temu clearing"], got["Home"]), (0, 150));
        assert_eq!(got["Uncategorized"], 700, "web services");
        assert_eq!(got["Card payments (other side not uploaded)"], 900);
        assert_eq!(
            got["Amazon, not itemized yet"], 1234,
            "newer than the order export"
        );
    }
}
