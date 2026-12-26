//! `profiles.toml`: how to read each bank's CSV, and payee-to-category rules.
//!
//! ```toml
//! [[csv]]
//! name = "example-credit-union"            # shown in list_files
//! institution = "Example Credit Union"
//! account = "1234"                          # account id or its last digits
//! account_type = "checking"
//! match_header = ["Date", "Description", "Amount", "Balance"]
//! match_filename = "export_"                # optional, case-insensitive substring
//! date_column = "Date"
//! date_format = "%m/%d/%Y"                  # %Y %y %m %d, any separators
//! amount_column = "Amount"                  # or debit_column / credit_column
//! payee_column = "Description"
//! memo_column = "Memo"                      # optional
//! negate = false                            # true if the bank shows purchases as positive
//!
//! [[category]]
//! name = "Groceries"
//! contains = ["KROGER", "GIANT EAGLE", "MARCS"]   # case-insensitive, on the payee
//!
//! [[institution]]
//! match = "12345"                           # the whole name as the bank's files give it
//! name = "Example Credit Union"             # what to show instead
//! ```

use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles {
    #[serde(default)]
    pub csv: Vec<CsvProfile>,
    #[serde(default)]
    pub category: Vec<CategoryRule>,
    #[serde(default)]
    pub institution: Vec<InstitutionRule>,
}

/// Shows a bank under another name, for banks whose files only give a number.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstitutionRule {
    #[serde(rename = "match")]
    pub from: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CsvProfile {
    pub name: String,
    pub institution: String,
    pub account: String,
    #[serde(default = "default_account_type")]
    pub account_type: String,
    /// Column names that must all appear in the header row (case-insensitive, trimmed).
    pub match_header: Vec<String>,
    /// Optional case-insensitive substring the file name must contain.
    pub match_filename: Option<String>,
    pub date_column: String,
    #[serde(default = "default_date_format")]
    pub date_format: String,
    /// One signed amount column...
    pub amount_column: Option<String>,
    /// ...or separate columns for money out and money in (both shown as positive numbers).
    pub debit_column: Option<String>,
    pub credit_column: Option<String>,
    pub payee_column: String,
    pub memo_column: Option<String>,
    /// Flip the sign of `amount_column`, for banks that show purchases as positive.
    #[serde(default)]
    pub negate: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CategoryRule {
    pub name: String,
    pub contains: Vec<String>,
}

fn default_account_type() -> String {
    "checking".into()
}

fn default_date_format() -> String {
    "%m/%d/%Y".into()
}

impl Profiles {
    /// Reads the file; a missing file means no profiles and no rules.
    pub fn load(path: &Path) -> Result<Profiles, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Profiles::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let p: Profiles = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        for c in &p.csv {
            if c.amount_column.is_none() && c.debit_column.is_none() && c.credit_column.is_none() {
                return Err(format!(
                    "{}: profile {:?} needs amount_column or debit_column/credit_column",
                    path.display(),
                    c.name
                ));
            }
        }
        for r in &p.institution {
            if r.from.trim().is_empty() || r.name.trim().is_empty() {
                return Err(format!(
                    "{}: institution needs both match and name",
                    path.display()
                ));
            }
        }
        Ok(p)
    }

    /// The name to show for a bank, if a rule renames it.
    pub fn institution_name(&self, institution: &str) -> Option<&str> {
        let i = institution.trim().to_lowercase();
        self.institution
            .iter()
            .find(|r| r.from.trim().to_lowercase() == i)
            .map(|r| r.name.trim())
    }

    /// First rule whose words appear in the payee, else `Uncategorized`.
    pub fn category_for(&self, payee: &str) -> String {
        let p = payee.to_uppercase();
        self.category
            .iter()
            .find(|r| {
                r.contains
                    .iter()
                    .any(|w| !w.is_empty() && p.contains(&w.to_uppercase()))
            })
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "Uncategorized".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_and_categorizes() {
        let p: Profiles = toml::from_str(
            r#"
            [[csv]]
            name = "cu"
            institution = "Example CU"
            account = "1234"
            match_header = ["Date", "Description", "Amount"]
            date_column = "Date"
            amount_column = "Amount"
            payee_column = "Description"

            [[category]]
            name = "Groceries"
            contains = ["kroger"]
            "#,
        )
        .unwrap();
        assert_eq!(p.csv[0].account_type, "checking");
        assert_eq!(p.csv[0].date_format, "%m/%d/%Y");
        assert_eq!(p.category_for("KROGER #512"), "Groceries");
        assert_eq!(p.category_for("SHELL OIL"), "Uncategorized");
    }
}
