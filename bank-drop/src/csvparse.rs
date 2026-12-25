//! CSV parser driven by profiles.toml.
//!
//! Banks export CSV in many shapes, so each bank gets a [`CsvProfile`] that names its
//! columns and date format. [`match_profile`] picks the profile that fits a file by its
//! header row (and optionally its file name); [`parse`] reads the file with that profile.

use crate::model::{self, AccountKey, Format, ParsedAccount, ParsedFile, ParsedTxn};
use crate::profiles::CsvProfile;

/// How many records from the top of the file are searched for the header row.
const HEADER_SEARCH_ROWS: usize = 20;

/// Which profile fits this file, if any.
///
/// A profile fits when its `match_header` names all appear in one of the first rows and,
/// if it has `match_filename`, the file name contains that text (case-insensitive).
/// With a `hint` (an institution chosen in the upload form), profiles whose `institution`
/// or `name` equals the hint are preferred. Among the rest, the profile with the most
/// `match_header` columns wins; ties go to the first in the list.
pub fn match_profile<'a>(
    bytes: &[u8],
    file_name: &str,
    profiles: &'a [CsvProfile],
    hint: Option<&str>,
) -> Option<&'a CsvProfile> {
    let text = decode(bytes);
    let file_name_lc = file_name.to_lowercase();
    let candidates: Vec<&CsvProfile> = profiles
        .iter()
        .filter(|p| match &p.match_filename {
            Some(f) => file_name_lc.contains(&f.to_lowercase()),
            None => true,
        })
        .filter(|p| find_header(&text, &p.match_header).is_some())
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let hinted: Vec<&CsvProfile> = match hint.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => {
            let h = h.to_lowercase();
            candidates
                .iter()
                .copied()
                .filter(|p| {
                    p.institution.trim().to_lowercase() == h || p.name.trim().to_lowercase() == h
                })
                .collect()
        }
        None => Vec::new(),
    };
    let pool = if hinted.is_empty() {
        candidates
    } else {
        hinted
    };

    // Most specific (most header columns) wins; strict `>` keeps the first on ties.
    let mut best = pool[0];
    for p in &pool[1..] {
        if p.match_header.len() > best.match_header.len() {
            best = p;
        }
    }
    Some(best)
}

/// Parse with a given profile.
pub fn parse(bytes: &[u8], profile: &CsvProfile) -> Result<ParsedFile, String> {
    let text = decode(bytes);
    let mut rdr = reader(&text);
    let wanted: Vec<String> = profile.match_header.iter().map(|h| norm(h)).collect();

    // Find the header row, skipping any preamble.
    let mut header: Option<csv::StringRecord> = None;
    let mut rec = csv::StringRecord::new();
    for _ in 0..HEADER_SEARCH_ROWS {
        match rdr.read_record(&mut rec) {
            Ok(true) => {
                if row_has_all(&rec, &wanted) {
                    header = Some(rec.clone());
                    break;
                }
            }
            Ok(false) => break,
            Err(e) => return Err(format!("CSV error: {e}")),
        }
    }
    let header = header.ok_or_else(|| {
        format!(
            "profile {:?}: no header row with columns {:?} in the first {HEADER_SEARCH_ROWS} rows",
            profile.name, profile.match_header
        )
    })?;

    let col = |name: &str| -> Option<usize> {
        let n = norm(name);
        header.iter().position(|h| norm(h) == n)
    };
    let need = |name: &str| -> Result<usize, String> {
        col(name)
            .ok_or_else(|| format!("profile {:?}: column {name:?} not in header", profile.name))
    };

    let date_ix = need(&profile.date_column)?;
    let payee_ix = need(&profile.payee_column)?;
    let memo_ix = profile.memo_column.as_deref().and_then(col);
    let amounts = match (
        &profile.amount_column,
        &profile.debit_column,
        &profile.credit_column,
    ) {
        (Some(a), _, _) => AmountCols::Single(need(a)?),
        (None, None, None) => {
            return Err(format!(
                "profile {:?} needs amount_column or debit_column/credit_column",
                profile.name
            ));
        }
        (None, d, c) => AmountCols::Split {
            debit: d.as_deref().map(need).transpose()?,
            credit: c.as_deref().map(need).transpose()?,
        },
    };

    let mut lines = LineCounter::new(text.as_bytes());
    let mut transactions = Vec::new();
    loop {
        match rdr.read_record(&mut rec) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => return Err(format!("CSV error: {e}")),
        }
        let line = rec
            .position()
            .map(|p| lines.line_at(p.byte() as usize))
            .unwrap_or(0);
        let cell = |ix: usize| rec.get(ix).unwrap_or("").trim();

        let date_cell = cell(date_ix);
        let amount_cells: Vec<&str> = match amounts {
            AmountCols::Single(a) => vec![cell(a)],
            AmountCols::Split { debit, credit } => {
                debit.into_iter().chain(credit).map(cell).collect()
            }
        };

        // Blank and trailing summary rows.
        if date_cell.is_empty() && amount_cells.iter().all(|c| c.is_empty()) {
            continue;
        }
        if looks_like_footer(&rec, date_cell) {
            continue;
        }

        let date = parse_date(date_cell, &profile.date_format)
            .map_err(|e| format!("line {line}: bad date {date_cell:?}: {e}"))?;

        let amount_cents = match amounts {
            AmountCols::Single(a) => {
                let v =
                    model::parse_amount_cents(cell(a)).map_err(|e| format!("line {line}: {e}"))?;
                if profile.negate { -v } else { v }
            }
            AmountCols::Split { debit, credit } => {
                if amount_cells.iter().all(|c| c.is_empty()) {
                    return Err(format!("line {line}: no amount in debit or credit column"));
                }
                let read = |ix: Option<usize>| -> Result<i64, String> {
                    match ix.map(cell) {
                        None | Some("") => Ok(0),
                        Some(s) => {
                            model::parse_amount_cents(s).map_err(|e| format!("line {line}: {e}"))
                        }
                    }
                };
                // Debits are money out whether the bank writes them signed or not.
                let d = read(debit)?.abs();
                let c = read(credit)?;
                c - d
            }
        };

        let payee = cell(payee_ix).to_string();
        let memo = memo_ix
            .map(cell)
            .filter(|m| !m.is_empty())
            .map(str::to_string);

        transactions.push(ParsedTxn {
            fitid: None,
            date,
            amount_cents,
            payee,
            memo,
            line,
        });
    }

    Ok(ParsedFile {
        format: Format::Csv,
        accounts: vec![ParsedAccount {
            key: AccountKey {
                institution: profile.institution.clone(),
                fid: None,
                acct_type: profile.account_type.clone(),
                acct_id: profile.account.clone(),
            },
            start: None,
            end: None,
            balance: None,
            transactions,
        }],
    })
}

/// Physical line numbers from byte offsets. The csv crate's own line count is off by
/// one after CRLF line endings, and its record offsets can point at the `\n` that ends
/// the previous line, so line breaks at the offset are skipped before counting.
struct LineCounter<'t> {
    text: &'t [u8],
    pos: usize,
    line: u32,
}

impl<'t> LineCounter<'t> {
    fn new(text: &'t [u8]) -> Self {
        LineCounter {
            text,
            pos: 0,
            line: 1,
        }
    }

    /// 1-based line of the first non-line-break byte at or after `byte`. Offsets must
    /// not decrease between calls.
    fn line_at(&mut self, byte: usize) -> u32 {
        let mut target = byte.min(self.text.len());
        while target < self.text.len() && matches!(self.text[target], b'\r' | b'\n') {
            target += 1;
        }
        if target > self.pos {
            self.line += self.text[self.pos..target]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            self.pos = target;
        }
        self.line
    }
}

#[derive(Clone, Copy)]
enum AmountCols {
    Single(usize),
    Split {
        debit: Option<usize>,
        credit: Option<usize>,
    },
}

/// UTF-8 when valid, else each byte as a Latin-1 character, so no file fails to decode.
/// A leading byte-order mark is dropped.
fn decode(bytes: &[u8]) -> String {
    let s = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    };
    match s.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => s,
    }
}

fn reader(text: &str) -> csv::Reader<&[u8]> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes())
}

/// Header cell text reduced for comparison.
fn norm(s: &str) -> String {
    s.trim_start_matches('\u{feff}').trim().to_lowercase()
}

fn row_has_all(rec: &csv::StringRecord, wanted: &[String]) -> bool {
    let cells: Vec<String> = rec.iter().map(norm).collect();
    wanted.iter().all(|w| cells.iter().any(|c| c == w))
}

/// Index of the header row among the first records, if one has every wanted column.
fn find_header(text: &str, names: &[String]) -> Option<usize> {
    let wanted: Vec<String> = names.iter().map(|h| norm(h)).collect();
    let mut rdr = reader(text);
    let mut rec = csv::StringRecord::new();
    for i in 0..HEADER_SEARCH_ROWS {
        match rdr.read_record(&mut rec) {
            Ok(true) if row_has_all(&rec, &wanted) => return Some(i),
            Ok(true) => {}
            _ => return None,
        }
    }
    None
}

/// Totals, balances and similar rows some banks append after the transactions.
fn looks_like_footer(rec: &csv::StringRecord, date_cell: &str) -> bool {
    let first = rec.get(0).unwrap_or("").trim().to_lowercase();
    first.starts_with("total") || !date_cell.chars().any(|c| c.is_ascii_digit())
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// Parses a date with a small strftime subset: `%Y`, `%y`, `%m`, `%d`, `%b`; any other
/// character in the format must appear as is. Text after the formatted part is ignored
/// when it starts with a space or `T` (a time of day).
fn parse_date(s: &str, fmt: &str) -> Result<String, String> {
    let input: Vec<char> = s.trim().chars().collect();
    let mut pos = 0usize;
    let (mut y, mut m, mut d): (Option<i32>, Option<u32>, Option<u32>) = (None, None, None);

    let take_digits = |pos: &mut usize, min: usize, max: usize| -> Result<u32, String> {
        let start = *pos;
        while *pos < input.len() && *pos - start < max && input[*pos].is_ascii_digit() {
            *pos += 1;
        }
        if *pos - start < min {
            return Err(format!("expected {min} digit(s) at position {}", start + 1));
        }
        let txt: String = input[start..*pos].iter().collect();
        txt.parse::<u32>().map_err(|e| e.to_string())
    };

    let mut f = fmt.chars();
    while let Some(fc) = f.next() {
        if fc == '%' {
            match f.next() {
                Some('Y') => y = Some(take_digits(&mut pos, 4, 4)? as i32),
                Some('y') => {
                    let v = take_digits(&mut pos, 2, 2)? as i32;
                    y = Some(if v < 70 { 2000 + v } else { 1900 + v });
                }
                Some('m') => m = Some(take_digits(&mut pos, 1, 2)?),
                Some('d') => d = Some(take_digits(&mut pos, 1, 2)?),
                Some('b') => {
                    let word: String = input
                        .iter()
                        .skip(pos)
                        .take(3)
                        .collect::<String>()
                        .to_lowercase();
                    let ix = MONTHS
                        .iter()
                        .position(|&mo| mo == word)
                        .ok_or_else(|| format!("expected a month name at position {}", pos + 1))?;
                    m = Some(ix as u32 + 1);
                    pos += 3;
                }
                Some('%') => {
                    if input.get(pos) != Some(&'%') {
                        return Err("expected '%'".into());
                    }
                    pos += 1;
                }
                other => {
                    return Err(format!(
                        "unsupported date format directive %{}",
                        other.unwrap_or(' ')
                    ));
                }
            }
        } else {
            match input.get(pos) {
                Some(&c) if c == fc => pos += 1,
                _ => return Err(format!("expected {fc:?} at position {}", pos + 1)),
            }
        }
    }
    if let Some(&c) = input.get(pos)
        && c != ' '
        && c != 'T'
    {
        return Err(format!(
            "unexpected text after date at position {}",
            pos + 1
        ));
    }
    match (y, m, d) {
        (Some(y), Some(m), Some(d)) => model::iso_date(y, m, d),
        _ => Err(format!("date format {fmt:?} must give year, month and day")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, header: &[&str]) -> CsvProfile {
        CsvProfile {
            name: name.into(),
            institution: "Example CU".into(),
            account: "1234".into(),
            account_type: "checking".into(),
            match_header: header.iter().map(|s| s.to_string()).collect(),
            match_filename: None,
            date_column: "Date".into(),
            date_format: "%m/%d/%Y".into(),
            amount_column: Some("Amount".into()),
            debit_column: None,
            credit_column: None,
            payee_column: "Description".into(),
            memo_column: None,
            negate: false,
        }
    }

    fn txns(f: &ParsedFile) -> &[ParsedTxn] {
        &f.accounts[0].transactions
    }

    #[test]
    fn single_amount_column() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Date,Description,Amount,Balance\r\n11/14/2026,KROGER #512,-42.17,100.00\r\n11/15/2026,PAYROLL,1250.00,1350.00\r\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        assert_eq!(f.format, Format::Csv);
        assert_eq!(f.accounts.len(), 1);
        let a = &f.accounts[0];
        assert_eq!(a.key.institution, "Example CU");
        assert_eq!(a.key.acct_id, "1234");
        assert_eq!(a.key.acct_type, "checking");
        assert_eq!(a.key.fid, None);
        assert_eq!(a.start, None);
        assert_eq!(a.end, None);
        let t = txns(&f);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].date, "2026-11-14");
        assert_eq!(t[0].amount_cents, -4217);
        assert_eq!(t[0].payee, "KROGER #512");
        assert_eq!(t[0].line, 2);
        assert_eq!(t[0].fitid, None);
        assert_eq!(t[0].memo, None);
        assert_eq!(t[1].amount_cents, 125000);
        assert_eq!(t[1].line, 3);
    }

    #[test]
    fn debit_credit_columns() {
        let mut p = profile("cu", &["Date", "Description", "Debit", "Credit"]);
        p.amount_column = None;
        p.debit_column = Some("Debit".into());
        p.credit_column = Some("Credit".into());
        p.memo_column = Some("Memo".into());
        let csv = "Date,Description,Debit,Credit,Memo\n\
                   11/01/2026,SHELL OIL,35.10,,fuel\n\
                   11/02/2026,DEPOSIT,,500.00,\n\
                   11/03/2026,ALREADY NEG,-12.00,,\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].amount_cents, -3510);
        assert_eq!(t[0].memo.as_deref(), Some("fuel"));
        assert_eq!(t[1].amount_cents, 50000);
        assert_eq!(t[1].memo, None);
        assert_eq!(t[2].amount_cents, -1200);
    }

    #[test]
    fn preamble_before_header_and_bom() {
        let p = profile("cu", &["date", "DESCRIPTION", "Amount"]);
        let csv = "\u{feff}Account Name:,Checking\nAccount Number:,XXXX1234\n\nDate,Description,Amount\n11/14/2026,COFFEE,-3.50\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].amount_cents, -350);
        // Header is on physical line 4, so the first data row is line 5.
        assert_eq!(t[0].line, 5);
    }

    #[test]
    fn line_numbers_with_crlf_and_blank_lines() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Bank export\r\n\r\nDate,Description,Amount\r\n11/14/2026,A,-1.00\r\n\r\n11/15/2026,\"MULTI\r\nLINE\",-2.00\r\n11/16/2026,C,-3.00\r\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t.iter().map(|t| t.line).collect::<Vec<_>>(), vec![4, 6, 8]);
        assert_eq!(t[1].payee, "MULTI\r\nLINE");
    }

    #[test]
    fn quoted_payee_with_comma() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv =
            "Date,Description,Amount\n11/14/2026,\"ACME, INC. \"\"WIDGETS\"\"\",\"-1,250.00\"\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t[0].payee, "ACME, INC. \"WIDGETS\"");
        assert_eq!(t[0].amount_cents, -125000);
    }

    #[test]
    fn short_year_and_month_name_formats() {
        let mut p = profile("cu", &["Date", "Description", "Amount"]);
        p.date_format = "%d-%b-%y".into();
        let csv = "Date,Description,Amount\n4-NOV-26,A,-1.00\n15-dec-99,B,2.00\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t[0].date, "2026-11-04");
        assert_eq!(t[1].date, "1999-12-15");

        assert_eq!(parse_date("2026-11-04", "%Y-%m-%d").unwrap(), "2026-11-04");
        assert_eq!(parse_date("1/2/2026", "%m/%d/%Y").unwrap(), "2026-01-02");
        assert!(parse_date("02/30/2026", "%m/%d/%Y").is_err());
        assert!(parse_date("11/14/2026x", "%m/%d/%Y").is_err());
    }

    #[test]
    fn trailing_time_on_date() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Date,Description,Amount\n11/14/2026 12:00:00 AM,A,-1.00\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        assert_eq!(txns(&f)[0].date, "2026-11-14");
        assert_eq!(
            parse_date("2026-11-14T08:30:00", "%Y-%m-%d").unwrap(),
            "2026-11-14"
        );
    }

    #[test]
    fn footer_and_blank_rows_skipped() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Date,Description,Amount\n11/14/2026,A,-1.00\n,,\nTotal,,-1.00\nEnding balance,,99.00\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        assert_eq!(txns(&f).len(), 1);
    }

    #[test]
    fn bad_amount_names_the_line() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Date,Description,Amount\n11/14/2026,A,-1.00\n11/15/2026,B,abc\n";
        let e = parse(csv.as_bytes(), &p).unwrap_err();
        assert!(e.contains("line 3"), "{e}");
    }

    #[test]
    fn bad_date_names_the_line() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let csv = "Date,Description,Amount\n13/45/2026,A,-1.00\n";
        let e = parse(csv.as_bytes(), &p).unwrap_err();
        assert!(e.contains("line 2"), "{e}");
    }

    #[test]
    fn negate_flips_sign() {
        let mut p = profile("card", &["Date", "Description", "Amount"]);
        p.negate = true;
        let csv = "Date,Description,Amount\n11/14/2026,AMAZON,25.00\n11/15/2026,PAYMENT,-100.00\n";
        let f = parse(csv.as_bytes(), &p).unwrap();
        let t = txns(&f);
        assert_eq!(t[0].amount_cents, -2500);
        assert_eq!(t[1].amount_cents, 10000);
    }

    #[test]
    fn non_utf8_bytes_decode() {
        let p = profile("cu", &["Date", "Description", "Amount"]);
        let mut bytes = b"Date,Description,Amount\n11/14/2026,CAF".to_vec();
        bytes.push(0xE9); // Latin-1 e acute
        bytes.extend_from_slice(b",-4.00\n");
        let f = parse(&bytes, &p).unwrap();
        assert_eq!(txns(&f)[0].payee, "CAF\u{e9}");
    }

    #[test]
    fn match_with_filename_filter() {
        let mut a = profile("a", &["Date", "Description", "Amount"]);
        a.match_filename = Some("Export_".into());
        let b = profile("b", &["Date", "Description", "Amount"]);
        let profiles = vec![a, b];
        let csv = b"Date,Description,Amount\n11/14/2026,A,1.00\n";
        assert_eq!(
            match_profile(csv, "export_2026.csv", &profiles, None)
                .unwrap()
                .name,
            "a"
        );
        assert_eq!(
            match_profile(csv, "other.csv", &profiles, None)
                .unwrap()
                .name,
            "b"
        );
    }

    #[test]
    fn match_with_hint() {
        let a = profile("a", &["Date", "Description", "Amount", "Balance"]);
        let mut b = profile("b", &["Date", "Description", "Amount"]);
        b.institution = "Big Bank".into();
        let profiles = vec![a, b];
        let csv = b"Date,Description,Amount,Balance\n11/14/2026,A,1.00,2.00\n";
        // Without a hint the more specific profile wins.
        assert_eq!(
            match_profile(csv, "x.csv", &profiles, None).unwrap().name,
            "a"
        );
        assert_eq!(
            match_profile(csv, "x.csv", &profiles, Some("big bank"))
                .unwrap()
                .name,
            "b"
        );
        assert_eq!(
            match_profile(csv, "x.csv", &profiles, Some("A"))
                .unwrap()
                .name,
            "a"
        );
        // A hint that matches nothing falls back to all candidates.
        assert_eq!(
            match_profile(csv, "x.csv", &profiles, Some("Nobody"))
                .unwrap()
                .name,
            "a"
        );
    }

    #[test]
    fn match_specificity_and_ties() {
        let a = profile("a", &["Date", "Amount"]);
        let b = profile("b", &["Date", "Description", "Amount"]);
        let c = profile("c", &["Date", "Description", "Balance"]);
        let profiles = vec![a, b, c];
        let csv = b"Date,Description,Amount,Balance\n";
        // b and c both have three columns; b comes first.
        assert_eq!(
            match_profile(csv, "x.csv", &profiles, None).unwrap().name,
            "b"
        );
    }

    #[test]
    fn no_match() {
        let profiles = vec![profile("a", &["Date", "Description", "Amount"])];
        assert!(match_profile(b"Posted,Payee,Value\n", "x.csv", &profiles, None).is_none());
        assert!(match_profile(b"", "x.csv", &profiles, None).is_none());
        assert!(match_profile(b"Date,Description,Amount\n", "x.csv", &[], None).is_none());
    }
}
