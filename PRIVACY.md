# Finance privacy notice

Finance is a personal budgeting application. The operator uses it only for their own accounts. This installation does not accept other users or provide a public banking service.

## What Finance reads

With the account holder’s permission, Finance reads account identifiers, balances, transactions, merchant descriptions and card bills. It uses this information to reconcile a private budget and estimate future cash flow. Finance also reads the operator’s manual budget entries, including cash and planned expenses.

## Where the information goes

Finance stores imported records and reconciliation history in a private database. Credentials are stored in encrypted configuration and made available to the relevant processes at runtime. The operator can retain private backups.

- Banks and account information providers handle account access and consent. See [Enable Banking](https://enablebanking.com/) and [Pluggy](https://www.pluggy.ai/).
- Google Sheets hosts the operator’s private budget. A preview reads the sheet. Writing changes requires a separate option.
- If notifications are enabled, Telegram receives a summary that can include balances, spending projections, bank names and financing details. When a conflict blocks the forecast, the message can show up to six reasons with dates and amounts, plus the number of remaining issues. Account and transaction IDs stay in the local report.
- The optional [agent runner](docs/agent.md) sends balances, account names, transaction dates, amounts and descriptions, sheet rows, bills, proposed changes and any operator context to the configured Codex service, including during previews. The proposal omits provider identifiers and credentials. Free text can still contain personal information. The runner removes its local temporary files on exit. The model service has its own retention policy.
- Finance stores verified groups and transfers in the private SQLite database. An interrupted reconciliation leaves a recovery record with the reviewed evidence and fingerprints of the expected sheet states. Keep this database, backups, the dedicated Codex login, proposals, replies, clarification questions and local reports private.

The operator does not sell personal financial data or use it for advertising. The public source repository contains no personal financial records from the installation.

## Control and retention

The operator keeps records for budgeting and reconciliation until they are deleted. Revoking bank access stops future access under that consent. It does not erase existing imports, spreadsheet entries, messages or backups. Each copy must be managed separately. Providers apply their own retention policies.

For questions about this installation, use the data protection contact shown during bank authorization. Never post account information, credentials or authorization links in a public issue.
