//! Minimal, binary-safe multipart/form-data parser for uploads (e.g. from an iOS Shortcut
//! "Get Contents of URL" with a Form body). Std only.

/// Maximum number of parts accepted in one body.
const MAX_PARTS: usize = 50;
/// Maximum length of a sanitized file name, in bytes.
const MAX_FILE_NAME: usize = 100;
/// Longest extension (including the dot) preserved when a file name is truncated.
const MAX_EXT: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: String,              // form field name
    pub file_name: Option<String>, // from Content-Disposition filename= / filename*=UTF-8''...
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

/// Extracts the boundary from a Content-Type header value like
/// `multipart/form-data; boundary="----abc"` (quoted or not, any case for the parameter name).
pub fn boundary(content_type: &str) -> Option<String> {
    let rest = after_first_token(content_type)?;
    parse_params(rest)
        .into_iter()
        .find(|(k, _)| k == "boundary")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty() && v.len() <= 200)
}

/// Splits a multipart/form-data body into its parts.
pub fn parse(body: &[u8], boundary: &str) -> Result<Vec<Part>, String> {
    if boundary.is_empty() {
        return Err("empty multipart boundary".into());
    }
    // `delim` is "\r\n--boundary"; `dash` is the same without the leading CRLF.
    let mut delim = Vec::with_capacity(boundary.len() + 4);
    delim.extend_from_slice(b"\r\n--");
    delim.extend_from_slice(boundary.as_bytes());
    let dash = &delim[2..];

    // Locate the first delimiter: either at the very start, or after a preamble.
    let first = if body.starts_with(dash) {
        delimiter_tail(body, dash.len())
    } else {
        None
    };
    let mut pos = match first {
        Some(t) => t,
        None => {
            next_delimiter(body, &delim, 0)
                .ok_or("no multipart boundary found")?
                .1
        }
    };

    let mut parts = Vec::new();
    loop {
        match pos {
            Tail::Close => return Ok(parts),
            Tail::Part(start) => {
                let (end, tail) = next_delimiter(body, &delim, start)
                    .ok_or("missing closing multipart boundary")?;
                if parts.len() >= MAX_PARTS {
                    return Err(format!("too many parts (more than {MAX_PARTS})"));
                }
                parts.push(parse_part(&body[start..end])?);
                pos = tail;
            }
        }
    }
}

/// What follows a delimiter: the closing marker, or a part starting at the given offset.
#[derive(Debug, Clone, Copy)]
enum Tail {
    Close,
    Part(usize),
}

/// Checks the bytes right after a delimiter that ends at `after`. Returns `None` when the
/// match is not a real delimiter (e.g. the boundary is only a prefix of a longer line).
fn delimiter_tail(body: &[u8], after: usize) -> Option<Tail> {
    let rest = &body[after..];
    if rest.starts_with(b"--") {
        return Some(Tail::Close);
    }
    // Transport padding (spaces/tabs) is allowed before the line break.
    let pad = rest
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    let rest = &rest[pad..];
    if rest.starts_with(b"\r\n") {
        Some(Tail::Part(after + pad + 2))
    } else if rest.starts_with(b"\n") {
        Some(Tail::Part(after + pad + 1))
    } else {
        None
    }
}

/// Finds the next real delimiter at or after `from`. Returns the offset where the
/// delimiter (including its leading CRLF) begins and what follows it.
fn next_delimiter(body: &[u8], delim: &[u8], from: usize) -> Option<(usize, Tail)> {
    let mut search = from;
    while let Some(i) = find(body, delim, search) {
        if let Some(t) = delimiter_tail(body, i + delim.len()) {
            return Some((i, t));
        }
        search = i + 1;
    }
    None
}

/// Byte-substring search starting at `from`: scans for the first byte, then compares.
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() || hay.len() - from < needle.len() {
        return None;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        let j = i + hay[i..=last_start].iter().position(|&b| b == first)?;
        if &hay[j..j + needle.len()] == needle {
            return Some(j);
        }
        i = j + 1;
    }
    None
}

/// Parses one part (headers + data, without delimiters).
fn parse_part(raw: &[u8]) -> Result<Part, String> {
    // Headers end at the first blank line; accept CRLF or bare LF.
    let (head, data) = if raw.starts_with(b"\r\n") {
        (&raw[..0], &raw[2..])
    } else if raw.starts_with(b"\n") {
        (&raw[..0], &raw[1..])
    } else {
        let crlf = find(raw, b"\r\n\r\n", 0).map(|i| (i, i + 4));
        let lf = find(raw, b"\n\n", 0).map(|i| (i, i + 2));
        let split = match (crlf, lf) {
            (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
            (a, b) => a.or(b),
        };
        match split {
            Some((h, d)) => (&raw[..h], &raw[d..]),
            None => return Err("part without header terminator".into()),
        }
    };

    let mut name = None;
    let mut file_name = None;
    let mut file_name_ext = None;
    let mut content_type = None;

    for (hname, hval) in header_lines(&String::from_utf8_lossy(head)) {
        match hname.as_str() {
            "content-disposition" => {
                let Some(rest) = after_first_token(&hval) else {
                    continue;
                };
                for (k, v) in parse_params(rest) {
                    match k.as_str() {
                        "name" => name = Some(v),
                        "filename" => file_name = Some(v),
                        "filename*" => file_name_ext = decode_ext_value(&v),
                        _ => {}
                    }
                }
            }
            "content-type" => {
                let v = hval.trim();
                if !v.is_empty() {
                    content_type = Some(v.to_string());
                }
            }
            _ => {}
        }
    }

    let name = name.ok_or("part without Content-Disposition name")?;
    Ok(Part {
        name,
        file_name: file_name_ext.or(file_name),
        content_type,
        data: data.to_vec(),
    })
}

/// Splits a header block into (lowercased name, value) pairs, unfolding continuation lines.
fn header_lines(head: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in head.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = out.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
            continue;
        }
        if let Some((n, v)) = line.split_once(':') {
            out.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    out
}

/// Returns the text after the first ';' (the parameter list), or "" if there is none.
/// The leading token (media type or disposition type) never contains quotes.
fn after_first_token(s: &str) -> Option<&str> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(match s.find(';') {
        Some(i) => &s[i + 1..],
        None => "",
    })
}

/// Parses `; key=value; key="quoted; value"` into lowercased keys and unquoted values.
/// Inside quotes, a backslash escapes only `"` and `\`; other backslashes are kept literally
/// (browsers may send Windows paths unescaped).
fn parse_params(s: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // Skip separators and whitespace.
        while i < chars.len() && (chars[i] == ';' || chars[i].is_whitespace()) {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        // Key.
        let ks = i;
        while i < chars.len() && chars[i] != '=' && chars[i] != ';' {
            i += 1;
        }
        let key = chars[ks..i]
            .iter()
            .collect::<String>()
            .trim()
            .to_ascii_lowercase();
        if i >= chars.len() || chars[i] == ';' {
            // Parameter without a value; ignore it.
            continue;
        }
        i += 1; // '='
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        let mut value = String::new();
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            while i < chars.len() {
                let c = chars[i];
                if c == '\\' && i + 1 < chars.len() && (chars[i + 1] == '"' || chars[i + 1] == '\\')
                {
                    value.push(chars[i + 1]);
                    i += 2;
                } else if c == '"' {
                    i += 1;
                    break;
                } else {
                    value.push(c);
                    i += 1;
                }
            }
            // Skip anything up to the next separator.
            while i < chars.len() && chars[i] != ';' {
                i += 1;
            }
        } else {
            let vs = i;
            while i < chars.len() && chars[i] != ';' {
                i += 1;
            }
            value = chars[vs..i].iter().collect::<String>().trim().to_string();
        }
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

/// Decodes an RFC 5987 extended value like `UTF-8''Nov%20statement.pdf`.
/// Charsets other than UTF-8 are treated as ISO-8859-1.
fn decode_ext_value(v: &str) -> Option<String> {
    let mut it = v.splitn(3, '\'');
    let charset = it.next()?;
    let _lang = it.next()?;
    let encoded = it.next()?;
    let bytes = percent_decode(encoded);
    let s: String = if charset.is_empty() || charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        bytes.iter().map(|&b| b as char).collect()
    };
    if s.is_empty() { None } else { Some(s) }
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Makes an uploaded file name safe to use as the last component of a path:
/// keeps only the base name (strip anything up to the last '/' or '\\'), replaces characters
/// other than ASCII letters, digits, '.', '-', '_' and space with '_', trims dots and spaces at
/// both ends, collapses runs of '_' , caps length at 100 bytes keeping the extension, and returns
/// "upload" if nothing is left. Never returns "." or "..".
pub fn safe_file_name(name: &str) -> String {
    let base = match name.rfind(['/', '\\']) {
        Some(i) => &name[i + 1..],
        None => name,
    };

    // Replace disallowed characters and collapse runs of '_'.
    let mut s = String::with_capacity(base.len());
    for c in base.chars() {
        let c = if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
            c
        } else {
            '_'
        };
        if c == '_' && s.ends_with('_') {
            continue;
        }
        s.push(c);
    }
    let mut s = trim_dots_spaces(&s).to_string();

    // Everything is ASCII now, so byte length equals char count.
    if s.len() > MAX_FILE_NAME {
        let ext = match s.rfind('.') {
            Some(i) if i > 0 && s.len() - i <= MAX_EXT => s[i..].to_string(),
            _ => String::new(),
        };
        let stem = trim_dots_spaces(&s[..MAX_FILE_NAME - ext.len()]).to_string();
        s = trim_dots_spaces(&format!("{stem}{ext}")).to_string();
    }

    if s.is_empty() || s == "." || s == ".." {
        "upload".to_string()
    } else {
        s
    }
}

fn trim_dots_spaces(s: &str) -> &str {
    s.trim_matches(|c| c == '.' || c == ' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a body; each entry is (header block without the blank line, data).
    fn build(boundary: &str, parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = Vec::new();
        for (h, d) in parts {
            b.extend_from_slice(format!("--{boundary}\r\n{h}\r\n\r\n").as_bytes());
            b.extend_from_slice(d);
            b.extend_from_slice(b"\r\n");
        }
        b.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        b
    }

    #[test]
    fn text_fields_and_binary_file() {
        let bnd = "----WebKitFormBoundaryX7";
        let mut bin: Vec<u8> = (0u8..=255).collect();
        // Sequences that look like a delimiter but are not this boundary.
        bin.extend_from_slice(b"\r\n--");
        bin.extend_from_slice(b"\r\n------WebKitFormBoundaryX7extra\r\n");
        bin.extend_from_slice(b"\r\n--other\r\n");
        bin.extend((0u8..=255).rev());
        let body = build(
            bnd,
            &[
                (
                    "Content-Disposition: form-data; name=\"institution\"",
                    b"chase",
                ),
                (
                    "content-disposition: form-data; name=\"note\"",
                    b"line1\r\nline2",
                ),
                (
                    "Content-Disposition: form-data; name=\"file\"; filename=\"stmt.pdf\"\r\nContent-Type: application/pdf",
                    &bin,
                ),
            ],
        );
        let parts = parse(&body, bnd).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].name, "institution");
        assert_eq!(parts[0].data, b"chase");
        assert_eq!(parts[0].file_name, None);
        assert_eq!(parts[1].data, b"line1\r\nline2");
        assert_eq!(parts[2].name, "file");
        assert_eq!(parts[2].file_name.as_deref(), Some("stmt.pdf"));
        assert_eq!(parts[2].content_type.as_deref(), Some("application/pdf"));
        assert_eq!(parts[2].data, bin);
    }

    #[test]
    fn quoted_boundary() {
        assert_eq!(
            boundary("multipart/form-data; boundary=\"----abc\"").as_deref(),
            Some("----abc")
        );
        assert_eq!(
            boundary("multipart/form-data; charset=utf-8; BOUNDARY=xyz123").as_deref(),
            Some("xyz123")
        );
        assert_eq!(boundary("multipart/form-data"), None);
        assert_eq!(boundary("multipart/form-data; boundary=\"\""), None);

        let b = boundary("multipart/form-data; boundary=\"a b:c\"").unwrap();
        assert_eq!(b, "a b:c");
        let body = build(&b, &[("Content-Disposition: form-data; name=\"x\"", b"1")]);
        let parts = parse(&body, &b).unwrap();
        assert_eq!(parts[0].data, b"1");
    }

    #[test]
    fn filename_with_semicolon_and_escaped_quote() {
        let body = build(
            "B",
            &[(
                "Content-Disposition: form-data; NAME=\"f\"; FileName=\"a;b \\\"c\\\".csv\"",
                b"x",
            )],
        );
        let parts = parse(&body, "B").unwrap();
        assert_eq!(parts[0].name, "f");
        assert_eq!(parts[0].file_name.as_deref(), Some("a;b \"c\".csv"));
    }

    #[test]
    fn filename_star_takes_precedence() {
        let body = build(
            "B",
            &[(
                "Content-Disposition: form-data; name=\"f\"; filename*=UTF-8''relev%C3%A9%20nov.pdf; filename=\"fallback.pdf\"",
                b"x",
            )],
        );
        let parts = parse(&body, "B").unwrap();
        assert_eq!(parts[0].file_name.as_deref(), Some("relevé nov.pdf"));
    }

    #[test]
    fn preamble_and_epilogue() {
        let mut body = b"This is a preamble.\r\n".to_vec();
        body.extend(build(
            "B",
            &[("Content-Disposition: form-data; name=\"a\"", b"1")],
        ));
        body.extend_from_slice(b"epilogue junk --B\r\n");
        let parts = parse(&body, "B").unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].data, b"1");
    }

    #[test]
    fn bare_lf_headers() {
        let body = b"--B\nContent-Disposition: form-data; name=\"a\"\nContent-Type: text/plain\n\nda\nta\r\n--B--".to_vec();
        let parts = parse(&body, "B").unwrap();
        assert_eq!(parts[0].content_type.as_deref(), Some("text/plain"));
        assert_eq!(parts[0].data, b"da\nta");
    }

    #[test]
    fn missing_closing_boundary() {
        let body = b"--B\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n".to_vec();
        assert!(parse(&body, "B").is_err());
        let body = b"--B\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1".to_vec();
        assert!(parse(&body, "B").is_err());
        assert!(parse(b"no boundary here", "B").is_err());
    }

    #[test]
    fn part_without_name_is_error() {
        let body = build("B", &[("Content-Type: text/plain", b"1")]);
        assert!(parse(&body, "B").is_err());
    }

    #[test]
    fn too_many_parts() {
        let parts: Vec<(&str, &[u8])> = (0..51)
            .map(|_| ("Content-Disposition: form-data; name=\"a\"", &b"1"[..]))
            .collect();
        assert!(parse(&build("B", &parts), "B").is_err());
        assert_eq!(parse(&build("B", &parts[..50]), "B").unwrap().len(), 50);
    }

    #[test]
    fn safe_names() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(
            safe_file_name("C:\\Users\\me\\Nov statement.qfx"),
            "Nov statement.qfx"
        );
        assert_eq!(safe_file_name(".."), "upload");
        assert_eq!(safe_file_name("."), "upload");
        assert_eq!(safe_file_name(""), "upload");
        assert_eq!(safe_file_name("dir/"), "upload");
        assert_eq!(safe_file_name("relevé.pdf"), "relev_.pdf");
        assert_eq!(safe_file_name("日本語.csv"), "_.csv");
        assert_eq!(safe_file_name("a<>|*?b.txt"), "a_b.txt");
        assert_eq!(safe_file_name(" .hidden. "), "hidden");
        let long = format!("{}.csv", "x".repeat(300));
        let s = safe_file_name(&long);
        assert_eq!(s.len(), 100);
        assert!(s.ends_with(".csv"));
        let long_unicode = format!("{}.csv", "é".repeat(300));
        assert_eq!(safe_file_name(&long_unicode), "_.csv");
    }
}
