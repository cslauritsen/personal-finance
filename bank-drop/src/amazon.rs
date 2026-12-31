//! Amazon's own data export (Request Your Data > Your Orders): what was bought, item by item.
//!
//! Four files are read, recognised by their columns: `Order History.csv`,
//! `Digital Content Orders.csv`, `Refund Details.csv` and `Your Orders.Returns.1.csv` (which
//! says whether a refund went to the card or to a gift card).

use crate::model::{day_number, parse_amount_cents};
use crate::shop::{Item, Parsed, Refund};
use std::collections::{HashMap, HashSet};

/// The shop name these files are stored under.
pub const SHOP: &str = "Amazon";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Orders,
    Digital,
    Refunds,
    Destinations,
}

impl Kind {
    pub fn dir(self) -> &'static str {
        match self {
            Kind::Orders => "orders",
            Kind::Digital => "digital",
            Kind::Refunds => "refunds",
            Kind::Destinations => "returns",
        }
    }
}

fn text(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    s.strip_prefix('\u{feff}').unwrap_or(&s).to_string()
}

/// Which of Amazon's files this is, by its header row.
pub fn detect(bytes: &[u8]) -> Option<Kind> {
    let t = text(bytes);
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(t.as_bytes());
    let h: HashSet<String> = rdr.headers().ok()?.iter().map(str::to_string).collect();
    let all = |names: &[&str]| names.iter().all(|n| h.contains(*n));
    if all(&[
        "ASIN",
        "Order ID",
        "Ship Date",
        "Product Name",
        "Total Amount",
        "Department",
        "Payment Method Type",
    ]) {
        Some(Kind::Orders)
    } else if all(&[
        "Digital Order Item ID",
        "Order Date",
        "Order Status",
        "Component Type",
        "Transaction Amount",
        "Digital Order Item Attributes",
    ]) {
        Some(Kind::Digital)
    } else if all(&[
        "Order ID",
        "Refund Date",
        "Refund Amount",
        "Reversal Reason",
    ]) {
        Some(Kind::Refunds)
    } else if all(&[
        "Order ID",
        "Request Date",
        "Refund Status",
        "Refund Destination",
    ]) {
        Some(Kind::Destinations)
    } else {
        None
    }
}

/// `Not Available` and `Not Applicable` are how Amazon writes an empty cell.
fn known(s: &str) -> &str {
    match s.trim() {
        "Not Available" | "Not Applicable" => "",
        t => t,
    }
}

/// The day of a timestamp such as `2026-01-02T03:04:05.678Z`; `None` if there is none.
fn day(s: &str) -> Option<String> {
    let d = s.trim().get(..10)?;
    day_number(d)?;
    Some(d.to_string())
}

/// Amounts can be quoted (`'-1.5'`) and can have trailing zeros (`24.830`).
fn cents(s: &str) -> Result<i64, String> {
    let t = s.trim().trim_matches('\'');
    let t = match t.split_once('.') {
        Some((w, f)) if f.len() > 2 && f[2..].bytes().all(|b| b == b'0') => {
            format!("{w}.{}", &f[..2])
        }
        _ => t.to_string(),
    };
    parse_amount_cents(&t)
}

pub fn parse(bytes: &[u8], kind: Kind) -> Result<Parsed, String> {
    let t = text(bytes);
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(t.as_bytes());
    let header = rdr.headers().map_err(|e| e.to_string())?.clone();
    let ix: HashMap<&str, usize> = header.iter().enumerate().map(|(i, h)| (h, i)).collect();
    let mut rows: Vec<(i64, csv::StringRecord)> = Vec::new();
    for r in rdr.records() {
        let r = r.map_err(|e| format!("CSV error: {e}"))?;
        rows.push((r.position().map_or(0, |p| p.line() as i64), r));
    }
    let get = |r: &csv::StringRecord, name: &str| -> String {
        ix.get(name)
            .and_then(|i| r.get(*i))
            .map(known)
            .unwrap_or("")
            .to_string()
    };
    let amount = |line: i64, s: &str| cents(s).map_err(|e| format!("line {line}: {e}"));

    match kind {
        Kind::Orders => {
            let mut out = Vec::new();
            for (line, r) in &rows {
                // Never shipped (cancelled, or still on its way): never charged.
                let Some(date) = day(&get(r, "Ship Date")) else {
                    continue;
                };
                let payment = get(r, "Payment Method Type");
                out.push(Item {
                    order_id: get(r, "Order ID"),
                    date,
                    product: get(r, "Product Name"),
                    department: get(r, "Department"),
                    // `Visa - 1234`, `Gift Certificate/Card`, or both joined by `and`.
                    card: payment
                        .rsplit_once(" - ")
                        .map_or("", |(_, n)| n.trim())
                        .into(),
                    gift_card: payment.starts_with("Gift Certificate"),
                    cents: amount(*line, &get(r, "Total Amount"))?,
                    line: *line,
                });
            }
            Ok(Parsed::Items(kind.dir(), out))
        }
        // One row per price, tax and discount; added up per item.
        Kind::Digital => {
            let mut at: HashMap<String, usize> = HashMap::new();
            let mut out: Vec<Item> = Vec::new();
            for (line, r) in &rows {
                let value = get(r, "Transaction Amount");
                let Some(date) = day(&get(r, "Order Date")) else {
                    continue;
                };
                // Bought through Apple (on the Apple bill, not Amazon's), or by someone else.
                if get(r, "Order Status") != "SUCCESS"
                    || value.is_empty()
                    || get(r, "Digital Order Item Attributes").contains("PaymentProvider:apple")
                    || get(r, "Paid by Other Customer") == "Yes"
                {
                    continue;
                }
                let c = amount(*line, &value)?;
                let key = format!("{}|{}", get(r, "Order ID"), get(r, "Digital Order Item ID"));
                let i = *at.entry(key).or_insert_with(|| {
                    out.push(Item {
                        order_id: get(r, "Order ID"),
                        date,
                        product: String::new(),
                        department: if !get(r, "Subscription Order Type").is_empty() {
                            "Digital subscription"
                        } else if get(r, "Marketplace").contains("audible") {
                            "Audible"
                        } else {
                            "Digital content"
                        }
                        .into(),
                        card: String::new(),
                        gift_card: false,
                        cents: 0,
                        line: *line,
                    });
                    out.len() - 1
                });
                out[i].cents += c;
                if out[i].product.is_empty() {
                    out[i].product = get(r, "Product Name");
                }
            }
            Ok(Parsed::Items(kind.dir(), out))
        }
        Kind::Refunds => {
            // Amazon repeats a refund once per return record; the timestamp gives it away.
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for (line, r) in &rows {
                let (order_id, at) = (get(r, "Order ID"), get(r, "Refund Date"));
                let Some(date) = day(&at) else { continue };
                let c = amount(*line, &get(r, "Refund Amount"))?;
                if c != 0 && seen.insert((order_id.clone(), at, c)) {
                    out.push(Refund {
                        order_id,
                        date,
                        cents: c,
                        reason: get(r, "Reversal Reason"),
                        line: *line,
                    });
                }
            }
            Ok(Parsed::Refunds(out))
        }
        Kind::Destinations => Ok(Parsed::Destinations(
            rows.iter()
                .filter(|(_, r)| get(r, "Refund Status") != "Failed")
                .filter_map(|(_, r)| {
                    Some((
                        get(r, "Order ID"),
                        day(&get(r, "Request Date"))?,
                        get(r, "Refund Destination").contains("GiftCertificate"),
                    ))
                })
                .collect(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_and_days() {
        assert_eq!(cents("'-1.5'"), Ok(-150));
        assert_eq!(cents("24.830"), Ok(2483));
        assert!(cents("1.005").is_err());
        assert_eq!(
            day("2020-01-02T03:04:05Z and 2020-02-02T03:04:05Z").as_deref(),
            Some("2020-01-02")
        );
        assert_eq!(day(""), None);
    }

    #[test]
    fn orders_skip_what_never_shipped() {
        let f = "\u{feff}ASIN,Order ID,Ship Date,Product Name,Total Amount,Department,Payment Method Type\n\
                 A,1,2026-03-01T01:00:00Z,\"Pan,\nlarge\",30,Kitchen,Visa - 1111\n\
                 B,2,Not Available,Never sent,9.99,Misc.,Visa - 1111\n\
                 C,3,2026-03-02T01:00:00Z,Mystery,5.5,Not Available,Not Available\n";
        assert_eq!(detect(f.as_bytes()), Some(Kind::Orders));
        let Parsed::Items(_, v) = parse(f.as_bytes(), Kind::Orders).unwrap() else {
            panic!()
        };
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].cents, v[0].department.as_str()), (3000, "Kitchen"));
        assert_eq!((v[0].card.as_str(), v[1].card.as_str()), ("1111", ""));
    }

    #[test]
    fn digital_adds_up_components() {
        let h = "Digital Order Item ID,Order ID,Order Date,Order Status,Component Type,Transaction Amount,Digital Order Item Attributes,Product Name,Marketplace,Subscription Order Type,Paid by Other Customer\n";
        let row = |id: &str, status: &str, amt: &str, attr: &str, name: &str| {
            format!(
                "{id},D{id},2026-03-01T00:00:00Z,{status},x,{amt},{attr},{name},www.audible.com,Not Applicable,Not Applicable\n"
            )
        };
        let f = format!(
            "{h}{}{}{}{}{}",
            row("1", "SUCCESS", "1.2", "Not Applicable", "Not Applicable"),
            row("1", "SUCCESS", "14.95", "Not Applicable", "Book"),
            row("1", "SUCCESS", "-1.0", "Not Applicable", "Book"),
            row("2", "CANCELLED_BY_AMAZON", "9.0", "Not Applicable", "No"),
            row(
                "3",
                "SUCCESS",
                "9.0",
                "PaymentProvider:apple-in-app",
                "Apple"
            ),
        );
        assert_eq!(detect(f.as_bytes()), Some(Kind::Digital));
        let Parsed::Items(_, v) = parse(f.as_bytes(), Kind::Digital).unwrap() else {
            panic!()
        };
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].cents, v[0].product.as_str()), (1515, "Book"));
    }

    #[test]
    fn repeated_refunds_count_once() {
        let f = "Order ID,Refund Date,Refund Amount,Reversal Reason,Quantity\n\
                 1,2026-03-01T01:00:00.1Z,5,Customer return,1\n\
                 1,2026-03-01T01:00:00.1Z,5,Customer return,2\n\
                 1,2026-03-01T02:00:00.1Z,5,Customer return,1\n";
        assert_eq!(detect(f.as_bytes()), Some(Kind::Refunds));
        let Parsed::Refunds(v) = parse(f.as_bytes(), Kind::Refunds).unwrap() else {
            panic!()
        };
        assert_eq!(v.len(), 2);
    }
}
