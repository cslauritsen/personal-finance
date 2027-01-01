//! Receiving files: where each upload goes, and rebuilding the database from the store.
//!
//! Store layout (all under the store root, which should sit on an encrypted volume):
//!
//! ```text
//! raw/<institution>/<acct-last4>/<sha256-12>_<name>   export files, never edited
//! raw/amazon/<kind>/<sha256-12>_<name>                Amazon's order, digital and refund files
//! raw/costco/receipts/<sha256-12>_<name>             Costco receipts
//! unknown/<sha256-12>_<name>                          exports no CSV profile matched yet, QIF
//! rejected/<sha256-12>_<name>                         other types, and exports that failed to parse
//! pdf/<sha256-12>_<name>                              PDFs, only with --keep-pdfs or no Papra folder
//! pdf-sent.log                                        one line per PDF handed to Papra
//! bank.db                                             SQLite, rebuildable
//! profiles.toml, decisions.toml                       yours to edit
//! ```

use crate::db::{self, Db, Decisions, ImportStats};
use crate::model::ParsedFile;
use crate::profiles::Profiles;
use crate::{amazon, costco, csvparse, multipart, ofx, shop};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct Config {
    pub root: PathBuf,
    /// Papra's ingestion folder for your organization: `<INGESTION_FOLDER_ROOT_PATH>/<org id>`.
    pub papra_dir: Option<PathBuf>,
    /// Keep a copy of each PDF in the store as well.
    pub keep_pdfs: bool,
}

pub struct App {
    pub cfg: Config,
    pub db: Db,
    pub profiles: Profiles,
    decisions: Decisions,
    /// Modification times of profiles.toml and decisions.toml when last loaded.
    seen: (Option<SystemTime>, Option<SystemTime>),
    /// Problems with the config files, shown by list_files and the upload reply.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Pdf,
    Ofx,
    Csv,
    Json,
    Qif,
    Other,
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "unknown".into()
    } else {
        out
    }
}

fn classify(name: &str, data: &[u8]) -> Kind {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if data.starts_with(b"%PDF") || ext == "pdf" {
        return Kind::Pdf;
    }
    match ext.as_str() {
        "ofx" | "qfx" | "qbo" => Kind::Ofx,
        "qif" => Kind::Qif,
        "csv" => Kind::Csv,
        "json" => Kind::Json,
        _ if ofx::looks_like_ofx(data) => Kind::Ofx,
        _ => Kind::Other,
    }
}

/// Writes `data` to `dest` under a temporary name first, so a watcher (Papra) never sees
/// half a file. The temporary name ends in `.partial`: add `**/*.partial` to Papra's
/// `INGESTION_FOLDER_IGNORED_PATTERNS`.
fn write_atomic(dest: &Path, data: &[u8]) -> Result<(), String> {
    let dir = dest.parent().ok_or("no parent directory")?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload");
    let tmp = dir.join(format!(".{name}.partial"));
    let mut f = fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    drop(f);
    fs::rename(&tmp, dest).map_err(|e| format!("{}: {e}", dest.display()))
}

/// A path under `dir` that doesn't exist yet: `name`, else `name` with a counter.
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    (1..)
        .map(|i| dir.join(format!("{stem}-{i}{ext}")))
        .find(|p| !p.exists())
        .expect("some free name")
}

impl App {
    pub fn open(cfg: Config) -> Result<App, String> {
        fs::create_dir_all(&cfg.root).map_err(|e| format!("{}: {e}", cfg.root.display()))?;
        if let Some(p) = &cfg.papra_dir
            && !p.is_dir()
        {
            return Err(format!(
                "Papra ingestion folder {} does not exist",
                p.display()
            ));
        }
        let db = Db::open(&cfg.root.join("bank.db"))?;
        let mut app = App {
            cfg,
            db,
            profiles: Profiles::default(),
            decisions: Decisions::default(),
            seen: (None, None),
            warnings: Vec::new(),
        };
        app.reload(true)?;
        Ok(app)
    }

    fn profiles_path(&self) -> PathBuf {
        self.cfg.root.join("profiles.toml")
    }

    fn decisions_path(&self) -> PathBuf {
        self.cfg.root.join("decisions.toml")
    }

    /// Re-reads profiles.toml and decisions.toml if they changed (or `force`), then
    /// re-applies categories, decisions and transfers. A broken file keeps the last good
    /// version and is reported in `warnings`.
    pub fn reload(&mut self, force: bool) -> Result<(), String> {
        let now = (mtime(&self.profiles_path()), mtime(&self.decisions_path()));
        if !force && now == self.seen {
            return Ok(());
        }
        self.seen = now;
        self.warnings.clear();
        match Profiles::load(&self.profiles_path()) {
            Ok(p) => self.profiles = p,
            Err(e) => self.warnings.push(e),
        }
        match Decisions::load(&self.decisions_path()) {
            Ok(d) => self.decisions = d,
            Err(e) => self.warnings.push(e),
        }
        let w = self.db.refresh(&self.profiles, &self.decisions)?;
        self.warnings.extend(w);
        Ok(())
    }

    /// Handles one uploaded file and returns a one-line summary for the Shortcut's
    /// notification. `hint` is the institution picked in the Shortcut, used for CSVs.
    pub fn receive(
        &mut self,
        name: &str,
        data: &[u8],
        hint: Option<&str>,
    ) -> Result<String, String> {
        self.reload(false)?;
        let name = multipart::safe_file_name(name);
        let sha = db::sha256_hex(data);
        if let Some((old_name, status, when)) = self.db.file_by_sha(&sha)? {
            return Ok(format!(
                "{name}: already had this file (as {old_name}, {status}, {})",
                &when[..10.min(when.len())]
            ));
        }
        let stored = format!("{}_{name}", &sha[..12]);
        let received_at = db::now_rfc3339();
        match classify(&name, data) {
            Kind::Pdf => self.receive_pdf(&name, &stored, &sha, data, &received_at),
            Kind::Ofx => match ofx::parse(data) {
                Ok(parsed) => {
                    self.store_parsed(&name, &stored, &sha, data, &received_at, "ofx", parsed)
                }
                Err(e) => self.park(
                    &name,
                    &stored,
                    &sha,
                    data,
                    &received_at,
                    "ofx",
                    "rejected",
                    "error",
                    &e,
                ),
            },
            Kind::Csv => {
                let profile =
                    csvparse::match_profile(data, &name, &self.profiles.csv, hint).cloned();
                match profile {
                    None if let Some(kind) = amazon::detect(data) => {
                        let parsed = amazon::parse(data, kind).map(|p| (p, Vec::new()));
                        let dir = format!("amazon/{}", kind.dir());
                        let place = (amazon::SHOP, dir.as_str(), "csv");
                        self.receive_shop(&name, &stored, &sha, data, &received_at, place, parsed)
                    }
                    None => self.park(
                        &name,
                        &stored,
                        &sha,
                        data,
                        &received_at,
                        "csv",
                        "unknown",
                        "unknown",
                        "no CSV profile matched; add one to profiles.toml, then run rebuild",
                    ),
                    Some(p) => match csvparse::parse(data, &p) {
                        Ok(parsed) => self.store_parsed(
                            &name,
                            &stored,
                            &sha,
                            data,
                            &received_at,
                            "csv",
                            parsed,
                        ),
                        Err(e) => self.park(
                            &name,
                            &stored,
                            &sha,
                            data,
                            &received_at,
                            "csv",
                            "rejected",
                            "error",
                            &format!("profile {}: {e}", p.name),
                        ),
                    },
                }
            }
            Kind::Json if costco::detect(data) => {
                let place = (costco::SHOP, "costco/receipts", "json");
                let parsed = costco::parse(data);
                self.receive_shop(&name, &stored, &sha, data, &received_at, place, parsed)
            }
            Kind::Qif => self.park(
                &name,
                &stored,
                &sha,
                data,
                &received_at,
                "qif",
                "unknown",
                "unknown",
                "QIF is kept but not parsed yet; QFX or CSV from the same bank works better",
            ),
            Kind::Json | Kind::Other => self.park(
                &name,
                &stored,
                &sha,
                data,
                &received_at,
                "other",
                "rejected",
                "rejected",
                "not a type I take (PDF, QFX, OFX, QBO, CSV, QIF, or Costco receipts in JSON)",
            ),
        }
    }

    /// Stores a shop's file; `dir` is its place under `raw`.
    #[allow(clippy::too_many_arguments)]
    fn receive_shop(
        &mut self,
        name: &str,
        stored: &str,
        sha: &str,
        data: &[u8],
        at: &str,
        (shop, dir, file_kind): (&str, &str, &str),
        parsed: Result<(shop::Parsed, Vec<String>), String>,
    ) -> Result<String, String> {
        let (parsed, notes) = match parsed {
            Ok(p) => p,
            Err(e) => {
                return self.park(
                    name, stored, sha, data, at, file_kind, "rejected", "error", &e,
                );
            }
        };
        let p = free_path(&self.cfg.root.join("raw").join(dir), stored);
        write_atomic(&p, data)?;
        let rel = self.rel(&p);
        let notes = notes.join("; ");
        let detail = (!notes.is_empty()).then_some(notes.as_str());
        let file_id = self
            .db
            .add_file(sha, name, Some(&rel), file_kind, "parsed", detail, at)?;
        let (n, first, last) = shop::import(&mut self.db.conn, file_id, shop, &parsed)?;
        self.reload(true)?;
        let what = dir.rsplit('/').next().unwrap_or(dir);
        let mut line = format!("{name}: {shop} {what}, {first} to {last}: {n} rows");
        if let Some(d) = detail {
            line += &format!(" ({d})");
        }
        Ok(line)
    }

    fn receive_pdf(
        &mut self,
        name: &str,
        stored: &str,
        sha: &str,
        data: &[u8],
        at: &str,
    ) -> Result<String, String> {
        let mut kept = None;
        if self.cfg.keep_pdfs || self.cfg.papra_dir.is_none() {
            let p = free_path(&self.cfg.root.join("pdf"), stored);
            write_atomic(&p, data)?;
            kept = Some(p);
        }
        let (status, msg) = match &self.cfg.papra_dir {
            Some(dir) => {
                write_atomic(&free_path(dir, name), data)?;
                self.log_pdf(sha, name, at)?;
                ("sent_to_papra", format!("{name}: sent to Papra"))
            }
            None => (
                "held",
                format!("{name}: kept in the store (no Papra folder configured)"),
            ),
        };
        let rel = kept.as_deref().map(|p| self.rel(p));
        self.db
            .add_file(sha, name, rel.as_deref(), "pdf", status, None, at)?;
        Ok(msg)
    }

    fn log_pdf(&self, sha: &str, name: &str, at: &str) -> Result<(), String> {
        let p = self.cfg.root.join("pdf-sent.log");
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        writeln!(f, "{sha}\t{at}\t{name}").map_err(|e| format!("{}: {e}", p.display()))
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.cfg.root)
            .unwrap_or(p)
            .display()
            .to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn park(
        &mut self,
        name: &str,
        stored: &str,
        sha: &str,
        data: &[u8],
        at: &str,
        kind: &str,
        dir: &str,
        status: &str,
        detail: &str,
    ) -> Result<String, String> {
        let p = free_path(&self.cfg.root.join(dir), stored);
        write_atomic(&p, data)?;
        let rel = self.rel(&p);
        self.db
            .add_file(sha, name, Some(&rel), kind, status, Some(detail), at)?;
        Ok(format!("{name}: {detail}"))
    }

    #[allow(clippy::too_many_arguments)]
    fn store_parsed(
        &mut self,
        name: &str,
        stored: &str,
        sha: &str,
        data: &[u8],
        at: &str,
        kind: &str,
        parsed: ParsedFile,
    ) -> Result<String, String> {
        let dir = self.raw_dir(&parsed);
        let p = free_path(&dir, stored);
        write_atomic(&p, data)?;
        let rel = self.rel(&p);
        let file_id = self
            .db
            .add_file(sha, name, Some(&rel), kind, "parsed", None, at)?;
        let mut stats = self.db.import(file_id, &parsed, &self.profiles)?;
        self.reload(true)?;
        // Leave out pairs that decisions.toml already settles.
        stats.flagged = self.db.waiting_pairs(file_id)?;
        Ok(summary(name, &stats))
    }

    fn raw_dir(&self, parsed: &ParsedFile) -> PathBuf {
        let base = self.cfg.root.join("raw");
        match parsed.accounts.as_slice() {
            [one] => base.join(slug(&one.key.institution)).join(one.key.last4()),
            [first, ..] => base.join(slug(&first.key.institution)).join("multi"),
            [] => base.join("empty"),
        }
    }

    /// Rebuilds bank.db from the store: re-reads every raw and unknown export (an unknown
    /// CSV that a profile now matches is moved into raw/) and pdf-sent.log, then re-applies
    /// decisions.toml. The old database is kept as bank.db.bak.
    pub fn rebuild(cfg: Config) -> Result<String, String> {
        let db_path = cfg.root.join("bank.db");
        if db_path.exists() {
            fs::rename(&db_path, cfg.root.join("bank.db.bak")).map_err(|e| e.to_string())?;
            for ext in ["-wal", "-shm"] {
                let _ = fs::remove_file(cfg.root.join(format!("bank.db{ext}")));
            }
        }
        let root = cfg.root.clone();
        let mut app = App::open(cfg)?;
        let mut files = Vec::new();
        for dir in ["raw", "unknown"] {
            collect(&root.join(dir), &mut files);
        }
        // Oldest first, so ids and "already had" follow the order files arrived in.
        files.sort_by_key(|p| (mtime(p), p.clone()));
        let mut lines = Vec::new();
        for p in files {
            let data = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let original = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.split_once('_').map_or(n, |(_, rest)| rest).to_string())
                .unwrap_or_else(|| "upload".into());
            // Moved out of the way so receive() can store it in its proper place again.
            fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            match app.receive(&original, &data, None) {
                Ok(line) => lines.push(line),
                Err(e) => {
                    // Put it back untouched before giving up.
                    let _ = fs::write(&p, &data);
                    return Err(format!("{}: {e}", p.display()));
                }
            }
        }
        if let Ok(log) = fs::read_to_string(root.join("pdf-sent.log")) {
            for l in log.lines() {
                let mut it = l.splitn(3, '\t');
                if let (Some(sha), Some(at), Some(name)) = (it.next(), it.next(), it.next())
                    && app.db.file_by_sha(sha)?.is_none()
                {
                    app.db
                        .add_file(sha, name, None, "pdf", "sent_to_papra", None, at)?;
                }
            }
        }
        app.reload(true)?;
        lines.extend(app.warnings.iter().map(|w| format!("warning: {w}")));
        Ok(lines.join("\n"))
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let hidden = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'));
        if hidden {
            continue;
        }
        if p.is_dir() {
            collect(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn summary(name: &str, s: &ImportStats) -> String {
    let accounts: Vec<String> = s
        .accounts
        .iter()
        .map(|(label, a, b)| format!("{label}, {a} to {b}"))
        .collect();
    let mut line = format!(
        "{name}: {}: {} new, {} already had",
        if accounts.is_empty() {
            "no transactions".to_string()
        } else {
            accounts.join("; ")
        },
        s.new,
        s.already_had
    );
    if s.flagged > 0 {
        line.push_str(&format!(", {} to review", s.flagged));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFX: &str = "OFXHEADER:100\nDATA:OFXSGML\nVERSION:102\n\n<OFX>\n<SIGNONMSGSRSV1><SONRS><FI><ORG>Example Bank<FID>1234</FI></SONRS></SIGNONMSGSRSV1>\n<BANKMSGSRSV1><STMTTRNRS><STMTRS><CURDEF>USD\n<BANKACCTFROM><BANKID>011000015<ACCTID>000123456789<ACCTTYPE>CHECKING</BANKACCTFROM>\n<BANKTRANLIST><DTSTART>20261101<DTEND>20261130\n<STMTTRN><TRNTYPE>DEBIT<DTPOSTED>20261103<TRNAMT>-12.00<FITID>A1<NAME>SHELL OIL</STMTTRN>\n<STMTTRN><TRNTYPE>DEBIT<DTPOSTED>20261104<TRNAMT>-5.00<FITID>A2<NAME>KROGER</STMTTRN>\n</BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>\n";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bank-drop-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn routes_uploads_and_rebuilds() {
        let root = tmp("routes");
        let papra = root.join("papra");
        fs::create_dir_all(&papra).unwrap();
        let cfg = || Config {
            root: root.join("store"),
            papra_dir: Some(papra.clone()),
            keep_pdfs: false,
        };
        let mut app = App::open(cfg()).unwrap();

        let r = app.receive("nov.qfx", OFX.as_bytes(), None).unwrap();
        assert!(
            r.contains(
                "Checking 6789 (Example Bank), 2026-11-01 to 2026-11-30: 2 new, 0 already had"
            ),
            "{r}"
        );
        let r = app.receive("nov.qfx", OFX.as_bytes(), None).unwrap();
        assert!(r.contains("already had this file"), "{r}");

        let r = app
            .receive("statement.pdf", b"%PDF-1.7 fake", None)
            .unwrap();
        assert_eq!(r, "statement.pdf: sent to Papra");
        assert!(papra.join("statement.pdf").exists());
        assert!(!papra.join(".statement.pdf.partial").exists());

        let r = app
            .receive(
                "export.csv",
                b"Date,Description,Amount\n11/05/2026,COFFEE,-4.50\n",
                None,
            )
            .unwrap();
        assert!(r.contains("no CSV profile matched"), "{r}");
        let r = app.receive("notes.txt", b"hello", None).unwrap();
        assert!(r.contains("not a type I take"), "{r}");

        // A profile appears; rebuild picks up the CSV from unknown/.
        fs::write(
            root.join("store/profiles.toml"),
            "[[csv]]\nname = \"cu\"\ninstitution = \"Example CU\"\naccount = \"000999998888\"\nmatch_header = [\"Date\", \"Description\", \"Amount\"]\ndate_column = \"Date\"\namount_column = \"Amount\"\npayee_column = \"Description\"\n\n[[category]]\nname = \"Coffee\"\ncontains = [\"coffee\"]\n",
        )
        .unwrap();
        drop(app);
        let out = App::rebuild(cfg()).unwrap();
        assert!(out.contains("Checking 8888 (Example CU)"), "{out}");
        let app = App::open(cfg()).unwrap();
        let n: i64 = app
            .db
            .conn
            .query_row("SELECT COUNT(*) FROM txns", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        let cat: String = app
            .db
            .conn
            .query_row(
                "SELECT category FROM txns WHERE payee = 'COFFEE'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cat, "Coffee");
        let pdfs: i64 = app
            .db
            .conn
            .query_row("SELECT COUNT(*) FROM files WHERE kind = 'pdf'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pdfs, 1);
        assert!(
            fs::read_dir(root.join("store/unknown"))
                .unwrap()
                .next()
                .is_none()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn renames_institutions() {
        let root = tmp("rename");
        let cfg = || Config {
            root: root.clone(),
            papra_dir: None,
            keep_pdfs: false,
        };
        let profiles = root.join("profiles.toml");
        let name = |app: &App| -> String {
            app.db
                .conn
                .query_row("SELECT institution FROM accounts", [], |r| r.get(0))
                .unwrap()
        };
        let mut app = App::open(cfg()).unwrap();
        app.receive("nov.qfx", OFX.as_bytes(), None).unwrap();
        assert_eq!(name(&app), "Example Bank");

        // Matches the whole name, ignoring case.
        fs::write(
            &profiles,
            "[[institution]]\nmatch = \"example bank\"\nname = \"My CU\"\n",
        )
        .unwrap();
        app.reload(true).unwrap();
        assert_eq!(name(&app), "My CU");

        // Another file for the account lands on the same, still renamed, account.
        let later = OFX.replace("<FITID>A1", "<FITID>B1");
        let r = app.receive("dec.qfx", later.as_bytes(), None).unwrap();
        assert!(r.contains("(My CU)") && r.contains("1 new"), "{r}");
        assert_eq!(name(&app), "My CU");

        // The rule survives a rebuild, and removing it brings the bank's own name back.
        drop(app);
        App::rebuild(cfg()).unwrap();
        let mut app = App::open(cfg()).unwrap();
        assert_eq!(name(&app), "My CU");
        fs::write(&profiles, "").unwrap();
        app.reload(true).unwrap();
        assert_eq!(name(&app), "Example Bank");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classifies() {
        assert_eq!(classify("a.PDF", b"x"), Kind::Pdf);
        assert_eq!(classify("a.bin", b"%PDF-1.4"), Kind::Pdf);
        assert_eq!(classify("a.QBO", b""), Kind::Ofx);
        assert_eq!(classify("download", OFX.as_bytes()), Kind::Ofx);
        assert_eq!(classify("a.csv", b""), Kind::Csv);
        assert_eq!(classify("a.exe", b"MZ"), Kind::Other);
        assert_eq!(slug("Example Bank, N.A."), "example-bank-n-a");
    }
}
