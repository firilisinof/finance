# Architecture

Finance is a single Rust binary with a library crate behind it. It imports bank data into SQLite and reconciles that history with a Google Sheets budget that a person maintains by hand. This page is for someone changing the code. The [README](../README.md) covers configuration and operation.

## Data flow

```mermaid
flowchart LR
    EB[Enable Banking] --> S[Snapshot]
    PL[Meu Pluggy] --> S
    FX[JSON fixture] --> S
    S -->|sync| DB[(SQLite store)]
    DB --> P[budget::plan]
    SH[Google Sheets via gog] -->|month rows| P
    P -->|rows, review, matches| R[daily / reconcile]
    R -->|apply| SH
    R -->|matched entries| DB
    R -->|summary| TG[Telegram]
    P --> F[budget::forecast]
```

Two processes share the database. The import process (`finance sync`) holds the bank credentials and only writes SQLite. The budget process (`reconcile`, `estimate`, `daily`, `forecast`) holds the Google login and reads bank data only from SQLite. Neither needs the other's secrets.

## Modules

| Module | Responsibility |
|---|---|
| `lib.rs` | Shared records: `Account`, `Entry`, `Bill`, `Snapshot` |
| `enable` | Enable Banking import and the interactive consent flow in `enable::onboard` |
| `pluggy` | Meu Pluggy import, including card statements and open bills |
| `store` | SQLite history, refresh state and the record of applied matches |
| `budget` | Pure planning: match bank entries to ledger rows, find review items, forecast balances |
| `budget::reviewed` | Rules the operator wrote for transfers, shared receipts and financed bills |
| `sheets` | Parse and write one monthly tab through the `gog` CLI |
| `notify` | One-shot Telegram delivery |
| `main.rs`, `report.rs` | Command-line parsing, locking and the daily report |

`budget` performs no I/O. Providers, the store and `sheets` do. Tests for I/O code inject a fake transport: a closure for Enable Banking, the `Api` trait for Pluggy, a fake `gog` script for Sheets and a closure for Telegram.

## Invariants

- **Money.** Amounts are signed `i64` minor units. Inflows are positive and spending negative. Parsing never rounds. A sub-cent value is an error, except for the two documented cases: computed sheet formulas within one ten-millionth of a cent, and BRL statements that the recorded payments corroborate to half a cent.
- **Currencies.** Only EUR and BRL are accepted, and they are never converted or summed together.
- **Fail closed.** A provider error, an incomplete page sequence, a changed account set or a stale refresh stops the run. A failed sync keeps the cached history but marks it not ready, and the budget commands refuse to run until the next successful sync on the same calendar day.
- **IDs.** Account IDs are namespaced by provider (`enable:<hash>:<currency>`, `pluggy:<alias>:<id>`). Transaction IDs are unique per account. When Enable Banking omits the bank reference, the ID is a hash prefixed with `provisional:`, and each refresh rebuilds those entries within its date range.
- **Review gates writes.** `budget::plan` never guesses. Anything ambiguous becomes a review item, and any review item blocks `daily --apply`, `reconcile --apply` and the forecast.
- **Sheet edits are narrow.** Finance writes columns A to F only, keeps formulas it can move safely, rewrites a row only when its values change, re-reads the tab immediately before the batch and verifies it afterwards. Google Sheets has no compare-and-swap, so a concurrent edit between the re-read and the batch is still possible.
- **One job at a time.** Commands that sync or may write take an exclusive lock on `<database>.lock`.
- **Secrets stay out of diagnostics.** Errors never include URLs, tokens, session IDs, item IDs, response bodies or cell contents. Tests assert this for each provider.

## Dates

"Today" is the local date of the machine running the command. Readiness requires every source to have refreshed on that date, so `sync` and the budget commands must run on the same calendar day in the same time zone.

## Store layout

Each table keeps the record as JSON in `body`, with the columns needed for keys and pruning alongside it.

| Table | Contents |
|---|---|
| `account` | One row per account, tied to the source that first reported it |
| `movement` | Entries by account and ID. Pending and provisional entries in the refresh window are replaced on each sync |
| `bill` | Card statements by account and due date |
| `refresh` | Last refresh date and window per source |
| `applied` | Entries already written to the sheet, used to detect later changes |
| `sync_state` | Whether the last sync completed |
