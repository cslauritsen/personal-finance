# bank-drop

A collection point for monthly bank downloads, so budgeting works without Plaid.

- `POST /upload` takes files from an iOS Shortcut. Statement PDFs go into Papra's
  ingestion folder (no Papra API key, and it works while Papra is down). QFX, OFX, QBO and
  CSV exports are kept as raw files and parsed into SQLite.
- `POST /mcp` is a read-only MCP server (Streamable HTTP, stateless, like
  maildir-mcp-server) that lets Claude ask about accounts, coverage, transactions, totals
  and possible duplicates.
- `GET /` is a read-only web page with balances, monthly totals by category, transactions,
  a month comparison, possible duplicates and files received.

```
cargo build --release
bank-drop serve --store /srv/bank-drop --papra-dir /srv/papra/ingestion/<org id>
```

## Docker

```
echo "PAPRA_ORG_ID=<your Papra organization id>" > bank-drop/.env
docker compose -f bank-drop/compose.yaml up -d --build
```

The image runs as uid 10001 with a read-only root filesystem; the store is mounted at
`/data` and Papra's ingestion root at `/papra-ingestion`. The compose file publishes the
port on the host's loopback only (for cloudflared on the host) and sets
`BANK_DROP_BEHIND_PROXY=1`, which lets the service listen on `0.0.0.0` inside the
container without bearer tokens. `BANK_DROP_DATA` and `PAPRA_INGESTION_ROOT` override the
host paths (default `/srv/bank-drop` and `/srv/papra/ingestion`). The container health
check runs `bank-drop health`.

## macOS (launchd)

`examples/com.example.bank-drop.plist` is a LaunchAgent that starts the server at login,
waits for the drive holding the store to mount, and restarts the server if it exits.
Install the binary from the repository root, copy the plist, and edit its label and paths
(launchd does not expand `~`):

```
cargo install --path bank-drop --locked
cp bank-drop/examples/com.example.bank-drop.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.example.bank-drop.plist
bank-drop health && echo ok
```

If the binary or store is on an external drive, macOS asks to let `bank-drop` access files
on a removable volume, and the server hangs until you click Allow.

macOS remembers that answer for one signature. `cargo install` signs only with the hash of the
build, so it asks again after every rebuild. To update without that, run this in Terminal:

```
bank-drop/macos-install.sh
```

It builds, signs, installs and restarts. The first run makes a self-signed certificate, `bank-drop
local signing`, in your login keychain and signs every build with it. Click Always Allow when
`codesign` asks for the key, then Allow once more for the drive. The certificate lasts ten years
and isn't trusted for anything else. To undo it, delete it in Keychain Access.

## Commands

| Command | What it does |
| --- | --- |
| `serve` | HTTP on `127.0.0.1:1214` (`--http ADDR` to change) |
| `ingest FILE...` | Same as uploading, from the command line; good for a one-time backfill |
| `rebuild` | Re-creates `bank.db` from the store; run it after adding a CSV profile |
| `health` | Exits 0 if a running server answers `/health` |

Settings can come from flags or the environment: `BANK_DROP_STORE`, `PAPRA_INGESTION_DIR`,
`BANK_DROP_KEEP_PDFS=1` (also keep PDFs in the store), `BANK_DROP_HTTP`,
`BANK_DROP_MAX_UPLOAD_MB` (default 25), `UPLOAD_TOKEN` and `MCP_TOKEN` (optional bearer
tokens, required when binding to a non-loopback address unless `BANK_DROP_BEHIND_PROXY=1`),
`MCP_HTTP_ALLOWED_ORIGINS`, `BANK_DROP_UI_HOSTS` (see Web page).

## Store layout

Put the store on an encrypted volume; the service holds no encryption keys.

```
raw/<institution>/<acct-last4>/<sha256-12>_<name>   export files, never edited
raw/amazon/<kind>/<sha256-12>_<name>                Amazon's order, digital and refund files
unknown/                                            CSVs no profile matched yet, QIF
rejected/                                           other types, files that failed to parse
pdf/                                                PDFs, only with BANK_DROP_KEEP_PDFS or no Papra folder
pdf-sent.log                                        one line per PDF handed to Papra
bank.db                                             SQLite, rebuildable from the files above
profiles.toml                                       CSV layouts, category rules, bank and account names, and labels (examples/)
decisions.toml                                      your answers on possible duplicates (examples/)
```

The bank and account come from the file itself (OFX `<FI>`, `BANKACCTFROM`/`CCACCTFROM`;
a matching CSV profile), so uploads need no routing. Full account numbers stay in the raw
files; the database and the MCP tools only use a hash and the last four digits.

Some banks' files give a number instead of a name. To show another name, add this to
`profiles.toml`; `match` is the whole name as it appears now, ignoring case:

```
[[institution]]
match = "12345"
name = "Example Credit Union"
```

To give one account a name of your own, match it by its last 4:

```
[[account]]
match = "1234"
name = "Household checking"
# institution = "Example Credit Union"   # only if two accounts share the last 4
```

It then shows as `Household checking (1234)`. The type stays as the bank gives it.

Some sellers bill everything under one name. To tell those charges apart, name them by
payee and exact amount:

```
[[label]]
contains = "APP STORE"
amount = ["9.99", "10.99"]     # one amount, or a list when the price changes
name = "Cloud storage"
category = "Subscriptions"     # optional, wins over [[category]]
```

The first matching rule wins. A new price shows up unlabelled until you add it. Another
purchase from the same seller for the same amount gets the same name.

## Duplicates

| Case | Caught by | Result |
| --- | --- | --- |
| Same file again | SHA-256 | Ignored |
| Overlapping QFX/OFX downloads | `FITID` within the account | Merged, unless one file gives that id to two different amounts; then both stay |
| Overlapping CSV downloads | Account, date, amount, cleaned payee and its count among identical rows in the file | Merged; two real identical purchases on one day stay two |
| One account as both QFX and CSV | Same account and amount, similar payee, within 3 days | Flagged (`cross_format`) |
| Bank changed the id (pending, then posted) | Same, different `FITID` | Flagged (`id_changed`) |
| Two identical rows in one file | Same date, amount and payee | Flagged (`same_file`): a real double charge, or two purchases |

Nothing is hidden until you decide. `list_possible_duplicates` gives each pair's ids; add a
`[[decision]]` to `decisions.toml` with `verdict = "same"` (b leaves the totals) or
`"keep_both"`. Decisions are keyed on content-derived ids, so they survive `rebuild`.

For a payment that really does happen twice on one day, add an `[[always_keep]]` rule with
`contains` (payee or memo) and optionally `amount`. It settles `same_file` pairs only.

## Balances

Each OFX, QFX or QBO file's `LEDGERBAL` is stored with its date. `list_accounts` shows the
latest one and `balance_history` shows them all. They are what the bank reported, not a sum
of transactions. CSV files have none. After upgrading, run `rebuild` once to pick up the
balances in files you already uploaded.

Transfers between your own accounts (equal and opposite amounts, different accounts, within
3 days) are marked and kept out of income and spending. Rows that name each other's account
(`To Share 0007`) are paired first.

## Ledger

Every transaction becomes a double entry whose sides add up to zero. Checking and savings are
assets, cards and loans are liabilities, and categories are income or spending. The ledger is
worked out again after each import or settings change, so there is nothing in it to edit.

- A transfer between your own accounts touches no category. For payments whose other side isn't
  uploaded, set `transfer = true` on the `[[category]]`; they are then never spending.
- A category is income if more came in than went out over all your data, else spending. A refund
  lowers spending; it isn't income.
- Each account opens with the bank's reported balance less the rows up to that day.

### Shops

A card statement says only `AMAZON MKTPL`. A shop's own order export says what was bought, so
its charges go to a clearing account and each shipment moves its cost on to its items'
categories:

| | From | To |
| --- | --- | --- |
| Card charge | Card | Amazon clearing |
| Shipment | Amazon clearing | Kitchen, Apparel, ... (one split per item) |
| Refund | Kitchen | Amazon clearing, or the gift card balance |

`Amazon clearing` at zero means every charge is explained. Charges newer than the last export
show as `Amazon, not itemized yet` until you upload the next one.

For Amazon, request "Your Orders" under Account > Request Your Data, unzip it, and upload
`Order History.csv`, `Digital Content Orders.csv`, `Refund Details.csv` and
`Your Orders.Returns.1.csv`. They need no profile, only optional rules:

```
[[shop]]
name = "Amazon"
cards = { "1111" = "2222" }     # the number Amazon shows = last 4 in the bank's file
not_mine = ["3333"]             # someone else's card: listed, never counted

[shop.departments]              # Amazon's name = your category
"Health and Beauty" = "Health"

[[shop.item]]                   # by product name, wins over the department
name = "Pets"
contains = ["CAT LITTER", "DOG "]
```

Purchases from before an account's first charge there, or on a card you haven't uploaded, still
count as spending. Their other side is the equity account `Amazon, paid outside uploaded
accounts`, so your balances stay right. Upload older card files and they move to clearing.
Months from before your card files have these purchases but not the rest of your spending.

Amazon doesn't say how much of an order a gift card paid, so that is taken as what the card
charge falls short. Refunds don't name the item, so they go to the item of that order with the
matching price, or the nearest above it.

#### Costco

Costco has no export, but the browser extension
[Costco Receipt Downloader](https://github.com/harrykhh/Costco-Receipt-Downloader) saves your
warehouse receipts as JSON, which you upload as it is. The file has your membership number in it.

Each receipt is matched to the charge of the same amount, up to 7 days later, and that charge is
split by item, with savings taken off and sales tax added. There is no clearing account: a charge
without a receipt keeps its own category, and a receipt without a charge isn't counted. Each
membership has its own receipts, so upload one file per person; they add to each other.

Receipts have no departments, but they say what was taxed. Where food isn't, that sorts most of it:

```
[[shop]]
name = "Costco"

[shop.departments]
"Costco, untaxed items" = "Groceries"
"Costco, taxed items" = "General shopping"

[[shop.item]]
name = "Pets"
contains = ["DOG FOOD"]
```

Items and refunds are stored the same way for every shop. Another shop needs a reader for its
files that returns `shop::Parsed` (see `amazon.rs`) and a `[[shop]]` with its `charges`.

## MCP tools

`list_accounts`, `balance_history`, `coverage` (days covered and missing per account for a month),
`list_transactions`, `summarize`, `compare_months`, `ledger`, `ledger_entries`, `shop_spending`, `list_files`,
`list_possible_duplicates`. Prompts: `monthly_review`, `subscription_check`.

## Web page

Open <http://localhost:1214/>. It reads `/api/...`, which returns what the MCP tools return,
and it loads nothing from other sites. Untick a category to leave it out of the totals;
`Card payments` and `Account transfers` start unticked, and the choice is kept in that browser.

On the Ledger page, click an account for its entries with a running balance, and an entry for all
its sides and the file each came from.

The search box also takes an amount: `53.99` finds it in or out, `-53.99` only out, `+53.99`
only in. A transfer names its other account; follow that link to see both sides together.

The page has no login of its own, so it refuses every hostname except this computer's until
you list yours in `BANK_DROP_UI_HOSTS`. Set that only after Cloudflare Access covers the
hostname (see below). It is off when the port is open to the network with bearer tokens.

`ui/app.css` is built with Tailwind and committed, so the Rust build doesn't need Node.
After changing classes in `ui/`: `cd ui && npm ci && npm run css`.

## Papra

Turn on folder ingestion and point `--papra-dir` at your organization's folder:

```
INGESTION_FOLDER_IS_ENABLED=true
INGESTION_FOLDER_ROOT_PATH=/srv/papra/ingestion    # bank-drop writes to <root>/<org id>/
```

PDFs are written as `.<name>.partial` and then renamed. Add `**/*.partial` to
`INGESTION_FOLDER_IGNORED_PATTERNS`; setting that variable replaces Papra's defaults, so
copy the default list in as well.

## Cloudflare

Same pattern as maildir-mcp-server: bind to loopback, point cloudflared at it, and put two
Access applications on the hostname, split by path:

- `/upload`: a Service Auth policy that allows only the Shortcut's service token.
- `/mcp`: the login policy your other Claude connectors use.

For the web page, first add a third application for the whole hostname (no path) that allows
only you. Access uses the most specific path, so the two above keep their own policies and
anything else needs your login. Check in a private window that `https://<host>/` asks you to
sign in, then set `BANK_DROP_UI_HOSTS=<host>` and restart.

## iOS Shortcut

1. Receive files from the Share Sheet.
2. Repeat with each item: Get Contents of URL, `https://<host>/upload`, method POST,
   request body Form, field `file` = Repeat Item, headers `CF-Access-Client-Id` and
   `CF-Access-Client-Secret`.
3. Optional: a Choose from List of banks sent as field `institution` (a hint for CSVs).
4. Show Notification with the result; it reads like
   `nov.qfx: Card 9012 (Example Bank), 2026-11-01 to 2026-11-30: 41 new, 6 already had, 1 to review`.

## Not done yet

- Checking the `Cf-Access-Jwt-Assertion` header in the service itself (mail-indexer's
  `cf_access.rs` can be reused); today it relies on Access plus the loopback bind and
  optional bearer tokens.
- QIF parsing (files are kept in `unknown/`).
- A review page for duplicate decisions.
