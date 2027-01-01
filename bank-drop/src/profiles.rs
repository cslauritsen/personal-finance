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
//!
//! [[account]]
//! match = "1234"                            # last 4, as the account is shown now
//! institution = "Example Credit Union"      # optional, if two accounts share the last 4
//! name = "Household checking"               # shown instead of type and bank
//!
//! [[label]]
//! contains = "APP STORE"                    # case-insensitive, on the payee
//! amount = ["9.99", "10.99"]                # exact, sign ignored; one or a list
//! name = "Cloud storage"                    # shown with the payee
//! category = "Subscriptions"                # optional, wins over [[category]]//!
//! [[shop]]                                  # itemizes a shop's charges; see ShopRules
//! name = "Amazon"
//! not_mine = ["3333"]
//! ```

use crate::model::parse_amount_cents;
use serde::Deserialize;
use std::collections::HashMap;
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
    #[serde(default)]
    pub account: Vec<AccountRule>,
    #[serde(default)]
    pub label: Vec<LabelRule>,
    #[serde(default)]
    pub shop: Vec<ShopRules>,
}

/// How a shop's order export meets the card charges. See `ledger`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ShopRules {
    /// As its reader calls it: `Amazon`.
    pub name: String,
    /// Card number as the shop shows it, to the last 4 its bank file has, when they differ.
    #[serde(default)]
    pub cards: HashMap<String, String>,
    /// Cards other people pay with: their orders are listed but never counted.
    #[serde(default)]
    pub not_mine: Vec<String>,
    /// Payees whose charges the export explains, and exceptions to them.
    #[serde(default)]
    pub charges: Vec<String>,
    #[serde(default)]
    pub not_charges: Vec<String>,
    /// The shop's department to your category; others keep the shop's name for it.
    #[serde(default)]
    pub departments: HashMap<String, String>,
    /// By product name; wins over the department.
    #[serde(default)]
    pub item: Vec<CategoryRule>,
}

impl ShopRules {
    /// Whether each receipt is matched to its own charge. Otherwise the shop's export is taken
    /// to explain every charge in the days it covers.
    pub fn by_receipt(&self) -> bool {
        self.name == crate::costco::SHOP
    }

    /// The payees of shops with a reader are known; others name theirs in `charges`.
    fn known(name: &str) -> Self {
        ShopRules {
            name: name.into(),
            ..Default::default()
        }
        .with_defaults()
    }

    fn with_defaults(mut self) -> Self {
        if self.name == crate::amazon::SHOP {
            let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect();
            if self.charges.is_empty() {
                self.charges = v(&["AMAZON", "AMZN", "AUDIBLE", "KINDLE SVCS", "PRIME VIDEO"]);
            }
            if self.not_charges.is_empty() {
                self.not_charges = v(&["AMAZON WEB SERVICES"]);
            }
        }
        // Not its gas stations, which print no receipt here.
        if self.name == crate::costco::SHOP && self.charges.is_empty() {
            self.charges = vec!["COSTCO WHSE".into()];
        }
        self
    }

    pub fn is_charge(&self, payee: &str) -> bool {
        let p = payee.to_uppercase();
        let any = |v: &[String]| {
            v.iter()
                .any(|w| !w.trim().is_empty() && p.contains(&w.trim().to_uppercase()))
        };
        any(&self.charges) && !any(&self.not_charges)
    }

    pub fn category_for(&self, product: &str, department: &str) -> String {
        if let Some(c) = first_match(&self.item, product) {
            return c.to_string();
        }
        match self.departments.get(department) {
            Some(c) => c.trim().to_string(),
            None if department.is_empty() => format!("{}, other", self.name),
            None => department.to_string(),
        }
    }
}

/// First rule with a word that appears in the text.
fn first_match<'a>(rules: &'a [CategoryRule], text: &str) -> Option<&'a str> {
    let t = text.to_uppercase();
    rules
        .iter()
        .find(|r| {
            r.contains
                .iter()
                .any(|w| !w.is_empty() && t.contains(&w.to_uppercase()))
        })
        .map(|r| r.name.as_str())
}

/// Shows one account under a name of the owner's choosing.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AccountRule {
    /// Last 4 characters of the account number.
    #[serde(rename = "match")]
    pub last4: String,
    /// The bank as shown (after `[[institution]]`), when the last 4 aren't enough.
    #[serde(default)]
    pub institution: Option<String>,
    pub name: String,
}

/// Names a charge by payee and exact amount, for sellers who bill everything under one name.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LabelRule {
    pub contains: String,
    pub amount: Amounts,
    pub name: String,
    #[serde(default)]
    pub category: Option<String>,
}

/// One amount, or several when the price has changed.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Amounts {
    One(String),
    Many(Vec<String>),
}

impl LabelRule {
    fn amounts(&self) -> &[String] {
        match &self.amount {
            Amounts::One(a) => std::slice::from_ref(a),
            Amounts::Many(v) => v,
        }
    }

    fn matches(&self, payee_upper: &str, cents: i64) -> bool {
        payee_upper.contains(&self.contains.trim().to_uppercase())
            && self
                .amounts()
                .iter()
                .any(|a| parse_amount_cents(a).is_ok_and(|x| x.abs() == cents.abs()))
    }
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
    /// Money moving between your own accounts, such as card payments: never spending or
    /// income, even when the other account's file is missing.
    #[serde(default)]
    pub transfer: bool,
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
        for r in &p.shop {
            if r.name.trim().is_empty() {
                return Err(format!("{}: shop needs a name", path.display()));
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
        for r in &p.account {
            if r.last4.trim().is_empty() || r.name.trim().is_empty() {
                return Err(format!(
                    "{}: account needs both match and name",
                    path.display()
                ));
            }
        }
        for r in &p.label {
            let bad = |why: String| Err(format!("{}: label {:?}: {why}", path.display(), r.name));
            if r.name.trim().is_empty() || r.contains.trim().is_empty() || r.amounts().is_empty() {
                return bad("needs contains, amount and name".into());
            }
            if r.category.as_ref().is_some_and(|c| c.trim().is_empty()) {
                return bad("category is empty".into());
            }
            for a in r.amounts() {
                if let Err(e) = parse_amount_cents(a) {
                    return bad(e);
                }
            }
        }
        Ok(p)
    }

    /// Rules for every shop; those with a reader work without any.
    pub fn shops(&self) -> Vec<ShopRules> {
        let mut v: Vec<ShopRules> = self
            .shop
            .iter()
            .cloned()
            .map(ShopRules::with_defaults)
            .collect();
        for name in [crate::amazon::SHOP, crate::costco::SHOP] {
            if !v.iter().any(|r| r.name == name) {
                v.push(ShopRules::known(name));
            }
        }
        v
    }

    /// The name to show for a bank, if a rule renames it.
    pub fn institution_name(&self, institution: &str) -> Option<&str> {
        let i = institution.trim().to_lowercase();
        self.institution
            .iter()
            .find(|r| r.from.trim().to_lowercase() == i)
            .map(|r| r.name.trim())
    }

    /// The owner's name for an account, if a rule gives one. First match wins.
    pub fn account_name(&self, institution: &str, last4: &str) -> Option<&str> {
        let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
        self.account
            .iter()
            .find(|r| {
                same(&r.last4, last4)
                    && r.institution
                        .as_deref()
                        .is_none_or(|i| same(i, institution))
            })
            .map(|r| r.name.trim())
    }

    /// First label rule that fits the payee and amount.
    pub fn label_for(&self, payee: &str, cents: i64) -> Option<&LabelRule> {
        if self.label.is_empty() {
            return None;
        }
        let p = payee.to_uppercase();
        self.label.iter().find(|r| r.matches(&p, cents))
    }

    /// First rule whose words appear in the payee, else `Uncategorized`.
    pub fn category_for(&self, payee: &str) -> String {
        first_match(&self.category, payee)
            .unwrap_or("Uncategorized")
            .to_string()
    }

    pub fn is_transfer_category(&self, name: &str) -> bool {
        self.category.iter().any(|r| r.transfer && r.name == name)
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

    #[test]
    fn account_names() {
        let p: Profiles = toml::from_str(
            r#"
            [[account]]
            match = "1111"
            institution = "Bank A"
            name = "Travel card"
            [[account]]
            match = "AAdf"
            name = "Phone card"
            "#,
        )
        .unwrap();
        assert_eq!(p.account_name("bank a", "1111"), Some("Travel card"));
        assert_eq!(p.account_name("Bank B", "1111"), None);
        assert_eq!(p.account_name("Any", "aadf"), Some("Phone card"));
        assert_eq!(p.account_name("Any", "111"), None);
    }

    #[test]
    fn labels_need_payee_and_exact_amount() {
        let p: Profiles = toml::from_str(
            r#"
            [[label]]
            contains = "app store"
            amount = ["9.99", "10.99"]
            name = "Cloud storage"
            category = "Subscriptions"
            [[label]]
            contains = "app store"
            amount = "5"
            name = "Game"
            "#,
        )
        .unwrap();
        let name = |payee, cents| p.label_for(payee, cents).map(|r| r.name.as_str());
        assert_eq!(name("APP STORE CA", -999), Some("Cloud storage"));
        assert_eq!(name("APP STORE CA", -1099), Some("Cloud storage"));
        assert_eq!(name("APP STORE CA", -500), Some("Game"));
        assert_eq!(name("APP STORE CA", -1000), None);
        assert_eq!(name("OTHER", -999), None);
    }

    #[test]
    fn bad_labels_are_refused() {
        let path = std::env::temp_dir().join(format!("bank-drop-label-{}", std::process::id()));
        let load = |amount: &str, contains: &str| {
            let t =
                format!("[[label]]\ncontains = \"{contains}\"\namount = {amount}\nname = \"X\"\n");
            std::fs::write(&path, t).unwrap();
            Profiles::load(&path)
        };
        assert!(load("\"9.99\"", "A").is_ok());
        assert!(load("\"abc\"", "A").is_err());
        assert!(load("[]", "A").is_err());
        assert!(load("\"9.99\"", " ").is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn example_file_loads() {
        let p: Profiles = toml::from_str(include_str!("../examples/profiles.toml")).unwrap();
        assert!(p.is_transfer_category("Card payments"));
        let shops = p.shops();
        assert_eq!(shops.len(), 2);
        assert!(shops[0].is_charge("AMAZON MKTPL*X"));
        assert!(!shops[0].is_charge("AMAZON WEB SERVICES"));
        assert_eq!(shops[0].category_for("Cat litter 40 lb", "Misc."), "Pets");
        assert_eq!(shops[0].category_for("Soap", "Health and Beauty"), "Health");
        assert_eq!(shops[0].category_for("Thing", ""), "Amazon, other");
        assert!(shops[1].by_receipt() && shops[1].is_charge("COSTCO WHSE #1"));
        assert!(!shops[1].is_charge("COSTCO GAS #1"));
        let costco = |product: &str| shops[1].category_for(product, crate::costco::UNTAXED);
        assert_eq!(costco("RICE"), "Groceries");
        assert_eq!(costco("KS DOG FOOD"), "Pets");
    }
}
