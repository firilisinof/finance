# Architecture

Finance is a single Rust binary with a library crate behind it. It imports bank data into SQLite and reconciles that history with a Google Sheets budget that a person maintains by hand. This page is for someone changing the code. The [README](../README.md) covers configuration and operation.

## Agent workflow

[Agent-led reconciliation](agent.md) shows the decision loop, private input format and recovery procedure. The agent reviews the evidence before Finance accepts edits. The lower-level commands remain available for manual use.

## Data flow

```mermaid
flowchart LR
    EB[Enable Banking] --> S[Snapshot]
    PL[Meu Pluggy] --> S
    FX[JSON fixture] --> S
    S -->|sync| DB[(SQLite store)]
    DB -->|history| P["budget::plan"]
    SH[Google Sheets via gog] -->|month rows| P
    P -->|rows, review, matches| R[daily / reconcile]
    P -->|suggestions| Q[finance propose]
    Q --> A[AI agent]
    A -->|decisions| X[finance execute]
    X -->|validated plans| R
    U[User reports cash purchase] --> I[Interactive agent]
    I --> K[finance execute --cash]
    K -->|validated cash expense| SH
    R -->|verified batch| SH
    R -->|applied matches| DB
    R -->|daily plan without blockers| F["budget::forecast"]
    DB -->|balances| F
    F --> D[daily / forecast results]
    R -->|blocked daily report| D
    D -->|daily with notify| TG[Telegram]
```

Two processes share the database. The import process (`finance sync`) holds the bank credentials and writes the imported records to SQLite. The budget process (`agent`, `execute`, `reconcile`, `estimate`, `daily`, `forecast`) holds the Google login. It reads bank data from SQLite and records matches there after each successful monthly apply. An estimate can run independently of bank data. Neither process needs the other's secrets.

## Modules

| Module | Responsibility |
|---|---|
| `main.rs` | Parse CLI arguments, acquire the job lock, dispatch commands and report results |
| `runner` | Isolate the Codex review, validate its events and read saved reports |
| `app::cash` | Validate a user-reported purchase and apply it through the existing batch journal |
| `lib.rs` | Define the shared records `Account`, `Entry`, `Bill` and `Snapshot` |
| `config` | Load settings, resolve file paths and fetch configured sources |
| `app` | Check freshness, define the job lock and coordinate sync, reconciliation, estimates and forecasts |
| `http` | Send HTTPS requests for both providers without redirects or retries and redact transport errors |
| `enable` | Import from Enable Banking and handle interactive consent in `enable::onboard` |
| `pluggy` | Import from Meu Pluggy, including card statements and open bills |
| `store` | Manage schema migrations, history, refresh state and applied matches in SQLite |
| `budget` | Match entries to ledger rows, identify conflicts and forecast balances without I/O |
| `budget::review`, `budget::reviewed` | Describe unresolved items and check the operator's rules for transfers, receipts and financed bills |
| `sheets` | Cache workbook metadata for previews, validate typed edits and verify writes through `gog` |
| `report::agent`, `budget::agent` | Bind agent decisions to a fresh proposal, verify groups and transfers, and retain prior matches |
| `report` | Prepare the typed daily report and render its plain and Telegram summaries |
| `notify` | Deliver a single message to Telegram |

Tests use closures for Enable Banking and Telegram, the `Api` trait for Pluggy and a fake `gog` script for Sheets.

## Invariants

- **Money.** Amounts are signed `i64` minor units. Inflows are positive and spending negative. Finance allows a tolerance of one ten-millionth of a cent for computed row amounts. It parses calculated carry-ins as signed decimals and allows errors strictly below one hundred-thousandth of a cent. It accepts a fractional BRL statement for automatic reconciliation only when recorded payments confirm the total to within half a cent. Otherwise it flags the statement for review.
- **Currencies.** Bank accounts and ledger rows use EUR or BRL. Each currency has its own forecast.
- **Fail closed.** A provider error, an incomplete page sequence, a changed account set or a stale refresh stops the run. Once a refresh begins, a failure leaves cached history unavailable for reconciliation and forecasts until a successful sync. Rejecting a future start date leaves readiness unchanged.
- **IDs.** Finance prefixes account IDs by provider (`enable:<hash>:<currency>`, `pluggy:<alias>:<id>`). Transaction IDs are unique per account. When Enable Banking supplies remittance details without a bank reference, the ID is a hash prefixed with `provisional:`, and each refresh rebuilds those entries within its date range.
- **Review items.** With `require_agent = true`, `agent` and `execute --decisions` verify bank decisions before writing. Only the explicit `execute --cash` input accepts user-reported cash expenses. A conflict blocks `reconcile --apply` for the selected month. A conflict in any month of a daily run blocks all its sheet writes and forecasts. A provisional match alone does not block the run.
- **Sheet edits.** Finance writes only changed rows in columns A to F and keeps formulas it can move safely. It checks the workbook and tab IDs and reads the tab immediately before and after each batch. Google Sheets has no compare-and-swap, so someone can still edit the sheet between the read and the write.
- **One job at a time.** `agent`, `sync`, `reconcile`, `estimate`, `daily`, `propose`, `reopen-match`, `recover`, `execute` and `forecast` take an exclusive lock on `<database>.lock`. Model inference and reading the decision document happen outside the lock. The executor checks freshness after acquiring it.
- **Secrets stay out of diagnostics.** Omit URLs, tokens, session IDs, item IDs, response bodies and cell contents from errors. Keep bank IDs in local reports. If notification fails, the CLI prints the completed report and returns status 3.

## Dates

"Today" is the local date of the machine running the command. Readiness requires every source to have refreshed on that date, so run `sync` on the same local date as `reconcile`, `daily` or `forecast`.

## Store layout

`PRAGMA user_version` tracks completed migrations. Add new SQL files to `MIGRATIONS` in order. Each migration and version increase share a transaction. The first migration also handles unversioned databases.

The `account`, `movement`, `bill` and `applied` tables store records as JSON in `body` alongside columns for keys and pruning. Schema version 2 adds `agent_link` for verified groups. Version 3 keeps reopened links for audit with a `reopened_on` date. Only active links participate in planning. Version 4 adds the [recovery record](agent.md#recover-an-interrupted-batch) and marks omitted bank bookings inside the requested date range. An omitted booking remains in the transaction history. The planner excludes it until the provider reports it again. Upgrade [all processes sharing the database](../README.md#upgrading-a-shared-database) together.

| Table | Contents |
|---|---|
| `account` | One row per account, tied to the source that first reported it |
| `movement` | Entries by account and ID. Each sync replaces pending and provisional entries in the refresh window and all pending card charges |
| `bill` | Card statements by account and due date |
| `refresh` | Last refresh date and window per source |
| `applied` | Bank entries matched during an apply run, used to detect later changes |
| `agent_link` | Stable bank entries paired with a confirmed row or with each other for an internal transfer |
| `pending_batch` | One unresolved reconciliation batch per affected month, its expected state fingerprints and the matches awaiting confirmation |
| `sync_state` | Whether the last sync completed |

Version 5 scopes recovery to each affected month and includes transaction types in the sheet fingerprint, even for zero amounts. A pending version 4 batch must finish with its original verifier before migration. A changed or unreadable carry-in blocks recording a written batch. Clearing a verified unchanged tab requires explicit confirmation that the original request has finished.
