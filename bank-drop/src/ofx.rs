//! OFX / QFX / QBO parser.
//!
//! Handles OFX 1.x (SGML, where leaf elements are usually not closed), OFX 2.x (XML),
//! QFX (Quicken) and QBO (QuickBooks Web Connect), which are OFX with extra `INTU.*`
//! elements. A small tolerant tokenizer builds an element tree; the statements are then
//! read from that tree. Only bank (`STMTRS`) and credit card (`CCSTMTRS`) statements are
//! used; investment statements are ignored.

use crate::model::{self, AccountKey, Format, ParsedAccount, ParsedBalance, ParsedFile, ParsedTxn};

/// Cheap sniff: does this look like an OFX-family file? Looks for `OFXHEADER` or `<OFX>`
/// (any case) in the first 4 KB.
pub fn looks_like_ofx(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head).to_ascii_uppercase();
    text.contains("OFXHEADER") || text.contains("<OFX>")
}

/// Parses an OFX, QFX or QBO file into its bank and credit card statements.
pub fn parse(bytes: &[u8]) -> Result<ParsedFile, String> {
    let text = decode(bytes);
    let root = build_tree(&text);

    // Institution details, shared by every statement in the file.
    let fi = root.find_desc("SONRS").and_then(|s| s.child("FI"));
    let org = fi.and_then(|f| f.text_of("ORG"));
    let fi_fid = fi.and_then(|f| f.text_of("FID"));
    let intu_bid = root.find_desc("INTU.BID").and_then(|n| n.value());

    let mut statements = Vec::new();
    root.collect_desc(&["STMTRS", "CCSTMTRS"], &mut statements);
    if statements.is_empty() {
        return Err("no bank or credit card statement found in the OFX file \
                    (expected STMTRS or CCSTMTRS)"
            .to_string());
    }

    let mut accounts = Vec::with_capacity(statements.len());
    for stmt in statements {
        let is_card = stmt.name == "CCSTMTRS";
        let from_name = if is_card {
            "CCACCTFROM"
        } else {
            "BANKACCTFROM"
        };
        let from = stmt
            .child(from_name)
            .ok_or_else(|| format!("statement at line {} has no {from_name}", stmt.line))?;
        let acct_id = from.text_of("ACCTID").ok_or_else(|| {
            format!(
                "statement at line {} has no ACCTID in {from_name}",
                stmt.line
            )
        })?;
        let bank_id = from.text_of("BANKID");
        let acct_type = if is_card {
            "credit_card".to_string()
        } else {
            from.text_of("ACCTTYPE")
                .map(|t| t.to_ascii_lowercase())
                .unwrap_or_else(|| "checking".to_string())
        };
        let institution = org
            .clone()
            .or_else(|| intu_bid.clone())
            .or_else(|| bank_id.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let fid = fi_fid
            .clone()
            .or_else(|| bank_id.clone())
            .or_else(|| intu_bid.clone());

        let tranlist = stmt.child("BANKTRANLIST");
        let start = tranlist
            .and_then(|t| t.text_of("DTSTART"))
            .and_then(|d| ofx_date(&d).ok());
        let end = tranlist
            .and_then(|t| t.text_of("DTEND"))
            .and_then(|d| ofx_date(&d).ok());

        let mut transactions = Vec::new();
        if let Some(list) = tranlist {
            for trn in list.children.iter().filter(|c| c.name == "STMTTRN") {
                transactions.push(parse_txn(trn)?);
            }
        }

        let balance = parse_balance(stmt, end.as_deref());

        accounts.push(ParsedAccount {
            key: AccountKey {
                institution,
                fid,
                acct_type,
                acct_id,
            },
            start,
            end,
            balance,
            transactions,
        });
    }

    Ok(ParsedFile {
        format: Format::Ofx,
        accounts,
    })
}

/// `LEDGERBAL`, plus `AVAILBAL` when present. A missing or unreadable balance is `None`,
/// so it never stops the transactions from being imported.
fn parse_balance(stmt: &Node, end: Option<&str>) -> Option<ParsedBalance> {
    let amount = |name: &str| {
        stmt.child(name)
            .and_then(|b| b.text_of("BALAMT"))
            .and_then(|a| parse_ofx_amount(&a).ok())
    };
    let as_of = stmt
        .child("LEDGERBAL")
        .and_then(|b| b.text_of("DTASOF"))
        .and_then(|d| ofx_date(&d).ok())
        .or_else(|| end.map(String::from))?;
    Some(ParsedBalance {
        as_of,
        ledger_cents: amount("LEDGERBAL")?,
        available_cents: amount("AVAILBAL"),
    })
}

fn parse_txn(trn: &Node) -> Result<ParsedTxn, String> {
    let line = trn.line;
    let posted = trn
        .text_of("DTPOSTED")
        .ok_or_else(|| format!("line {line}: transaction has no DTPOSTED"))?;
    let date = ofx_date(&posted).map_err(|e| format!("line {line}: bad DTPOSTED: {e}"))?;
    let amt = trn
        .text_of("TRNAMT")
        .ok_or_else(|| format!("line {line}: transaction has no TRNAMT"))?;
    let amount_cents =
        parse_ofx_amount(&amt).map_err(|e| format!("line {line}: bad TRNAMT: {e}"))?;

    let memo_raw = trn.text_of("MEMO");
    let payee = trn
        .text_of("NAME")
        .or_else(|| trn.child("PAYEE").and_then(|p| p.text_of("NAME")))
        .or_else(|| memo_raw.clone())
        .unwrap_or_default();
    let memo = memo_raw.filter(|m| !m.is_empty() && *m != payee);

    Ok(ParsedTxn {
        fitid: trn.text_of("FITID"),
        date,
        amount_cents,
        payee,
        memo,
        line,
    })
}

/// Amount with a fallback for a decimal comma (`-42,17`): accepted only when there is no
/// dot and exactly one comma followed by one or two digits.
fn parse_ofx_amount(s: &str) -> Result<i64, String> {
    let t = s.trim();
    if !t.contains('.')
        && t.matches(',').count() == 1
        && let Some((_, after)) = t.split_once(',')
        && (1..=2).contains(&after.len())
        && after.chars().all(|c| c.is_ascii_digit())
    {
        return model::parse_amount_cents(&t.replacen(',', ".", 1));
    }
    model::parse_amount_cents(t)
}

/// OFX date/time (`20261114`, `20261114120000.000[-5:EST]`) to `YYYY-MM-DD`, using the
/// first eight digits.
fn ofx_date(s: &str) -> Result<String, String> {
    let s = s.trim();
    let bad = || format!("not an OFX date: {s:?}");
    let d = s
        .get(..8)
        .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(bad)?;
    let y: i32 = d[0..4].parse().map_err(|_| bad())?;
    let m: u32 = d[4..6].parse().map_err(|_| bad())?;
    let day: u32 = d[6..8].parse().map_err(|_| bad())?;
    model::iso_date(y, m, day)
}

// ---------------------------------------------------------------------------
// Text decoding
// ---------------------------------------------------------------------------

/// Decodes bytes as UTF-8, mapping each byte of an invalid sequence as Windows-1252
/// (Latin-1 with the 0x80-0x9F printable extras). Never fails.
fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                // `good` is valid UTF-8 by construction.
                out.push_str(std::str::from_utf8(good).unwrap_or_default());
                let n = e.error_len().unwrap_or(bad.len());
                for &b in &bad[..n] {
                    out.push(cp1252(b));
                }
                rest = &bad[n..];
            }
        }
    }
    out
}

fn cp1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}',
        '\u{017D}', '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}',
        '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}',
        '\u{9D}', '\u{017E}', '\u{0178}',
    ];
    if (0x80..0xA0).contains(&b) {
        HIGH[(b - 0x80) as usize]
    } else {
        b as char
    }
}

/// Decodes the five XML entities and numeric character references; anything else is
/// left as written.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let decoded = after.find(';').filter(|&end| end <= 10).and_then(|end| {
            let ent = after[..end].to_ascii_lowercase();
            let c = match ent.as_str() {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                e => {
                    if let Some(hex) = e.strip_prefix("#x") {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(dec) = e.strip_prefix('#') {
                        dec.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            c.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Tokenizer and tree builder
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Token {
    Open { name: String, line: u32 },
    Close { name: String },
    Text(String),
}

#[derive(Clone, Copy, PartialEq)]
enum TagKind {
    /// `<?...?>`, `<!--...-->`, `<!DOCTYPE ...>`
    Skip,
    Open,
    Close,
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Splits the document into open tags, close tags and text. Processing instructions,
/// comments and declarations are skipped. A `<` that does not start a tag is text.
fn tokenize(text: &str) -> Vec<Token> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut line: u32 = 1;
    let mut counted_to = 0;
    let mut i = 0;
    let mut text_start = 0;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let kind = match bytes.get(i + 1).copied() {
            Some(b'?') | Some(b'!') => TagKind::Skip,
            Some(b'/') if bytes.get(i + 2).is_some_and(|&b| is_name_start(b)) => TagKind::Close,
            Some(b) if is_name_start(b) => TagKind::Open,
            _ => {
                i += 1;
                continue;
            }
        };
        // Flush text before the tag.
        if text_start < i {
            tokens.push(Token::Text(text[text_start..i].to_string()));
        }
        line += bytes[counted_to..i].iter().filter(|&&b| b == b'\n').count() as u32;
        counted_to = i;

        // Index of the tag's closing `>` (all delimiters are ASCII, so slicing is safe).
        let end = if kind == TagKind::Skip && text[i..].starts_with("<!--") {
            text[i + 4..].find("-->").map(|p| i + 4 + p + 2)
        } else {
            text[i..].find('>').map(|p| i + p)
        };
        let end = end.unwrap_or(bytes.len());
        let inner = &text[i + 1..end];

        match kind {
            TagKind::Open => {
                let name = tag_name(inner);
                let self_closing = inner.trim_end().ends_with('/');
                tokens.push(Token::Open {
                    name: name.clone(),
                    line,
                });
                if self_closing {
                    tokens.push(Token::Close { name });
                }
            }
            TagKind::Close => tokens.push(Token::Close {
                name: tag_name(&inner[1..]),
            }),
            TagKind::Skip => {}
        }
        i = end + 1;
        text_start = i;
    }
    if text_start < bytes.len() {
        tokens.push(Token::Text(text[text_start..].to_string()));
    }
    tokens
}

fn tag_name(inner: &str) -> String {
    inner
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

#[derive(Debug, Default)]
struct Node {
    /// Upper-case element name.
    name: String,
    /// Text directly inside the element, entity-decoded, not yet trimmed.
    text: String,
    children: Vec<Node>,
    /// 1-based line of the open tag.
    line: u32,
}

impl Node {
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// Trimmed text, `None` if empty.
    fn value(&self) -> Option<String> {
        let t = self.text.trim();
        (!t.is_empty()).then(|| t.to_string())
    }

    /// Trimmed text of the first direct child with this name, `None` if absent or empty.
    fn text_of(&self, name: &str) -> Option<String> {
        self.child(name).and_then(|c| c.value())
    }

    /// First descendant (depth first, document order) with this name.
    fn find_desc(&self, name: &str) -> Option<&Node> {
        for c in &self.children {
            if c.name == name {
                return Some(c);
            }
            if let Some(found) = c.find_desc(name) {
                return Some(found);
            }
        }
        None
    }

    /// All descendants whose name is in `names`, in document order, without looking
    /// inside a match.
    fn collect_desc<'a>(&'a self, names: &[&str], out: &mut Vec<&'a Node>) {
        for c in &self.children {
            if names.contains(&c.name.as_str()) {
                out.push(c);
            } else {
                c.collect_desc(names, out);
            }
        }
    }
}

/// Pops the top element into its parent. `implicit` means it was not closed by its own
/// close tag, so it is a leaf: any children it picked up (because it had no text, e.g. an
/// empty `<MEMO>`) are moved up to sit after it in the parent.
fn pop_into_parent(stack: &mut Vec<Node>, implicit: bool) {
    let Some(mut node) = stack.pop() else { return };
    let Some(parent) = stack.last_mut() else {
        return;
    };
    if implicit && !node.children.is_empty() {
        let kids = std::mem::take(&mut node.children);
        parent.children.push(node);
        parent.children.extend(kids);
    } else {
        parent.children.push(node);
    }
}

/// Builds the element tree. Rules that make SGML and XML both work:
/// - an element that has text and no children is a finished leaf as soon as another
///   open tag arrives;
/// - a close tag pops the stack down to the matching open element; elements popped on the
///   way were not closed explicitly, so they are leaves (see [`pop_into_parent`]);
/// - a close tag with no matching open element is ignored.
fn build_tree(text: &str) -> Node {
    // stack[0] is an unnamed root that is never popped by a close tag.
    let mut stack: Vec<Node> = vec![Node::default()];

    for tok in tokenize(text) {
        match tok {
            Token::Open { name, line } => {
                if let Some(top) = stack.last()
                    && stack.len() > 1
                    && top.children.is_empty()
                    && !top.text.trim().is_empty()
                {
                    pop_into_parent(&mut stack, true);
                }
                stack.push(Node {
                    name,
                    line,
                    ..Default::default()
                });
            }
            Token::Close { name } => {
                if let Some(pos) = stack.iter().rposition(|n| n.name == name)
                    && pos > 0
                {
                    while stack.len() > pos + 1 {
                        pop_into_parent(&mut stack, true);
                    }
                    pop_into_parent(&mut stack, false);
                }
            }
            Token::Text(t) => {
                if stack.len() > 1
                    && !t.trim().is_empty()
                    && let Some(top) = stack.last_mut()
                {
                    top.text.push_str(&decode_entities(&t));
                }
            }
        }
    }
    // End of input: close what is left without reshuffling (a truncated file keeps its
    // nesting).
    while stack.len() > 1 {
        pop_into_parent(&mut stack, false);
    }
    stack.pop().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SGML_CHECKING: &str = "OFXHEADER:100\r
DATA:OFXSGML\r
VERSION:102\r
SECURITY:NONE\r
ENCODING:USASCII\r
CHARSET:1252\r
COMPRESSION:NONE\r
OLDFILEUID:NONE\r
NEWFILEUID:NONE\r
\r
<OFX>
<SIGNONMSGSRSV1>
<SONRS>
<STATUS><CODE>0<SEVERITY>INFO</STATUS>
<DTSERVER>20261201120000
<LANGUAGE>ENG
<FI>
<ORG>Example Savings Bank
<FID>12345
</FI>
</SONRS>
</SIGNONMSGSRSV1>
<BANKMSGSRSV1>
<STMTTRNRS>
<TRNUID>1
<STATUS><CODE>0<SEVERITY>INFO</STATUS>
<STMTRS>
<CURDEF>USD
<BANKACCTFROM>
<BANKID>011000015
<ACCTID>000123456789
<ACCTTYPE>CHECKING
</BANKACCTFROM>
<BANKTRANLIST>
<DTSTART>20261101
<DTEND>20261130235959.000[-5:EST]
<STMTTRN>
<TRNTYPE>DEBIT
<DTPOSTED>20261114120000.000[-5:EST]
<TRNAMT>-42.17
<FITID>2026111401
<NAME>Smith &amp; Sons Hardware
<MEMO>POS PURCHASE
</STMTTRN>
<STMTTRN>
<TRNTYPE>CREDIT
<DTPOSTED>20261115
<TRNAMT>1250.00
<FITID>2026111502
<NAME>PAYROLL
<MEMO>PAYROLL
</STMTTRN>
</BANKTRANLIST>
<LEDGERBAL><BALAMT>1000.00<DTASOF>20261130</LEDGERBAL>
</STMTRS>
</STMTTRNRS>
</BANKMSGSRSV1>
</OFX>
";

    #[test]
    fn sgml_checking() {
        let f = parse(SGML_CHECKING.as_bytes()).unwrap();
        assert_eq!(f.format, Format::Ofx);
        assert_eq!(f.accounts.len(), 1);
        let a = &f.accounts[0];
        assert_eq!(a.key.institution, "Example Savings Bank");
        assert_eq!(a.key.fid.as_deref(), Some("12345"));
        assert_eq!(a.key.acct_type, "checking");
        assert_eq!(a.key.acct_id, "000123456789");
        assert_eq!(a.start.as_deref(), Some("2026-11-01"));
        assert_eq!(a.end.as_deref(), Some("2026-11-30"));
        assert_eq!(
            a.balance,
            Some(ParsedBalance {
                as_of: "2026-11-30".into(),
                ledger_cents: 100_000,
                available_cents: None,
            })
        );
        assert_eq!(a.transactions.len(), 2);
        let t = &a.transactions[0];
        assert_eq!(t.fitid.as_deref(), Some("2026111401"));
        assert_eq!(t.date, "2026-11-14");
        assert_eq!(t.amount_cents, -4217);
        assert_eq!(t.payee, "Smith & Sons Hardware");
        assert_eq!(t.memo.as_deref(), Some("POS PURCHASE"));
        // Line of the first <STMTTRN> in the source.
        let expected_line = SGML_CHECKING
            .lines()
            .position(|l| l.trim() == "<STMTTRN>")
            .unwrap() as u32
            + 1;
        assert_eq!(t.line, expected_line);
        let t2 = &a.transactions[1];
        assert_eq!(t2.amount_cents, 125000);
        assert_eq!(t2.payee, "PAYROLL");
        assert_eq!(t2.memo, None, "memo identical to payee is dropped");
        assert_eq!(t2.line, expected_line + 8);
    }

    #[test]
    fn unreadable_balance_does_not_stop_the_import() {
        let bad = SGML_CHECKING.replace("<BALAMT>1000.00", "<BALAMT>n/a");
        let f = parse(bad.as_bytes()).unwrap();
        assert_eq!(f.accounts[0].balance, None);
        assert_eq!(f.accounts[0].transactions.len(), 2);
    }

    #[test]
    fn available_balance_and_missing_date() {
        let s = SGML_CHECKING.replace(
            "<LEDGERBAL><BALAMT>1000.00<DTASOF>20261130</LEDGERBAL>",
            "<LEDGERBAL><BALAMT>-250.10</LEDGERBAL><AVAILBAL><BALAMT>900.00<DTASOF>20261130</AVAILBAL>",
        );
        let b = parse(s.as_bytes()).unwrap().accounts[0].balance.clone();
        let b = b.unwrap();
        // No DTASOF: falls back to the statement's last day.
        assert_eq!(b.as_of, "2026-11-30");
        assert_eq!((b.ledger_cents, b.available_cents), (-25_010, Some(90_000)));
    }

    #[test]
    fn xml_credit_card() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<?OFX OFXHEADER="200" VERSION="220" SECURITY="NONE" OLDFILEUID="NONE" NEWFILEUID="NONE"?>
<ofx>
  <!-- made-up test data -->
  <SIGNONMSGSRSV1><SONRS>
    <STATUS><CODE>0</CODE><SEVERITY>INFO</SEVERITY></STATUS>
    <DTSERVER>20261201</DTSERVER><LANGUAGE>ENG</LANGUAGE>
    <FI><ORG>Example Card Co</ORG><FID>9999</FID></FI>
  </SONRS></SIGNONMSGSRSV1>
  <CREDITCARDMSGSRSV1><CCSTMTTRNRS><TRNUID>0</TRNUID>
    <CCSTMTRS>
      <CURDEF>USD</CURDEF>
      <CCACCTFROM><ACCTID> 4000000000001234 </ACCTID></CCACCTFROM>
      <BANKTRANLIST>
        <DTSTART>20261101000000</DTSTART><DTEND>20261130000000</DTEND>
        <STMTTRN>
          <TRNTYPE>DEBIT</TRNTYPE><DTPOSTED>20261103</DTPOSTED>
          <TRNAMT>-19.99</TRNAMT><FITID>CC1</FITID>
          <PAYEE><NAME>Streaming Service</NAME><ADDR1>1 Main</ADDR1></PAYEE>
          <MEMO></MEMO>
        </STMTTRN>
        <STMTTRN>
          <TRNTYPE>CREDIT</TRNTYPE><DTPOSTED>20261120</DTPOSTED>
          <TRNAMT>-5,50</TRNAMT><FITID>CC2</FITID>
          <MEMO>Refund &lt;partial&gt;</MEMO>
          <SIC/>
        </STMTTRN>
      </BANKTRANLIST>
    </CCSTMTRS>
  </CCSTMTTRNRS></CREDITCARDMSGSRSV1>
</ofx>
"#;
        let f = parse(xml.as_bytes()).unwrap();
        assert_eq!(f.accounts.len(), 1);
        let a = &f.accounts[0];
        assert_eq!(a.key.acct_type, "credit_card");
        assert_eq!(a.key.acct_id, "4000000000001234");
        assert_eq!(a.key.institution, "Example Card Co");
        assert_eq!(a.key.fid.as_deref(), Some("9999"));
        assert_eq!(a.start.as_deref(), Some("2026-11-01"));
        assert_eq!(a.transactions.len(), 2);
        assert_eq!(a.transactions[0].payee, "Streaming Service");
        assert_eq!(a.transactions[0].memo, None);
        assert_eq!(a.transactions[0].amount_cents, -1999);
        assert_eq!(a.transactions[1].payee, "Refund <partial>");
        assert_eq!(a.transactions[1].memo, None);
        assert_eq!(a.transactions[1].amount_cents, -550);
    }

    #[test]
    fn qbo_with_intu_bid() {
        let qbo = "OFXHEADER:100
DATA:OFXSGML
VERSION:102

<OFX>
<SIGNONMSGSRSV1><SONRS><STATUS><CODE>0<SEVERITY>INFO</STATUS>
<DTSERVER>20261201<LANGUAGE>ENG
<INTU.BID>3000
</SONRS></SIGNONMSGSRSV1>
<BANKMSGSRSV1><STMTTRNRS><TRNUID>1<STMTRS><CURDEF>USD
<BANKACCTFROM><BANKID>021000021<ACCTID>000987654321<ACCTTYPE>SAVINGS</BANKACCTFROM>
<BANKTRANLIST>
<STMTTRN><TRNTYPE>INT<DTPOSTED>20261130<TRNAMT>0.42<FITID>I1<MEMO>Interest paid</STMTTRN>
</BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1>
</OFX>";
        let f = parse(qbo.as_bytes()).unwrap();
        let a = &f.accounts[0];
        assert_eq!(a.key.institution, "3000");
        assert_eq!(a.key.fid.as_deref(), Some("021000021"));
        assert_eq!(a.key.acct_type, "savings");
        assert_eq!(a.start, None);
        assert_eq!(a.end, None);
        let t = &a.transactions[0];
        assert_eq!(
            t.payee, "Interest paid",
            "MEMO used as payee when NAME is absent"
        );
        assert_eq!(t.memo, None);
        assert_eq!(t.amount_cents, 42);
        assert_eq!(t.line, 13);
    }

    #[test]
    fn empty_leaf_does_not_swallow_siblings() {
        // An empty, unclosed <MEMO> must not make the following NAME its child.
        let s = "<OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>
<BANKACCTFROM><BANKID>1<ACCTID>000123456789<ACCTTYPE>CHECKING</BANKACCTFROM>
<BANKTRANLIST><STMTTRN><DTPOSTED>20261101<MEMO>
<TRNAMT>-1.00<NAME>Corner Store</STMTTRN></BANKTRANLIST>
</STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>";
        let f = parse(s.as_bytes()).unwrap();
        let t = &f.accounts[0].transactions[0];
        assert_eq!(t.payee, "Corner Store");
        assert_eq!(t.amount_cents, -100);
        assert_eq!(t.memo, None);
    }

    #[test]
    fn two_statements() {
        let s = "<OFX><BANKMSGSRSV1>
<STMTTRNRS><STMTRS><BANKACCTFROM><BANKID>011000015<ACCTID>000111111111<ACCTTYPE>CHECKING</BANKACCTFROM>
<BANKTRANLIST><STMTTRN><DTPOSTED>20261101<TRNAMT>-1.00<FITID>A<NAME>One</STMTTRN></BANKTRANLIST>
</STMTRS></STMTTRNRS>
<STMTTRNRS><STMTRS><BANKACCTFROM><BANKID>011000015<ACCTID>000222222222<ACCTTYPE>SAVINGS</BANKACCTFROM>
<BANKTRANLIST><STMTTRN><DTPOSTED>20261102<TRNAMT>2.00<FITID>B<NAME>Two</STMTTRN>
<STMTTRN><DTPOSTED>20261103<TRNAMT>3<FITID>C<NAME>Three</STMTTRN></BANKTRANLIST>
</STMTRS></STMTTRNRS>
</BANKMSGSRSV1></OFX>";
        let f = parse(s.as_bytes()).unwrap();
        assert_eq!(f.accounts.len(), 2);
        assert_eq!(f.accounts[0].key.acct_id, "000111111111");
        assert_eq!(f.accounts[0].key.acct_type, "checking");
        assert_eq!(f.accounts[0].key.institution, "011000015");
        assert_eq!(f.accounts[0].transactions.len(), 1);
        assert_eq!(f.accounts[1].key.acct_id, "000222222222");
        assert_eq!(f.accounts[1].key.acct_type, "savings");
        assert_eq!(f.accounts[1].transactions.len(), 2);
        assert_eq!(f.accounts[1].transactions[1].amount_cents, 300);
        assert_eq!(f.accounts[1].transactions[1].line, 7);
    }

    #[test]
    fn errors() {
        // No statement at all (investment only).
        let inv = "<OFX><INVSTMTMSGSRSV1><INVSTMTTRNRS><INVSTMTRS><INVACCTFROM><ACCTID>1</INVACCTFROM>\
                   </INVSTMTRS></INVSTMTTRNRS></INVSTMTMSGSRSV1></OFX>";
        let e = parse(inv.as_bytes()).unwrap_err();
        assert!(e.contains("no bank or credit card statement"), "{e}");

        // Bad TRNAMT names its line.
        let bad = "<OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>
<BANKACCTFROM><BANKID>1<ACCTID>000123456789<ACCTTYPE>CHECKING</BANKACCTFROM>
<BANKTRANLIST>
<STMTTRN><DTPOSTED>20261101<TRNAMT>-1.00<NAME>ok</STMTTRN>
<STMTTRN><DTPOSTED>20261102<TRNAMT>12.3.4<NAME>bad</STMTTRN>
</BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>";
        let e = parse(bad.as_bytes()).unwrap_err();
        assert!(e.contains("line 5") && e.contains("TRNAMT"), "{e}");

        // Bad date names its line.
        let bad_date = bad.replace("20261101", "20261341");
        let e = parse(bad_date.as_bytes()).unwrap_err();
        assert!(e.contains("line 4") && e.contains("DTPOSTED"), "{e}");

        // Missing ACCTID.
        let no_acct = "<OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>
<BANKACCTFROM><BANKID>1<ACCTTYPE>CHECKING</BANKACCTFROM>
<BANKTRANLIST></BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>";
        let e = parse(no_acct.as_bytes()).unwrap_err();
        assert!(e.contains("ACCTID"), "{e}");
    }

    #[test]
    fn latin1_bytes() {
        let mut bytes: Vec<u8> = b"<OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>\n\
<BANKACCTFROM><BANKID>1<ACCTID>000123456789<ACCTTYPE>CHECKING</BANKACCTFROM>\n\
<BANKTRANLIST><STMTTRN><DTPOSTED>20261101<TRNAMT>-3.50<NAME>Caf"
            .to_vec();
        bytes.push(0xE9);
        bytes.extend_from_slice(
            b" Ol\x92s</STMTTRN></BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>",
        );
        let f = parse(&bytes).unwrap();
        assert_eq!(f.accounts[0].transactions[0].payee, "Caf\u{e9} Ol\u{2019}s");
    }

    #[test]
    fn sniff() {
        assert!(looks_like_ofx(SGML_CHECKING.as_bytes()));
        assert!(looks_like_ofx(
            b"<?xml version=\"1.0\"?>\n<?OFX OFXHEADER=\"200\" VERSION=\"220\"?>\n<OFX>"
        ));
        assert!(looks_like_ofx(b"\n<ofx>\n<signonmsgsrsv1>"));
        assert!(!looks_like_ofx(
            b"Date,Description,Amount\n2026-11-01,Coffee,-3.50\n"
        ));
    }

    #[test]
    fn amounts_with_comma() {
        assert_eq!(parse_ofx_amount("-42,17"), Ok(-4217));
        assert_eq!(parse_ofx_amount("5,5"), Ok(550));
        assert_eq!(parse_ofx_amount("1,250"), Ok(125000));
        assert_eq!(parse_ofx_amount("1,250.00"), Ok(125000));
    }
}
