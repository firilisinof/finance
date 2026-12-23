# Finance

Finance imports personal bank data into SQLite and reconciles it with an editable Google Sheets budget. Amounts use signed integer cents. EUR and BRL stay separate. Imports request account information only.

## Try it locally

The example uses synthetic data and needs no credentials. Copy it to a private directory so Finance creates the database there, next to the configuration file.

```sh
nix develop
dir="$(mktemp -d)"
cp examples/fixture.toml examples/sample.json "$dir/"
cargo run --locked -- --config "$dir/fixture.toml" sync --since 2026-03-01
cargo run --locked -- --config "$dir/fixture.toml" transactions --json
```

Run `nix build` to build the package or `nix flake check` to check the flake and run the tests. The [contributing guide](CONTRIBUTING.md) covers development checks and test conventions. The [architecture guide](docs/architecture.md) explains how the modules fit together.

## Commands

| Command | Purpose | Needs a sync today | Can change or send |
|---|---|---|---|
| `sync [--since DATE]` | Refresh bank history from every configured provider | no | SQLite |
| `status`, `connections` | Readiness and last refresh per source | no | no |
| `balances`, `transactions [--since DATE]`, `bills [--open]` | Cached bank data in minor units | no | no |
| `reconcile [--month DATE] [--dry-run \| --apply]` | Compare one month with the sheet | yes | sheet and local matches with `--apply` |
| `estimate --date DATE --amount CENTS --currency CODE --description TEXT [--apply]` | Add one planned row | no | sheet with `--apply` |
| `agent [--context FILE] [--apply] [--notify \| --review-month DATE]` | Run a fresh Codex review and validate the reply | yes | sheet and matches with `--apply`, Telegram with `--notify` |
| `review` | Read the last saved report and any question | no | no |
| `execute --cash [--apply]` | Accept one user-reported cash expense from an interactive agent on stdin | no | sheet and recovery record with `--apply` |
| `propose [--month DATE \| --review-month DATE] --json` | Daily proposal, single-month inspection or a historical proposal | yes | no |
| `recover [--month DATE] [--apply] [--confirm-finished]` | Check an interrupted batch against the workbook | no | local history with `--apply` |
| `reopen-match --snapshot HASH --month DATE --conflict INDEX [--apply]` | Return one conflicting match to review | yes | local history with `--apply` |
| `execute --decisions FILE [--apply] [--notify \| --review-month DATE]` | Check an agent reply against a fresh snapshot | yes | sheet and matches with `--apply`, Telegram with `--notify` |
| `daily [--apply] [--notify]` | Check all loaded months, forecast and summarize | yes | sheet and local matches with `--apply`, Telegram with `--notify` |
| `forecast --until DATE` | Balances projected to a date | yes | no |
| `authorize --bank NAME --country CODE --redirect URL --output FILE` | Interactive Enable Banking consent | no | bank consent and a new session file |

Add `--json` for machine-readable output. The sync date uses the machine's local time. If midnight passes after a sync, run `sync` again before using `reconcile`, `daily` or `forecast`.

The table omits lock files and schema migrations. Opening an existing database can apply pending migrations, even for a query. The commands `sync`, `reconcile`, `estimate`, `daily`, `propose`, `reopen-match`, `recover`, `execute` and `forecast` take an exclusive lock on `<database>.lock`, including during previews. The executor reads the bounded reply before taking the lock. `agent` releases the lock while waiting for Codex.

## Agent review

See the [workflow diagram and agent guide](docs/agent.md) to run `finance agent` after the import. Use `finance review` for the latest saved result. The agent can match grouped deposits, skip internal transfers, confirm estimates, post movements or ask for clarification. Finance validates every decision. Set `require_agent = true` above the first TOML section to block unreviewed bank reconciliation and estimate writes. Agent previews share sensitive data with the selected model.

When upgrading an existing budget, review confirmed card statement rows with the agent. Direct reconciliation now requires a verified payment link or an applicable reviewed rule before treating a statement as settled. Use [historical review](docs/agent.md#review-a-past-month) to check one older tab without disabling the agent requirement.

## Configuration

Set `FINANCE_CONFIG` or pass `--config`. Paths to the database and credential files resolve relative to the TOML file. The default is `finance.toml`. Keep credentials and all financial records outside the checkout. Use a private directory and a restrictive umask. Only the import process needs bank credentials.

Example bank config, with synthetic placeholders. Omit a provider section to skip it.

```toml
database = "/var/lib/finance/book.sqlite"

[enable]
app_id = "example-app"
key_file = "signing.pem"
sessions = ["example-session"]

[pluggy]
credentials_file = "pluggy.json"
max_age_hours = 48
```

- [Enable Banking](https://enablebanking.com/docs/api/linked-accounts) requires a personal restricted application, linked accounts and separate account-information consent. An empty sessions array is enough for `finance authorize`, but `sync` needs at least one session. In a private terminal run `finance authorize --bank N26 --country DE --redirect https://localhost:9000/callback --output /private/path/session`. Supply the bank name, country and exact registered callback for your account. Paste the browser's full return URL at the hidden prompt. The command checks state and writes the new session ID to a new owner-only file. Put it in the encrypted sessions list. Repeat for each bank and renew expired sessions. Keep private keys, callback URLs and session IDs out of logs.
- When a linked bank returns a separate account outside the budget currencies, set `exclude_currencies = ["USD"]` under `[enable]` to omit that currency. Finance checks the balance currency before reading transactions. Mixed-currency responses and unsupported currencies without an explicit exclusion still stop the import.
- Finance prefers booked balances, then available balances. When the bank supplies only an expected balance (`XPCD`), the daily report flags it because it can include pending activity.
- [Meu Pluggy](https://docs.pluggy.ai/en/docs/guides/meu-pluggy-personal-use) requires the personal connector and one item ID per authorized institution. The credentials file holds JSON such as `{"clientId":"demo","clientSecret":"demo","items":{"bank":"demo-item"}}`. Recheck IDs after consent renewal. Finance refuses stale or partial refreshes.

Use a separate budget config under the user with an authenticated `gog` CLI. Share the database and its directory only with the two processes. The URL file contains the Google Sheets edit link. Pick a planning end that exists in the workbook. Use a quoted ISO date.

```toml
database = "/var/lib/finance/book.sqlite"
stipend_label = "Stipend"
planning_end = "2027-08-31"
telegram_file = "telegram.json" # optional

[sheets]
account = "example@example.org"
url_file = "sheet-url"
gog = "gog"

[budget]
cash = { EUR = 5000 }
reserve = { EUR = 30000, BRL = 10000 }
daily = { EUR = 1500 }
exclude_accounts = []
transfers = ["Own outgoing transfer", "Own incoming transfer"]

[budget.aliases]
"GYM DIRECT DEBIT" = "Gym"
"CARD PAYMENT" = "Example card bill"

[budget.card_labels]
"pluggy:bank:example-id" = "Example card bill"
```

Use account IDs from `finance balances --json`. Set exclusions for bank accounts outside your budget. Unconfigured cash, daily allowances and reserves default to zero. A daily allowance is additional to sheet estimates. Use exact transfer descriptions for pairs and map card payment descriptions to their bill labels. Check mappings against a preview before enabling automatic edits.

By default the agent requires the sheet to match the bank and cash totals exactly. To accept small rounding gaps, set a [balance tolerance](docs/agent.md#use-another-orchestrator) per currency.

Use a distinct label for each card. A label helps the agent identify a payment. Use a verified [`pay_bill` decision](docs/agent.md) for a full payment in the same month. Direct reconciliation flags unlinked payments for review. Open bills stay in the forecast as estimates. Use the reviewed rules below for a financed balance or a payment in an adjacent month.

### Reviewed transactions

For a confirmed same-day transfer or separate payments of the same amount, record the exact account and transaction references in the private ledger configuration. Amounts are positive minor units. Use distinct labels for the receipts.

```toml
[[budget.reviewed]]
date = "2026-03-01"
currency = "EUR"
amount = 2500
action.transfer.debit = { account = "account-a", id = "outgoing" }
action.transfer.credit = { account = "account-b", id = "incoming" }

[[budget.reviewed]]
date = "2026-03-02"
currency = "EUR"
amount = 1200
action.receipts = [
  { reference = { account = "account-a", id = "first" }, label = "Shared bill (A)" },
  { reference = { account = "account-b", id = "second" }, label = "Shared bill (B)" },
]
```

Finance omits the paired transfer and keeps each receipt once. Missing or changed records, provisional IDs, and conflicting sheet entries return to review. Keep these rules encrypted with the budget.

If you financed the remainder of a closed statement, link the partial payment to its confirmed sheet row. The bank debit and the due date must fall in the same budget month. The row must have the exact payment label, amount and due date.

```toml
[[budget.reviewed]]
date = "2026-03-04"
currency = "EUR"
amount = 1500
action.financed_bill.debit = { account = "account-a", id = "payment" }
action.financed_bill.card = "pluggy:bank:example-id"
action.financed_bill.due = "2026-03-05"
action.financed_bill.statement = 3400
action.financed_bill.payment_label = "Example card bill (partial)"
```

Only that statement is skipped. Daily reports show the original financed principal while the rule is configured. Keep estimates for upcoming installments and fees until they appear on later statements.

An equal debit in an adjacent month within seven days of a closed statement's due date can mean the bank balance already reflects the payment. Finance flags `cross_month_payment`. Check the statement and debit. For a full payment, keep one confirmed row in the debit month with its actual date, amount and a distinct label. Clear the corresponding estimate in the due month. Record your decision in the private configuration.

```toml
[[budget.reviewed]]
date = "2026-04-01"
currency = "EUR"
amount = 3400
action.adjacent_debit.debit = { account = "account-a", id = "debit" }
action.adjacent_debit.card = "pluggy:bank:example-id"
action.adjacent_debit.due = "2026-03-31"
action.adjacent_debit.resolution.payment = "March card payment"
```

For an unrelated debit, replace the last line with `action.adjacent_debit.resolution = "unrelated"`. The bill stays estimated and the debit still needs a decision. A provisional bank reference cannot clear the warning. Check both tabs before applying. Finance checks the manual row when it loads the debit month.

### Cash recorded on the sheet

Tell your interactive agent what you spent. For example, “Record €2.45 in cash at the bakery today.” The agent can [submit the purchase](docs/agent.md#record-a-cash-purchase) without a fresh bank import. Finance tags the confirmed expense and checks your remaining cash. The scheduled reviewer cannot invent cash purchases.

To use the sheet for cash on hand, remove the static cash amount for that currency and add the following under `[budget]`.

```toml
sheet_cash = { from = "2026-03-01", currency = "EUR", label = "Cash" }
```

Record one confirmed positive opening entry named `Cash` on that date. Tag subsequent cash movements with the same label or a suffix such as `Market (cash)`. The label is case insensitive. Daily and forecast add confirmed movements from the opening date through today to the bank balance once. Earlier months are read for cash only outside the reconciliation window. Estimates stay in the projection. A missing or duplicate opening, a negative balance or a second configured cash amount for the same currency blocks the forecast.

## Daily operation

1. Run `finance sync` with the bank config. The default overlap is 45 days. Use `--since YYYY-MM-DD` for a different start. A failed refresh blocks reconciliation while retaining cached history. Check `connections`, `status`, `balances`, `transactions --since YYYY-MM-DD` and `bills --open`. The open amounts are provisional. Missing dates, unsupported currencies, missing references without remittance details and account set changes require review.
2. With the budget config, run `finance reconcile --dry-run --json`. Pass `--month 2026-03-01` to select another month. For a planned expense try `finance estimate --date 2027-03-12 --currency EUR --amount=-35000 --description Hotel`. Inspect the result. Add `--apply` to write. An estimate can be added independently of a bank sync.
3. Use `finance forecast --until 2027-08-31` or `finance daily --json` for all horizons. Daily includes the previous month during the first week, then the current and upcoming tabs through the configured end or last tab. Each projection starts from bank balances plus cash. It applies estimated movements and daily allowances, includes overdue expenses in the loaded months, then subtracts the reserve from the lowest projected balance. Negative remaining amounts indicate a projected shortfall. The stipend prefix selects the next estimated income for the first horizon.
4. Only after comparing previews against statements, use `finance daily --apply`. Add `--notify` to send the summary including amounts to the Telegram destination in the file configured by `telegram_file`, for example `{"bot_token":"123456:example-token","chat_id":"123"}`. Use a token in the form `<bot id>:<key>` and a numeric chat ID or an `@channel` name. Review items suppress daily writes and forecasts.

The JSON reports from `daily`, `agent` and `execute --decisions` include a `month` field. It covers today through the earlier of month end and budget end. For each currency, it shows the `current` balance, `spendable` amount, `expected_income` and `expected_expenses` in minor units. The totals count only estimates. Expenses are positive and include overdue bills. Daily allowances reduce spending room but are separate from estimated expenses. Historical reviews and runs with unresolved items return `"month": null`.

Each item in the JSON `review` array has a `reason` code such as `unpaired_transfer` or `estimate_mismatch`. A transaction item includes its date, currency, signed amount, `account` and `entry`. For a `[[budget.reviewed]]` reference, copy `account` and use `entry` as `id`. For a failed rule, `rule` gives its position in the full `[[budget.reviewed]]` list, starting at 1.

If Telegram delivery fails after the report is complete, Finance still prints the report, including whether it applied changes, and exits with status 3. Other daily run failures exit with status 1 and print nothing on standard output. A delivery timeout is ambiguous. Check the chat before retrying.

Telegram receives a one-way [MarkdownV2](https://core.telegram.org/bots/api#markdownv2-style) digest. It shows current balances, then for each date the spending room, which is the lowest projected balance less the reserve, and the projected end balance before the reserve, each currency separately. Negative amounts are bold. If conflicts block the forecast, the message lists up to six issues with the reason and any available date and amount. Forecast notes, account IDs and transaction IDs stay in the local report. Run `finance daily --json` for the full list of issues and the count of provisional matches. Those matches alone do not trigger a Telegram review prompt.

Finance reads and writes English workbooks only. Use an English spreadsheet locale for decimal points and comma-separated function arguments. Use month tabs like `March 2026`, headers `Date, Description, Type, Status, Amount, Currency, BRL, EUR` on row 10, carry rows 11 and 12, and paired helper formulas in G and H. Use `Income` or `Expense` for Type and `Confirmed` or `Estimated` for Status. Update formulas, validation rules, and configured labels to match before enabling writes. Finance writes only A through F, newest first. Simple arithmetic and fixed-date `NETWORKDAYS` formulas are preserved. For calculated amounts only, Finance accepts decimal noise within one ten-millionth of a cent. Other expressions and edits to formula amounts require manual review.

When Enable Banking omits the bank reference on a booked transaction with remittance details, Finance creates a provisional ID from the account, booking date, signed amount and description. Each refresh rebuilds provisional records within its date range. Duplicate IDs stop the import. Check provisional matches before writing.

Transactions match by account and bank reference in local history, and by date, currency and amount when reconciling existing sheet entries. If a refresh omits a stable bank booking within its date range, Finance keeps the cached transaction but stops using it as current evidence. Affected saved matches require review until the booking returns or the operator resolves the conflict.

Recheck ambiguous descriptions, cash, currency conversions, partial payments and manual splits. Handle variable budget reductions manually. Finance re-reads each tab before applying one batch and verifies it afterward. Google Sheets allows concurrent edits between those steps. Avoid editing during application. Separate months can succeed independently. For interrupted reconciliation writes, [inspect the pending batch](docs/agent.md#recover-an-interrupted-batch) before retrying.

You can rename an ordinary matched row when its date, signed amount, currency and confirmed status still identify it uniquely. Keep reserved labels intact. Inspect `saved_conflicts` in a fresh private proposal for changed bank evidence or missing or ambiguous rows. These conflicts block daily writes and forecasts. Follow the [recovery procedure](docs/agent.md#reopen-a-conflicting-match) if the original evidence needs correction.

## Upgrading a shared database

Finance creates the database with mode 0660, reduced by the umask, so the import and budget processes can share it through a group. Each schema change is a numbered file in `migrations/`. Even a preview can migrate the database. Older builds refuse newer schemas.

1. Pause both jobs and finish any pending batch. Take a private backup through the SQLite online backup API. Check its integrity and record the current build.
2. Upgrade the importer, reviewer and interactive CLI together. Verify the migration on a copy first. Check `status --json` and run a preview before resuming the schedule.
3. If rollback is necessary, pause both jobs again. Restore the matching build and backup together only if no intervening work would be lost. Otherwise preserve the current database, reconcile later sheet edits and saved decisions, and repair forward. Restoring SQLite cannot undo sheet edits.

The database, configuration, commands and JSON output can contain private information. Never attach them to a public issue.
