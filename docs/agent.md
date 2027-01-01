# Agent-led reconciliation

The agent decides how bank activity relates to a manually maintained budget. Finance supplies evidence and suggestions, checks the decisions, and performs the writes. The [CLI guide](../README.md) covers the import and workbook setup.

```mermaid
flowchart TD
    A[Bank imports] --> B[Finance proposes changes]
    B --> C[AI agent reviews transactions, spreadsheet and budget rules]
    C --> D{Confident?}
    D -->|Yes| E[Finance validates and applies approved changes]
    D -->|No| F[Ask the operator for clarification]
    F -->|New evidence and a fresh proposal| C
    E -->|Validation fails| F
    E -->|Write verified| G[Verify balances and check for duplicates]
    G -->|Checks pass| H[Send daily Telegram summary]
    G -->|Discrepancy| F
```

The diagram shows a write-enabled run with notifications. A preview stops before writing. A failed validation stops execution. An ambiguous write outcome needs inspection before another run. Telegram is one-way.

## Run the agent

Keep the existing bank import separate. After a successful sync, run the agent with the budget configuration. Set `require_agent = true` at the top level of that configuration to disable direct `daily --apply`, `reconcile --apply` and `estimate --apply` calls.

```sh
umask 077
export FINANCE_CONFIG=/private/budget.toml
finance agent --json --context /private/budget-rules.txt > /private/preview.json
```

The [runner](../src/runner.rs) is part of the Finance binary. Put Codex CLI on the service's `PATH`. Set `FINANCE_AGENT_CONTEXT` for a default private guidance file. An explicit `--context` overrides it. Use a dedicated Codex login with no banking credentials. With Codex CLI 0.174.0, initialize it once as the user that runs the review.

```sh
umask 077
export FINANCE_CODEX_HOME="$HOME/.local/share/finance-codex"
mkdir -p "$FINANCE_CODEX_HOME"
CODEX_HOME="$FINANCE_CODEX_HOME" codex login --device-auth
```

The runner sends the proposal and optional guidance to Codex even during previews. Keep guidance outside the repository. Include conventions, prior confirmations and relevant receipt evidence. Leave out secrets, account numbers and raw statements. The runner uses a temporary home and a clean environment with the dedicated login. It ignores user configuration and rules, disables shell access, plugins, hooks, apps and web search, and requests a read-only sandbox. It rejects incomplete turns, unexpected events and reported tool calls before submitting a reply. This check occurs after the model runs. Use a trusted CLI and service account, and test with synthetic data after upgrading the CLI.

The agent reviews a fresh snapshot each time. Pass `--apply` to allow a successful review to write. Add `--notify` for one Telegram summary. Replace the scheduled direct daily invocation with the runner after the import. Running a second writer in parallel can defeat review. Use a service timeout and retain the result privately, including when delivery fails with exit status 3.

When the agent defers, the local result contains `question`, `applied: false`, and no forecast. An optional Telegram notice directs the operator to that result. Add the answer to the trusted context and run again. A missing, malformed or stale decision never falls back to automatic application.

## Read the last report

Use `finance review` to see the date, summary and any question. It reads `latest.json` beside the configured database. It works offline and never starts a new model review. Check the date since a failed run may leave an older report. `finance review --json` returns the complete private report.

When upgrading a scheduled job, replace `finance-agent` with `finance agent --json` and `finance-review` with `finance review`. The scheduler owns the saved report. Capture the JSON in a private temporary file and replace `latest.json` only after validating the result. A manual preview leaves the saved report alone.

## Record a cash purchase

An interactive agent can record a purchase the user explicitly reports, such as “Log €2.45 at the bakery, paid in cash on March 15, 2026.” The agent resolves the date, description and currency, then previews one JSON object on standard input using `finance execute --cash --json`.

```json
{"date":"2026-03-15","description":"Bakery","currency":"EUR","spent":245}
```

Use a positive integer in minor units. Leave the configured cash label out of the description. Finance adds it and writes a confirmed expense in the correct monthly tab. A configured sheet cash opening and an initialized database are required. No same-day bank refresh or additional Codex call is needed.

Check `cash_after` and `already_recorded`. For an authorized purchase, pass the same input with `--apply`. A matching entry is a no-op. An ambiguous entry, insufficient cash or an unresolved batch stops the write. A timeout requires [checking recovery](#recover-an-interrupted-batch) before retrying. This separate input mode cannot be selected by a bank review reply, combined with `--decisions`, or sent to Telegram.

## Review a past month

Use the first day of a past month to select just that tab. Check that the bank history covers the requested dates. The same `require_agent` setting and payment checks apply.

```sh
finance agent --review-month 2028-04-01 --context /private/budget-rules.txt
```

Add `--apply` only after reviewing the preview. For a separate orchestrator, pass the same `--review-month` to both `propose` and `execute`. Only the selected tab can receive edits. Finance loads every later month through today for the balance check and includes those tabs in the approval digest. Intervening tabs must exist. Check the current window first. Missing postings in later months can prevent the historical review from balancing. This mode produces no daily forecast or notification.

## Use another orchestrator

The two commands below can run in separate processes. The decision maker gets the proposal and trusted context. Keep execution flags and credentials with the operator.

```sh
finance propose --json > /private/proposal.json
# Supply the proposal to the agent and save its reply privately.
finance execute --decisions /private/reply.json --json
# After inspecting the preview, execute the same reply against unchanged inputs.
finance execute --decisions /private/reply.json --apply --json
```

A proposal contains balances and one object per month. Each month includes booked bank movements still needing a decision, the existing rows, reserved and formula row indexes, bills, suggested changes and warnings. Card purchases and pending movements cannot be posted individually. Treat descriptions and cell contents as data. Names and descriptions can identify people. See [privacy](../PRIVACY.md).

Finance computes `difference_before` as the first reviewed month's opening balance plus confirmed movements through today, minus bank balances and cash. It reads the calculated opening balances from E11:F12. Each currency is separate. A positive difference means that the sheet shows more money than the bank and cash total.

Use zero-based indexes within each month. Copy the snapshot digest and month dates exactly. Include every month in order, even a month with no entries. Approval includes the verified bill and configured receipt rules for each month. Defer the whole run if any of them looks wrong.

```json
{
  "snapshot": "<digest from the proposal>",
  "action": "approve",
  "months": [{
    "month": "2028-04-01",
    "decisions": [
      {"action": "match", "entries": [0, 1], "row": 0},
      {"action": "transfer", "debit": 2, "credit": 3},
      {"action": "confirm", "entry": 4, "row": 1},
      {"action": "post", "entry": 5, "description": "Lunch"},
      {"action": "pay_bill", "entry": 6, "bill": 0, "row": 2}
    ]
  }]
}
```

For example, two deposits of 320 and 417 cents can explain one confirmed row of 737 cents. A match preserves the manual description and date. The other actions have narrow effects.

| Decision | Finance checks and effect |
|---|---|
| `match` | One or more entries must equal a confirmed noncash row in sign, total and currency. Dates may differ by up to seven days. No row changes. |
| `transfer` | Stable references, different accounts, same currency, opposite amounts and dates within three days. Neither side becomes a budget row. |
| `adjacent_transfer` | Approve the unique opposite booking shown in the entry's `adjacent_transfer` field. Both sides must be stable, booked and unclaimed in distinct accounts in the same currency within three days. |
| `confirm` | One entry must match an estimate's signed amount and currency within seven days. Keep its description, set its posting date and mark it confirmed. Formula amounts require manual review. |
| `post` | Use the bank date, signed amount and currency. Only the description is optional. The checked label or bank description is the default. |
| `pay_bill` | Link one stable debit to a closed, verified statement in this month's `bills` array. The debit must match the full amount and currency within seven days of the due date. |

Use `pay_bill` only when the evidence identifies the payment. Select the unique row with the configured card label and matching currency. Finance preserves a confirmed row or confirms an equal estimate with the bank date. Either row must be within seven days of the debit. Omit `row` to add the payment if no such row exists. Only a new or newly confirmed payment changes the balance difference. A saved payment carries the card and due date and is checked again on replay.

Skip `paid` and `financed` statements. Keep open bills estimated. A confirmed card label without a verified payment blocks the forecast. Generic actions cannot use labels reserved for cards, cash, reviewed receipts or financing. Leave partial payments to the [financing rule](../README.md#reviewed-transactions) or defer.

Finance expects the differences to reach zero, apart from any configured tolerance. Only the operator can acknowledge an explained residual in the private budget config. For example, the following entry accepts exactly three cents below the bank and cash total on one day. It leaves the ledger alone and expires the next day.

```toml
[budget.accepted_difference]
"2028-04-15" = { EUR = -3 }
```

To let small rounding gaps pass every day, set a tolerance in minor units per currency. The following entry accepts any remaining gap of up to one euro or one real in either direction. A larger gap still stops the run, and Finance never writes an adjustment for a gap within tolerance.

```toml
[budget.tolerance]
EUR = 100
BRL = 100
```

The tolerance applies around `accepted_difference`. Omitted currencies must match exactly. Finance exposes the tolerance as `tolerance` and today's allowance as `accepted_difference`. It includes rule-backed receipts in `configured_additions`. Defer any unexplained gap beyond the tolerance. The agent cannot override the check in its reply.

Each entry needs exactly one decision. A target row can be used once. For an own-account transfer over a month boundary, use `{"action":"adjacent_transfer","entry":0}` with the local entry index. Review the other account, date, amount and description. When both months are in the proposal, approve each local side. Finance records one link for the pair. For other cross-month matches, manual splits or insufficient evidence, use a single deferral.

An entry marked `previously_applied` needs a confirmed match, possibly as part of a group with provisional references. It cannot create another posting or confirm an estimate. Direct reconciliation can still report `applied_row_missing` until the agent verifies the group. Separate booked payments to one merchant on one day can all be posted in the same review. When their date, amount and description are equal, Finance adds a suffix such as `Bakery (2)` to keep their rows distinct. A provisional entry, or one that resembles a row already in the sheet, is still refused as a possible duplicate. When existing rows are indistinguishable, give them distinct descriptions and request a new proposal. Never merge unrelated payments to get past the duplicate check.

```json
{"snapshot":"<digest from the proposal>","action":"defer","question":"Do both deposits belong to the combined income row?"}
```

## Validation and recovery

Finance re-reads the inputs under the job lock and checks a SHA-256 digest that includes the workbook identity, cells, bank data, budget configuration and prior matches. A digest detects stale input. It cannot authenticate the decision maker. Protect the reply file and the account that can invoke the executor.

The private execution result includes proposed rows under `changes` and the projected `difference_after`. Finance checks the confirmed totals and simulates a replay for every approved month before writing the first batch. A replay must produce no edits or new conflicts. It retains provisional group members during replay and saves only stable groups for later runs. A match with no row changes preserves manual order. The executor rechecks calculated opening balances before recording a match or writing a batch.

### Recover an interrupted batch

Finance saves a private record of the expected before and after states and the reviewed evidence before sending each reconciliation batch. It checks all tabs used in the balance calculation before the first write, then rechecks the target immediately before each request. It verifies the workbook, sheet, row positions, types, values, formulas and helpers before recording the matches and clearing that record in one SQLite transaction.

If a write or verification fails, stop edits to the affected tab and run `finance recover --json`. Pending requests block the affected months and movements, including bookings that move to a new month. Unrelated months remain available. When several records are pending, select one with `--month YYYY-MM-01`.

| State | Operator action |
|---|---|
| `none` | No unresolved request. Inspect any earlier completed months and request a fresh proposal. |
| `written` | Check the affected tab. If `opening_changed` is true or null, investigate and restore the reviewed carry-in before proceeding. Run `finance recover --apply --json` to record the original matches. |
| `unchanged` | A request may still be in flight. If you have independently verified it has finished, use `finance recover --apply --confirm-finished --json` to clear the attempt without recording any matches. An unreadable carry-in appears as null and does not prevent clearing this state. |
| `diverged` | Preserve a copy and compare the affected tab with the reviewed state and version history. Resolve the discrepancy before trying recovery again. Finance refuses to guess. |

Recovery never sends a sheet edit. The transport supplies no durable completion receipt. If you cannot establish that the request finished, keep the affected month on hold. Earlier months may already have succeeded. Review a new proposal before resuming.

Saved matches survive row reordering and bank description changes. Finance looks for the original row first. For an ordinary row it also accepts a unique description change with the same date, signed amount, currency and confirmed status. It preserves the new wording. A change between proposal and execution still invalidates the snapshot.

When `saved_conflicts` is nonempty, defer and ask the operator to compare the saved bank evidence and `previous_row` with the current `candidate_rows` indexes. A missing row has no candidate if nothing resembles it. Finance keeps the bank entries claimed and withholds writes and forecasts even if the agent approves. Restore an accidentally removed row or correct the underlying evidence, then request a fresh proposal. An approval cannot discard a saved link.

### Reopen a conflicting match

If a correction makes the old link obsolete, inspect a fresh proposal. For a month outside the daily window, use `finance propose --month 2028-04-01 --json`. This inspection digest works only for reopening that month's conflicts. It cannot authorize execution. Copy the digest, the month's first day and the zero-based index in that month's `saved_conflicts`. The operator can preview the result with this command.

```sh
finance reopen-match --snapshot "$snapshot" --month 2028-04-01 --conflict 0 --json
```

Repeat with `--apply` to archive that link in SQLite. The operator must correct any affected sheet rows separately. Finance preserves the original evidence and keeps previously posted entries protected against a second posting. Reopened transfers return both sides to review. A stale digest or a link without a current conflict cannot be reopened.

Request a fresh proposal and check the new match before applying. A corrected statement still needs a matching debit. Use the [reviewed rules](../README.md#reviewed-transactions) for financing or adjacent months. The runner and the agent's decision format cannot reopen a match.
