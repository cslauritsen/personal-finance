//! Types shared by the parsers, the database and the MCP tools.
//!
//! Amounts are whole cents (`i64`), negative for money out, the OFX convention.
//! Dates are ISO strings (`YYYY-MM-DD`), so they sort and compare as text, in Rust
//! and in SQLite alike.

/// Where a parsed file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// OFX 1.x (SGML) or 2.x (XML), including QFX (Quicken) and QBO (QuickBooks).
    Ofx,
    Csv,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Ofx => "ofx",
            Format::Csv => "csv",
        }
    }
}

/// Everything a parser found in one file.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFile {
    pub format: Format,
    pub accounts: Vec<ParsedAccount>,
}

/// One account's statement inside a file. An OFX file can hold several.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAccount {
    pub key: AccountKey,
    /// First and last day the file says it covers (OFX `BANKTRANLIST` `DTSTART`/`DTEND`).
    /// `None` when the file doesn't say; the database then uses the first and last
    /// transaction dates.
    pub start: Option<String>,
    pub end: Option<String>,
    /// The balance the bank put in the file (OFX `LEDGERBAL`), if any.
    pub balance: Option<ParsedBalance>,
    pub transactions: Vec<ParsedTxn>,
}

/// A balance as the bank reported it, never worked out from the transactions.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedBalance {
    /// `YYYY-MM-DD`
    pub as_of: String,
    /// Whole cents, with the bank's own sign.
    pub ledger_cents: i64,
    /// OFX `AVAILBAL`: available funds, or available credit on a card.
    pub available_cents: Option<i64>,
}

/// Identifies an account. `acct_id` is the full account number: it is stored only as part
/// of a hash and as its last four digits, and never leaves the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountKey {
    /// Human name of the bank: OFX `<FI><ORG>`, else the routing number; for CSV, the
    /// profile's `institution`.
    pub institution: String,
    /// OFX `<FI><FID>` or `<BANKID>` (routing number), if any.
    pub fid: Option<String>,
    /// `checking`, `savings`, `moneymrkt`, `creditline`, `credit_card`, or what the profile says.
    pub acct_type: String,
    pub acct_id: String,
}

impl AccountKey {
    /// Last four characters of the account id, for display.
    pub fn last4(&self) -> String {
        let chars: Vec<char> = self
            .acct_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let start = chars.len().saturating_sub(4);
        chars[start..].iter().collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTxn {
    /// OFX `FITID`: the bank's own id for the transaction, unique within the account.
    pub fitid: Option<String>,
    /// Posted date, `YYYY-MM-DD`.
    pub date: String,
    /// Whole cents, negative for money out.
    pub amount_cents: i64,
    /// OFX `NAME` (or `PAYEE/NAME`), CSV description.
    pub payee: String,
    pub memo: Option<String>,
    /// 1-based line (CSV row, or OFX line where `<STMTTRN>` starts) in the source file.
    pub line: u32,
}

/// Parses a decimal amount such as `-42.17`, `+1,250.00`, `(12.50)`, `$7`, `-.5` into
/// whole cents. Thousands separators, a leading `$` and surrounding spaces are ignored;
/// parentheses mean negative. More than two decimal places is an error rather than a
/// silent rounding.
pub fn parse_amount_cents(s: &str) -> Result<i64, String> {
    let raw = s;
    let mut s = s.trim();
    let mut neg = false;
    if s.starts_with('(') && s.ends_with(')') {
        neg = true;
        s = s[1..s.len() - 1].trim();
    }
    if let Some(rest) = s.strip_prefix('-') {
        neg = !neg;
        s = rest.trim();
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest.trim();
    }
    let s = s.strip_prefix('$').unwrap_or(s).trim();
    // A trailing minus sign, as some banks write it (`42.17-`).
    let (s, neg) = match s.strip_suffix('-') {
        Some(rest) => (rest.trim(), !neg),
        None => (s, neg),
    };
    let cleaned: String = s.chars().filter(|&c| c != ',').collect();
    if cleaned.is_empty() {
        return Err(format!("empty amount {raw:?}"));
    }
    let (whole, frac) = match cleaned.split_once('.') {
        Some((w, f)) => (w, f),
        None => (cleaned.as_str(), ""),
    };
    if !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("not an amount: {raw:?}"));
    }
    if frac.len() > 2 {
        return Err(format!("more than two decimal places: {raw:?}"));
    }
    if whole.is_empty() && frac.is_empty() {
        return Err(format!("not an amount: {raw:?}"));
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| format!("amount too large: {raw:?}"))?
    };
    let frac_cents: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().unwrap() * 10,
        _ => frac.parse().unwrap(),
    };
    let cents = whole
        .checked_mul(100)
        .and_then(|c| c.checked_add(frac_cents))
        .ok_or_else(|| format!("amount too large: {raw:?}"))?;
    Ok(if neg { -cents } else { cents })
}

/// Builds `YYYY-MM-DD` after checking that the day exists.
pub fn iso_date(y: i32, m: u32, d: u32) -> Result<String, String> {
    if !(1900..=2200).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return Err(format!("invalid date {y:04}-{m:02}-{d:02}"));
    }
    Ok(format!("{y:04}-{m:02}-{d:02}"))
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for an ISO date; used to compare dates a few days apart.
pub fn day_number(iso: &str) -> Option<i64> {
    let y: i64 = iso.get(0..4)?.parse().ok()?;
    let m: i64 = iso.get(5..7)?.parse().ok()?;
    let d: i64 = iso.get(8..10)?.parse().ok()?;
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

/// The ISO date `n` days after day number `n` (inverse of [`day_number`]).
pub fn date_from_day_number(z: i64) -> String {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Payee text reduced for comparison: upper case, letters and digits only, single spaces,
/// with long digit runs (store numbers, card tails, reference numbers) dropped.
pub fn normalize_payee(s: &str) -> String {
    let mut out = String::new();
    for word in s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if word.len() >= 4 && word.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word.to_uppercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts() {
        assert_eq!(parse_amount_cents("-42.17"), Ok(-4217));
        assert_eq!(parse_amount_cents("+1,250.00"), Ok(125000));
        assert_eq!(parse_amount_cents("(12.50)"), Ok(-1250));
        assert_eq!(parse_amount_cents("$7"), Ok(700));
        assert_eq!(parse_amount_cents("-$7.5"), Ok(-750));
        assert_eq!(parse_amount_cents("-.5"), Ok(-50));
        assert_eq!(parse_amount_cents(" 3.10 "), Ok(310));
        assert_eq!(parse_amount_cents("42.17-"), Ok(-4217));
        assert!(parse_amount_cents("").is_err());
        assert!(parse_amount_cents("1.234").is_err());
        assert!(parse_amount_cents("abc").is_err());
        assert!(parse_amount_cents("-").is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(iso_date(2024, 2, 29).unwrap(), "2024-02-29");
        assert!(iso_date(2026, 2, 29).is_err());
        assert!(iso_date(2026, 13, 1).is_err());
        let n = day_number("2026-12-24").unwrap();
        assert_eq!(date_from_day_number(n), "2026-12-24");
        assert_eq!(
            day_number("2026-03-01").unwrap() - day_number("2026-02-27").unwrap(),
            2
        );
        assert_eq!(day_number("1970-01-01"), Some(0));
    }

    #[test]
    fn payees() {
        assert_eq!(
            normalize_payee("KROGER #512  CLEVELAND OH"),
            "KROGER 512 CLEVELAND OH"
        );
        assert_eq!(normalize_payee("SQ *COFFEE 0012345678"), "SQ COFFEE");
        assert_eq!(
            AccountKey {
                institution: "x".into(),
                fid: None,
                acct_type: "checking".into(),
                acct_id: "12-3456-789".into()
            }
            .last4(),
            "6789"
        );
    }
}
