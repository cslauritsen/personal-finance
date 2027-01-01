//! Costco warehouse receipts, as JSON from a browser extension that asks Costco's own site for
//! them (Costco has no export). One file is a list of receipts, each with its items.
//!
//! An item's cost is what it added to the card charge: its price, less the instant savings on
//! the line below it, plus its share of the sales tax.

use crate::model::day_number;
use crate::shop::{Item, Parsed};
use serde_json::Value;

/// The shop name these files are stored under.
pub const SHOP: &str = "Costco";

/// Costco gives no departments, but where food isn't taxed this tells it from the rest.
pub const TAXED: &str = "Costco, taxed items";
pub const UNTAXED: &str = "Costco, untaxed items";

fn receipts(bytes: &[u8]) -> Option<Vec<Value>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    serde_json::from_slice(bytes).ok()
}

pub fn detect(bytes: &[u8]) -> bool {
    receipts(bytes).is_some_and(|v| {
        v.first().is_some_and(|r| {
            ["transactionBarcode", "itemArray", "tenderArray"]
                .iter()
                .all(|k| r.get(k).is_some())
        })
    })
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

fn cents(v: &Value, k: &str) -> Option<i64> {
    v[k].as_f64().map(|f| (f * 100.0).round() as i64)
}

fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v[k].as_array().map_or(&[], Vec::as_slice)
}

/// Splits tax over amounts in proportion; the parts add up to it exactly.
fn spread(tax: i64, over: &[i64]) -> Vec<i64> {
    let base: i64 = over.iter().sum();
    if base == 0 {
        return vec![0; over.len()];
    }
    let (mut seen, mut given) = (0, 0);
    over.iter()
        .map(|x| {
            seen += x;
            let so_far = (tax as f64 * seen as f64 / base as f64).round() as i64;
            let part = so_far - given;
            given = so_far;
            part
        })
        .collect()
}

/// The receipt's items, or why it can't be used.
fn read(r: &Value, line: i64) -> Result<Vec<Item>, String> {
    if text(r, "documentType") != "WarehouseReceiptDetail" {
        return Err("not a warehouse receipt".into());
    }
    let id = text(r, "transactionBarcode");
    let date = text(r, "transactionDate").get(..10).unwrap_or("");
    if id.is_empty() || day_number(date).is_none() {
        return Err("no barcode or date".into());
    }
    let (Some(total), Some(tax)) = (cents(r, "total"), cents(r, "taxes")) else {
        return Err("no total or tax".into());
    };
    let card = match list(r, "tenderArray") {
        [one] => text(one, "displayAccountNumber"),
        _ => "",
    };
    let mut numbers: Vec<&str> = Vec::new();
    let mut items: Vec<Item> = Vec::new();
    for x in list(r, "itemArray") {
        let amount = cents(x, "amount").ok_or("an item has no amount")?;
        let name = text(x, "itemDescription01");
        // "/1195611" or "/AA BATTERY": savings on that item, printed right below it.
        if let Some(of) = name.strip_prefix('/')
            && !items.is_empty()
        {
            let at = numbers.iter().rposition(|n| *n == of.trim());
            items[at.unwrap_or(numbers.len() - 1)].cents += amount;
            continue;
        }
        let taxed = !matches!(text(x, "taxFlag"), "" | "N");
        let more = text(x, "itemDescription02");
        numbers.push(text(x, "itemNumber"));
        items.push(Item {
            order_id: id.into(),
            date: date.into(),
            product: if more.is_empty() {
                name.into()
            } else {
                format!("{name}, {more}")
            },
            department: if taxed { TAXED } else { UNTAXED }.into(),
            card: card.into(),
            gift_card: false,
            cents: amount,
            line,
        });
    }
    let any_taxed = items.iter().any(|i| i.department == TAXED);
    let over: Vec<i64> = items
        .iter()
        .map(|i| {
            if i.department == TAXED || !any_taxed {
                i.cents
            } else {
                0
            }
        })
        .collect();
    for (i, t) in items.iter_mut().zip(spread(tax, &over)) {
        i.cents += t;
    }
    if items.iter().map(|i| i.cents).sum::<i64>() != total {
        return Err("its items and tax don't add up to its total".into());
    }
    Ok(items)
}

/// Returns the items, and a note for each receipt left out.
pub fn parse(bytes: &[u8]) -> Result<(Parsed, Vec<String>), String> {
    let all = receipts(bytes).ok_or("not a list of receipts")?;
    let (mut items, mut notes) = (Vec::new(), Vec::new());
    for (r, n) in all.iter().zip(1..) {
        match read(r, n) {
            Ok(v) => items.extend(v),
            Err(e) => notes.push(format!(
                "receipt {n} of {} left out: {e}",
                text(r, "transactionDate")
            )),
        }
    }
    if items.is_empty() {
        return Err(notes
            .first()
            .cloned()
            .unwrap_or_else(|| "no receipts in the file".into()));
    }
    Ok((Parsed::Receipts(items), notes))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    pub fn receipt(
        id: &str,
        date: &str,
        tax: f64,
        total: f64,
        items: &[(&str, f64, &str)],
    ) -> Value {
        let items: Vec<Value> = items
            .iter()
            .map(|(name, amount, flag)| {
                json!({ "itemNumber": name.trim_start_matches('/'), "itemDescription01": name,
                        "itemDescription02": null, "amount": amount,
                        "taxFlag": if flag.is_empty() { Value::Null } else { json!(flag) } })
            })
            .collect();
        json!({ "documentType": "WarehouseReceiptDetail", "transactionBarcode": id,
                "transactionDate": date, "taxes": tax, "total": total, "itemArray": items,
                "tenderArray": [{ "displayAccountNumber": "2222", "amountTender": total }] })
    }

    #[test]
    fn items_cost_what_they_added_to_the_charge() {
        let file = json!([
            // 7% on 10.00 and on 20.00 less 5.00; rounding still adds up.
            receipt(
                "A",
                "2026-01-02",
                1.75,
                31.75,
                &[
                    ("SOAP", 10.0, "Y"),
                    ("SOCKS", 20.0, "Y"),
                    ("/SOCKS", -5.0, ""),
                    ("RICE", 5.0, "N"),
                ]
            ),
            // Savings named in words belong to the line above.
            receipt(
                "B",
                "2026-01-03",
                0.0,
                8.0,
                &[("COFFEE", 10.0, "N"), ("/K-CUPS", -2.0, "")]
            ),
            receipt("C", "2026-01-04", 0.0, 9.0, &[("PEARS", 8.0, "N")]),
            receipt("D", "2026-01-05", -0.7, -10.7, &[("SOAP", -10.0, "Y")]),
        ]);
        let bytes = file.to_string().into_bytes();
        assert!(detect(&bytes));
        let (Parsed::Receipts(v), notes) = parse(&bytes).unwrap() else {
            panic!()
        };
        let got: Vec<(&str, i64, &str)> = v
            .iter()
            .map(|i| (i.product.as_str(), i.cents, i.department.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("SOAP", 1070, TAXED),
                ("SOCKS", 1605, TAXED),
                ("RICE", 500, UNTAXED),
                ("COFFEE", 800, UNTAXED),
                ("SOAP", -1070, TAXED),
            ]
        );
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("2026-01-04"), "{notes:?}");
        assert!(!detect(b"[]") && !detect(b"{\"a\": 1}") && !detect(b"a,b"));
        assert!(parse(b"[]").is_err());
    }

    #[test]
    fn spread_adds_up() {
        assert_eq!(spread(100, &[1, 1, 1]).iter().sum::<i64>(), 100);
        assert_eq!(spread(5, &[0, 0]), [0, 0]);
    }
}
