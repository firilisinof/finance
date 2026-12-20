use crate::{Entry, Snapshot, sheets::Row, store::History};
use anyhow::Result;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

pub(crate) mod agent;
mod review;
mod reviewed;
pub use review::{Reason, Review};
pub use reviewed::Reviewed;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// Exact sheet-minus-bank discrepancies acknowledged by the operator for one day.
    pub accepted_difference: BTreeMap<NaiveDate, BTreeMap<String, i64>>,
    pub cash: BTreeMap<String, i64>,
    pub sheet_cash: Option<SheetCash>,
    pub reserve: BTreeMap<String, i64>,
    pub daily: BTreeMap<String, i64>,
    pub exclude_accounts: Vec<String>,
    pub transfers: Vec<String>,
    pub reviewed: Vec<Reviewed>,
    pub card_labels: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SheetCash {
    pub from: NaiveDate,
    pub(crate) currency: String,
    pub(crate) label: String,
}

impl SheetCash {
    pub fn tagged(&self, currency: &str, description: &str) -> bool {
        let label = self.label.trim().to_lowercase();
        let name = description.trim().to_lowercase();
        currency == self.currency && (name == label || name.ends_with(&format!("({label})")))
    }

    pub(crate) fn amount(&self, rows: &[Row], today: NaiveDate) -> Result<i64> {
        ensure!(
            !self.label.trim().is_empty()
                && matches!(self.currency.as_str(), "EUR" | "BRL")
                && self.from <= today,
            "invalid sheet cash settings"
        );
        let mut openings = 0;
        let mut total = 0;
        for r in rows.iter().filter(|r| {
            !r.estimated
                && (self.from..=today).contains(&r.date)
                && self.tagged(&r.currency, &r.description)
        }) {
            if r.date == self.from
                && r.amount > 0
                && r.description.trim().to_lowercase() == self.label.trim().to_lowercase()
            {
                openings += 1;
            }
            total = sum(total, r.amount)?;
        }
        ensure!(openings == 1, "expected one confirmed opening cash entry");
        ensure!(total >= 0, "negative cash on hand, review tagged movements");
        Ok(total)
    }
}

impl Budget {
    fn reserved(&self, currency: &str, name: &str) -> bool {
        self.tagged_cash(currency, name)
            || self.card_labels.values().any(|label| label == name)
            || self
                .reviewed
                .iter()
                .any(|rule| rule.reserves(currency, name))
    }

    fn tagged_cash(&self, currency: &str, name: &str) -> bool {
        self.sheet_cash
            .as_ref()
            .is_some_and(|c| c.tagged(currency, name))
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Plan {
    pub rows: Vec<Row>,
    pub review: Vec<Review>,
    pub matched: Vec<Entry>,
    #[serde(skip)]
    pub(crate) links: Vec<agent::Link>,
    #[serde(skip)]
    pub(crate) paid: std::collections::HashSet<usize>,
    /// Original row index for each sorted target. New rows start after the input.
    #[serde(skip)]
    pub(crate) origins: Vec<usize>,
    pub added: usize,
    pub updated: usize,
}
#[derive(Debug, Serialize)]
pub struct Outlook {
    pub currency: String,
    pub current: i64,
    pub lowest: i64,
    pub low_date: NaiveDate,
    pub remaining: i64,
    pub closing: i64,
}
use crate::{Account, Kind};
use anyhow::{Context, ensure};

fn account<'a>(s: &'a Snapshot, id: &str) -> Result<&'a Account> {
    s.accounts
        .iter()
        .find(|a| a.id == id)
        .context("missing account")
}
fn sum(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b).context("minor unit overflow")
}

pub fn forecast(
    s: &Snapshot,
    rows: &[Row],
    b: &Budget,
    today: NaiveDate,
    until: NaiveDate,
) -> Result<Vec<Outlook>> {
    ensure!(
        until >= today && (until - today).num_days() <= 3660,
        "forecast horizon must be within ten years"
    );
    let mut balances = BTreeMap::new();
    for a in &s.accounts {
        if a.kind == Kind::Bank && !b.exclude_accounts.contains(&a.id) {
            let value = balances.entry(a.currency.clone()).or_insert(0);
            *value = sum(*value, a.balance)?;
        }
    }
    let mut cash_by_currency = b.cash.clone();
    if let Some(source) = &b.sheet_cash {
        ensure!(
            !b.cash.contains_key(&source.currency),
            "choose either sheet or configured cash per currency"
        );
        cash_by_currency.insert(source.currency.clone(), source.amount(rows, today)?);
    }
    for (currency, &cash) in &cash_by_currency {
        ensure!(cash >= 0, "cash must be nonnegative");
        let value = balances.entry(currency.clone()).or_insert(0);
        *value = sum(*value, cash)?;
    }
    ensure!(!balances.is_empty(), "no balances available");
    ensure!(
        rows.iter()
            .filter(|r| r.estimated)
            .all(|r| balances.contains_key(&r.currency)),
        "estimate lacks a starting currency balance"
    );
    balances
        .into_iter()
        .map(|(currency, current)| {
            let daily = *b.daily.get(&currency).unwrap_or(&0);
            let reserve = *b.reserve.get(&currency).unwrap_or(&0);
            ensure!(
                daily >= 0 && reserve >= 0,
                "reserves and daily allowances must be nonnegative"
            );
            let (mut closing, mut lowest, mut low_date) = (current, current, today);
            for date in today.iter_days().take_while(|d| *d <= until) {
                closing = sum(closing, -daily)?;
                for row in rows.iter().filter(|r| {
                    r.estimated
                        && r.currency == currency
                        && (r.date == date || (date == today && r.date < today && r.amount < 0))
                }) {
                    closing = sum(closing, row.amount)?;
                }
                if closing < lowest {
                    lowest = closing;
                    low_date = date;
                }
            }
            Ok(Outlook {
                currency,
                current,
                lowest,
                low_date,
                remaining: sum(lowest, -reserve)?,
                closing,
            })
        })
        .collect()
}

/// Figures for the rest of one month in one currency, in minor units.
#[derive(Debug, Serialize)]
pub struct MonthFigures {
    pub currency: String,
    /// Bank balances plus cash today.
    pub current: i64,
    /// Lowest projected balance through the month end, minus the reserve.
    pub spendable: i64,
    /// Estimated income dated from today through the month end.
    pub expected_income: i64,
    /// Estimated expenses dated from today through the month end, plus overdue
    /// ones, as a positive amount.
    pub expected_expenses: i64,
}

/// Current balance, spending room and the estimates still due through `until`,
/// counted as [`forecast`] counts them.
pub fn month_figures(
    s: &Snapshot,
    rows: &[Row],
    b: &Budget,
    today: NaiveDate,
    until: NaiveDate,
) -> Result<Vec<MonthFigures>> {
    forecast(s, rows, b, today, until)?
        .into_iter()
        .map(|o| {
            let (mut income, mut expenses) = (0, 0);
            for r in rows.iter().filter(|r| {
                r.estimated
                    && r.currency == o.currency
                    && ((today..=until).contains(&r.date) || (r.date < today && r.amount < 0))
            }) {
                if r.amount > 0 {
                    income = sum(income, r.amount)?;
                } else {
                    let spent = r.amount.checked_neg().context("minor unit overflow")?;
                    expenses = sum(expenses, spent)?;
                }
            }
            Ok(MonthFigures {
                currency: o.currency,
                current: o.current,
                spendable: o.remaining,
                expected_income: income,
                expected_expenses: expenses,
            })
        })
        .collect()
}

fn label<'a>(b: &'a Budget, e: &'a Entry) -> &'a str {
    b.aliases
        .get(&e.description)
        .unwrap_or(&e.description)
        .trim()
}

/// One run date and one lookup table shared by every month and replay.
pub struct Evidence<'a> {
    snapshot: &'a Snapshot,
    today: NaiveDate,
    entries: HashMap<(&'a str, &'a str), &'a Entry>,
}

impl<'a> Evidence<'a> {
    pub fn new(snapshot: &'a Snapshot, today: NaiveDate) -> Self {
        let entries = snapshot
            .entries
            .iter()
            .map(|e| ((e.account.as_str(), e.id.as_str()), e))
            .collect();
        Self {
            snapshot,
            today,
            entries,
        }
    }

    pub(crate) fn current(&self, prior: &Entry) -> Option<&'a Entry> {
        self.entries
            .get(&(prior.account.as_str(), prior.id.as_str()))
            .copied()
    }

    pub(crate) fn require_settled(
        &self,
        history: &History,
        from: NaiveDate,
        until: NaiveDate,
    ) -> Result<()> {
        let dates = from..=until;
        for (month, entries) in &history.pending {
            ensure!(
                !dates.contains(month)
                    && !entries.iter().any(|e| dates.contains(&e.date)
                        || self.current(e).is_some_and(|now| dates.contains(&now.date))),
                "unfinished sheet batch, inspect finance recover --month {month} --json"
            );
        }
        Ok(())
    }
}

pub fn plan(
    evidence: &Evidence<'_>,
    old: &[Row],
    b: &Budget,
    from: NaiveDate,
    until: NaiveDate,
    history: &History,
) -> Result<Plan> {
    let s = evidence.snapshot;
    ensure!(from <= until, "invalid reconciliation window");
    let agent::Work {
        mut plan,
        mut used,
        financed,
        entries,
        counterparts,
        conflicts,
    } = agent::prepare(evidence, old, b, from, until, history)?;
    if !conflicts.is_empty() {
        return Ok(plan);
    }
    let p = &mut plan;
    for (e, counterpart) in entries.into_iter().zip(counterparts) {
        let a = account(s, &e.account)?;
        let currency = &a.currency;
        let name = label(b, e);
        let issue = |reason| Review::entry(reason, e, currency);
        let invalid = if e.amount == 0 {
            Some(Reason::ZeroAmount)
        } else if name.is_empty() {
            Some(Reason::MissingDescription)
        } else if b.tagged_cash(currency, name) {
            Some(Reason::CashLabel)
        } else if b.reserved(currency, name) {
            Some(Reason::ReservedLabel)
        } else {
            None
        };
        if let Some(reason) = invalid {
            p.review.push(issue(reason));
            continue;
        }
        if b.transfers.contains(&e.description) {
            if counterpart.is_none() {
                p.review.push(issue(Reason::UnpairedTransfer));
            }
            continue;
        }
        let prior = history.applied.get(&(e.account.clone(), e.id.clone()));
        if prior.is_some_and(|x| x.amount != e.amount || x.date != e.date) {
            p.review.push(issue(Reason::ChangedAfterApply));
            continue;
        }
        let exact: Vec<_> = old
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                !r.estimated
                    && r.currency == *currency
                    && r.date == e.date
                    && r.amount == e.amount
                    && !b.reserved(currency, &r.description)
            })
            .collect();
        if !exact.is_empty() {
            let found = if exact.len() == 1 {
                Some(exact[0].0)
            } else {
                let labels: Vec<_> = exact
                    .iter()
                    .filter(|(_, r)| r.description == name)
                    .collect();
                (labels.len() == 1).then(|| labels[0].0)
            };
            if found.is_some_and(|i| used.insert(i)) {
                p.matched.push(e.clone());
            } else {
                p.review.push(issue(Reason::AmbiguousConfirmedRow));
            }
            continue;
        }
        if prior.is_some() {
            p.review.push(issue(Reason::AppliedRowMissing));
            continue;
        }
        if old.iter().any(|r| {
            !r.estimated && r.currency == *currency && r.date == e.date && r.description == name
        }) {
            p.review.push(issue(Reason::ConflictingConfirmedRow));
            continue;
        }
        let estimates: Vec<_> = old
            .iter()
            .enumerate()
            .filter(|(_, r)| r.estimated && r.currency == *currency && r.description == name)
            .collect();
        if let [(i, r)] = estimates.as_slice() {
            if !used.insert(*i) || r.amount != e.amount || (e.date - r.date).num_days().abs() > 7 {
                p.review.push(issue(Reason::EstimateMismatch));
                continue;
            }
            p.rows[*i] = Row {
                date: e.date,
                amount: e.amount,
                estimated: false,
                ..(*r).clone()
            };
            p.updated += 1;
        } else if !estimates.is_empty()
            || p.rows
                .iter()
                .any(|r| r.currency == *currency && r.amount == e.amount && r.date == e.date)
        {
            p.review.push(issue(Reason::AmbiguousEstimate));
            continue;
        } else {
            p.rows.push(Row {
                date: e.date,
                amount: e.amount,
                estimated: false,
                currency: currency.clone(),
                description: name.into(),
            });
            p.added += 1;
        }
        p.matched.push(e.clone());
    }
    finish(s, b, from, until, plan, &financed)
}

fn finish(
    s: &Snapshot,
    b: &Budget,
    from: NaiveDate,
    until: NaiveDate,
    mut p: Plan,
    financed: &std::collections::HashSet<usize>,
) -> Result<Plan> {
    for card in s.accounts.iter().filter(|a| a.kind == Kind::Card) {
        if s.entries.iter().any(|e| {
            e.account == card.id
                && e.pending
                && !s.bills.iter().any(|v| {
                    v.account == card.id && Some(v.due.format("%Y-%m").to_string()) == e.bill_month
                })
        }) {
            p.review
                .push(Review::card(Reason::UnassignedCardCharges, card));
        }
    }
    for (bill_index, bill) in s.bills.iter().enumerate() {
        if financed.contains(&bill_index) || !(from..=until).contains(&bill.due) {
            continue;
        }
        if bill.needs_review {
            p.review
                .push(Review::bill(Reason::UnverifiedStatement, bill));
            continue;
        }
        let a = account(s, &bill.account)?;
        let Some(name) = b.card_labels.get(&bill.account) else {
            p.review.push(Review::bill(Reason::UnmappedCard, bill));
            continue;
        };
        let indices: Vec<_> = p
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.description == *name && r.currency == a.currency)
            .map(|(i, _)| i)
            .collect();
        let value = bill.amount.checked_neg().context("invalid bill amount")?;
        if bill.closed
            && value < 0
            && !p.paid.contains(&bill_index)
            && s.entries.iter().any(|e| {
                !e.pending
                    && e.amount == value
                    && !(from..=until).contains(&e.date)
                    && (e.date - bill.due).num_days().abs() <= 7
                    && !b.exclude_accounts.contains(&e.account)
                    && !b
                        .reviewed
                        .iter()
                        .any(|rule| rule.unrelated(e, bill, &a.currency))
                    && s.accounts.iter().any(|bank| {
                        bank.id == e.account
                            && bank.kind == Kind::Bank
                            && bank.currency == a.currency
                    })
            })
        {
            p.review.push(Review::bill(Reason::CrossMonthPayment, bill));
            continue;
        }
        match indices.as_slice() {
            [] if p.paid.contains(&bill_index) => {}
            [i] if !p.rows[*i].estimated => {
                if p.rows[*i].amount != value {
                    p.review.push(Review::bill(Reason::PaidAmountDiffers, bill));
                } else if !bill.closed || !p.paid.contains(&bill_index) {
                    p.review.push(Review::bill(Reason::UnverifiedPayment, bill));
                }
            }
            [i] if value < 0 => {
                let r = &mut p.rows[*i];
                if r.amount != value || r.date != bill.due {
                    r.amount = value;
                    r.date = bill.due;
                    p.updated += 1;
                }
            }
            [] if value < 0 => {
                p.rows.push(Row {
                    date: bill.due,
                    description: name.clone(),
                    amount: value,
                    currency: a.currency.clone(),
                    estimated: true,
                });
                p.added += 1;
            }
            _ => p.review.push(Review::bill(Reason::AmbiguousBill, bill)),
        }
    }
    if p.added != 0 || p.updated != 0 {
        // all edits replace their original slot or append until this final sort
        let mut indexed: Vec<_> = p.rows.into_iter().enumerate().collect();
        indexed.sort_by_key(|(_, row)| std::cmp::Reverse(row.date));
        (p.origins, p.rows) = indexed.into_iter().unzip();
    }
    Ok(p)
}
#[cfg(test)]
fn fixture(s: &Snapshot) -> Evidence<'_> {
    Evidence::new(s, NaiveDate::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Account, Bill, Kind};
    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, d).unwrap()
    }
    fn row(d: u32, label: &str, value: i64) -> Row {
        Row {
            description: label.into(),
            date: day(d),
            amount: value,
            estimated: true,
            currency: "EUR".into(),
        }
    }
    fn sample() -> Snapshot {
        Snapshot {
            accounts: vec![Account {
                id: "a".into(),
                kind: Kind::Bank,
                currency: "EUR".into(),
                balance: 10000,
                expected_balance: false,
                name: "first".into(),
            }],
            entries: vec![Entry {
                id: "1".into(),
                account: "a".into(),
                date: day(4),
                amount: -1500,
                pending: false,
                bill_month: None,
                description: "Gym".into(),
            }],
            bills: vec![],
        }
    }
    fn sheet_budget() -> Budget {
        toml::from_str(r#"sheet_cash = { from = "2026-01-02", currency = "EUR", label = "Cash" }"#)
            .unwrap()
    }

    fn reasons(p: &Plan) -> Vec<Reason> {
        p.review.iter().map(|r| r.reason).collect()
    }

    fn confirmed(d: u32, name: &str, amount: i64) -> Row {
        Row {
            estimated: false,
            ..row(d, name, amount)
        }
    }

    #[test]
    fn sheet_cash_counts_confirmed_movements_once_and_keeps_plans_separate() -> Result<()> {
        let rows = [
            confirmed(1, "Cash", 1200),
            confirmed(2, "Cash", 5000),
            confirmed(3, "Lunch (cash)", -1300),
            confirmed(3, "Cashback", -2500),
            confirmed(3, "Gym", -1000),
            confirmed(6, "Late (cash)", -100),
            Row {
                currency: "BRL".into(),
                ..confirmed(3, "Cash", 300)
            },
            row(5, "Museum (cash)", -800),
        ];
        let f = forecast(&sample(), &rows, &sheet_budget(), day(4), day(6))?;
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].current, f[0].closing), (13700, 12900));
        Ok(())
    }

    #[test]
    fn reject_duplicate_missing_negative_or_conflicting_cash() {
        let b = sheet_budget();
        let opening = confirmed(2, "Cash", 500);
        let invalid = |rows: &[Row]| forecast(&sample(), rows, &b, day(4), day(5)).is_err();
        assert!(invalid(&[]));
        assert!(invalid(&[opening.clone(), opening.clone()]));
        assert!(invalid(&[
            opening.clone(),
            confirmed(3, "Lunch (cash)", -600)
        ]));
        let mut both = sheet_budget();
        both.cash.insert("EUR".into(), 500);
        assert!(forecast(&sample(), &[opening], &both, day(4), day(5)).is_err());
    }

    #[test]
    fn bank_debits_cannot_claim_a_manual_cash_row_or_create_cash() -> Result<()> {
        let b = sheet_budget();
        let mut s = sample();
        let old = [confirmed(4, "Shopping (cash)", -1500)];
        let p = plan(&fixture(&s), &old, &b, day(1), day(31), &History::new())?;
        assert!(p.matched.is_empty());
        assert_eq!(reasons(&p), [Reason::AmbiguousEstimate]);
        s.entries[0].description = "Fake (Cash)".into();
        let p = plan(&fixture(&s), &[], &b, day(1), day(31), &History::new())?;
        assert!(p.rows.is_empty());
        assert_eq!(reasons(&p), [Reason::CashLabel]);
        Ok(())
    }

    #[test]
    fn lowest_balance_precedes_income_and_cash_counts_once() -> Result<()> {
        let mut b = Budget::default();
        b.cash.insert("EUR".into(), 500);
        b.daily.insert("EUR".into(), 100);
        b.reserve.insert("EUR".into(), 2000);
        let rows = [
            row(4, "Rent", -8000),
            row(5, "Stipend", 10000),
            Row {
                estimated: false,
                ..row(4, "Gym", -1500)
            },
        ];
        let f = forecast(&sample(), &rows, &b, day(3), day(6))?;
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].current, f[0].lowest, f[0].remaining, f[0].closing),
            (10500, 2300, 300, 12100)
        );
        Ok(())
    }
    #[test]
    fn updates_estimate_preserving_label_and_replay() -> Result<()> {
        let mut b = Budget::default();
        b.aliases.insert("Gym".into(), "Monthly fee".into());
        let s = sample();
        let p = plan(
            &fixture(&s),
            &[row(6, "Monthly fee", -1500)],
            &b,
            day(1),
            day(31),
            &History::new(),
        )?;
        assert_eq!((p.added, p.updated, p.matched.len()), (0, 1, 1));
        assert_eq!(
            p.rows[0],
            Row {
                estimated: false,
                ..row(4, "Monthly fee", -1500)
            }
        );
        let again = plan(&fixture(&s), &p.rows, &b, day(1), day(31), &History::new())?;
        assert_eq!((again.added, again.updated), (0, 0));
        assert_eq!(again.rows, p.rows);
        Ok(())
    }
    #[test]
    fn reviewed_transfer_skips_only_the_specified_pair() -> Result<()> {
        let mut s = sample();
        s.accounts.push(Account {
            id: "b".into(),
            ..s.accounts[0].clone()
        });
        s.entries.push(Entry {
            account: "b".into(),
            amount: 1500,
            ..s.entries[0].clone()
        });
        s.entries.push(Entry {
            id: "conversion".into(),
            amount: 1500,
            description: "Conversion".into(),
            ..s.entries[0].clone()
        });
        let b: Budget = toml::from_str(
            r#"
            [[reviewed]]
            date="2026-01-04"
            currency="EUR"
            amount=1500
            action.transfer.debit={account="a", id="1"}
            action.transfer.credit={account="b", id="1"}
        "#,
        )?;
        let existing = [confirmed(4, "Converted money", 1500)];
        let check =
            |s: &Snapshot| plan(&fixture(s), &existing, &b, day(1), day(31), &History::new());
        let p = check(&s)?;
        assert!(p.review.is_empty());
        assert_eq!(p.rows, existing);
        assert_eq!(p.matched.len(), 1);
        assert_eq!(p.matched[0].id, "conversion");
        s.entries[1].amount = 1300;
        assert!(!check(&s)?.review.is_empty());
        s.entries[1].amount = 1500;
        s.entries[1].pending = true;
        assert!(!check(&s)?.review.is_empty());
        s.entries.remove(1);
        assert!(!check(&s)?.review.is_empty());
        Ok(())
    }
    #[test]
    fn reviewed_receipts_remain_separate_and_replay_once() -> Result<()> {
        let mut s = sample();
        s.accounts.push(Account {
            id: "b".into(),
            ..s.accounts[0].clone()
        });
        s.entries[0].amount = 1234;
        s.entries.push(Entry {
            account: "b".into(),
            ..s.entries[0].clone()
        });
        let b: Budget = toml::from_str(
            r#"
            [[reviewed]]
            date="2026-01-04"
            currency="EUR"
            amount=1234
            action.receipts=[
              {reference={account="a", id="1"}, label="Shared bill (A)"},
              {reference={account="b", id="1"}, label="Shared bill (B)"}
            ]
        "#,
        )?;
        let check = |s: &Snapshot, old: &[Row]| {
            plan(&fixture(s), old, &b, day(1), day(31), &History::new())
        };
        let expense = confirmed(3, "Store", -4000);
        let p = check(&s, std::slice::from_ref(&expense))?;
        assert!(p.review.is_empty());
        assert_eq!((p.added, p.matched.len()), (2, 2));
        assert_eq!(
            p.rows,
            vec![
                confirmed(4, "Shared bill (A)", 1234),
                confirmed(4, "Shared bill (B)", 1234),
                expense
            ]
        );
        let replay = check(&s, &p.rows)?;
        assert!(replay.review.is_empty());
        assert_eq!((replay.added, replay.updated), (0, 0));
        assert_eq!(check(&s, &p.rows[..1])?.added, 1);
        assert!(
            !check(&s, &[confirmed(4, "Manual payment", 1234)])?
                .review
                .is_empty()
        );
        assert!(
            !check(&s, &[confirmed(4, "Shared bill (B)", 1200)])?
                .review
                .is_empty()
        );
        assert!(
            !check(&s, &[p.rows[0].clone(), p.rows[0].clone()])?
                .review
                .is_empty()
        );
        let unreviewed = plan(
            &fixture(&s),
            &[],
            &Budget::default(),
            day(1),
            day(31),
            &History::new(),
        )?;
        assert!(!unreviewed.review.is_empty());
        s.entries[1].amount = 3000;
        assert!(!check(&s, &[])?.review.is_empty());
        Ok(())
    }
    #[test]
    fn financed_bill_needs_exact_evidence_and_keeps_later_bills() -> Result<()> {
        let mut s = sample();
        s.accounts.push(Account {
            id: "cc".into(),
            kind: Kind::Card,
            ..s.accounts[0].clone()
        });
        s.bills.push(Bill {
            account: "cc".into(),
            due: day(5),
            amount: 3400,
            closed: true,
            needs_review: false,
        });
        let b: Budget = toml::from_str(
            r#"
            [card_labels]
            cc="Card"
            [[reviewed]]
            date="2026-01-04"
            currency="EUR"
            amount=1500
            action.financed_bill.debit={account="a",id="1"}
            action.financed_bill.card="cc"
            action.financed_bill.due="2026-01-05"
            action.financed_bill.statement=3400
            action.financed_bill.payment_label="Card (partial)"
        "#,
        )?;
        let paid = confirmed(5, "Card (partial)", -1500);
        let check = |s: &Snapshot, rows: &[Row]| {
            plan(&fixture(s), rows, &b, day(1), day(31), &History::new())
        };
        let rows = std::slice::from_ref(&paid);
        let p = check(&s, rows)?;
        assert!(p.review.is_empty());
        assert_eq!(p.rows, rows);
        assert_eq!(p.matched, s.entries);
        assert_eq!((p.added, p.updated), (0, 0));
        assert_eq!(
            forecast(&s, &p.rows, &b, day(6), day(31))?[0].remaining,
            10000
        );
        for conflict in [
            vec![],
            vec![row(5, "Card (partial)", -1500)],
            vec![confirmed(5, "Card (partial)", -1400)],
            vec![paid.clone(), paid.clone()],
            vec![paid.clone(), row(5, "Card", -3400)],
        ] {
            assert!(!check(&s, &conflict)?.review.is_empty());
        }
        let mut changed = s.clone();
        changed.entries[0].pending = true;
        assert!(!check(&changed, rows)?.review.is_empty());
        changed = s.clone();
        changed.bills[0].amount += 1;
        assert!(!check(&changed, rows)?.review.is_empty());
        changed.bills.clear();
        assert!(!check(&changed, rows)?.review.is_empty());
        s.bills.push(s.bills[0].clone());
        assert!(!check(&s, rows)?.review.is_empty());
        s.bills[1].due = day(25);
        s.bills[1].amount = 600;
        let later = check(&s, rows)?;
        assert!(later.review.is_empty());
        assert_eq!(later.rows, [row(25, "Card", -600), paid]);
        Ok(())
    }

    #[test]
    fn ignores_pending_cards_and_same_currency_transfer_pairs() -> Result<()> {
        let mut s = sample();
        s.accounts.push(Account {
            id: "b".into(),
            ..s.accounts[0].clone()
        });
        s.accounts.push(Account {
            id: "cc".into(),
            kind: Kind::Card,
            ..s.accounts[0].clone()
        });
        s.entries[0].description = "transfer".into();
        s.entries.push(Entry {
            account: "b".into(),
            amount: 1500,
            ..s.entries[0].clone()
        });
        s.entries.push(Entry {
            account: "cc".into(),
            ..s.entries[0].clone()
        });
        s.entries.push(Entry {
            id: "2".into(),
            pending: true,
            ..s.entries[0].clone()
        });
        s.bills.push(Bill {
            account: "cc".into(),
            due: day(18),
            amount: 1700,
            closed: false,
            needs_review: false,
        });
        let mut b = Budget::default();
        b.transfers.push("transfer".into());
        b.card_labels.insert("cc".into(), "Card".into());
        let p = plan(&fixture(&s), &[], &b, day(1), day(31), &History::new())?;
        assert_eq!(p.rows, vec![row(18, "Card", -1700)]);
        assert!(p.review.is_empty());
        s.bills[0].needs_review = true;
        let disputed = plan(&fixture(&s), &[], &b, day(1), day(31), &History::new())?;
        assert!(disputed.rows.is_empty());
        assert_eq!(disputed.review.len(), 1);
        Ok(())
    }
    #[test]
    fn identical_looking_conflicts_are_counted_per_transaction() -> Result<()> {
        let mut s = sample();
        s.entries.push(Entry {
            id: "2".into(),
            ..s.entries[0].clone()
        });
        let old = [row(4, "Gym", -1500), row(4, "Gym", -1500)];
        let b = Budget::default();
        let p = plan(&fixture(&s), &old, &b, day(1), day(31), &History::new())?;
        assert_eq!(reasons(&p), [Reason::AmbiguousEstimate; 2]);
        let unique: std::collections::BTreeSet<_> = p.review.iter().collect();
        assert_eq!(
            unique.len(),
            2,
            "a set of reviews must keep both transactions"
        );
        let first = &p.review[0];
        assert_eq!(
            (first.account.as_deref(), first.entry.as_deref()),
            (Some("a"), Some("1"))
        );
        assert_eq!(first.to_string(), "2026-01-04 EUR -1500 ambiguous estimate");
        let json = serde_json::to_value(first)?;
        assert_eq!(json["reason"], "ambiguous_estimate");
        assert_eq!(json["amount"], -1500);
        Ok(())
    }
    #[test]
    fn distinct_failed_rules_on_the_same_day_are_counted_separately() -> Result<()> {
        let b: Budget = toml::from_str(
            r#"
            [[reviewed]]
            date="2025-12-22"
            currency="EUR"
            amount=500
            action.receipts=[]
            [[reviewed]]
            date="2026-01-04"
            currency="EUR"
            amount=1500
            action.transfer.debit={account="a", id="1"}
            action.transfer.credit={account="b", id="1"}
            [[reviewed]]
            date="2026-01-04"
            currency="EUR"
            amount=1500
            action.transfer.debit={account="a", id="2"}
            action.transfer.credit={account="b", id="2"}
            "#,
        )?;
        let p = plan(
            &fixture(&sample()),
            &[],
            &b,
            day(1),
            day(31),
            &History::new(),
        )?;
        assert_eq!(reasons(&p), [Reason::ReviewedTransferMismatch; 2]);
        let items: std::collections::BTreeSet<_> = p.review.iter().collect();
        assert_eq!(items.len(), 2);
        let json = serde_json::to_value(items)?;
        assert_eq!(json[0]["rule"], 2);
        assert_eq!(json[1]["rule"], 3);
        Ok(())
    }
    #[test]
    fn repeated_card_check_collapses_across_months() -> Result<()> {
        let mut s = sample();
        s.accounts.push(Account {
            id: "cc".into(),
            kind: Kind::Card,
            ..s.accounts[0].clone()
        });
        s.entries = vec![Entry {
            account: "cc".into(),
            pending: true,
            ..s.entries[0].clone()
        }];
        let b = Budget::default();
        let january = plan(&fixture(&s), &[], &b, day(1), day(31), &History::new())?;
        let february = plan(
            &fixture(&s),
            &[],
            &b,
            "2026-02-01".parse()?,
            "2026-02-28".parse()?,
            &History::new(),
        )?;
        let all: std::collections::BTreeSet<_> =
            january.review.iter().chain(&february.review).collect();
        assert_eq!(all.len(), 1);
        assert_eq!(
            all.first().unwrap().to_string(),
            "card has unassigned pending charges"
        );
        Ok(())
    }
    #[test]
    fn manual_description_and_amount_conflicts_are_preserved() -> Result<()> {
        let mut s = sample();
        let old = Row {
            estimated: false,
            ..row(4, "My label", -1500)
        };
        let p = plan(
            &fixture(&s),
            std::slice::from_ref(&old),
            &Budget::default(),
            day(1),
            day(31),
            &History::new(),
        )?;
        assert_eq!(p.rows, vec![old.clone()]);
        let mut hist = History::new();
        hist.applied
            .insert(("a".into(), "1".into()), s.entries[0].clone());
        s.entries[0].amount = -1510;
        let p = plan(
            &fixture(&s),
            std::slice::from_ref(&old),
            &Budget::default(),
            day(1),
            day(31),
            &hist,
        )?;
        assert_eq!(p.rows, vec![old]);
        assert_eq!(reasons(&p), [Reason::ChangedAfterApply]);
        Ok(())
    }
}

#[cfg(test)]
mod coverage {
    use super::*;
    #[test]
    fn missing_pending_invoice_is_a_review_item() {
        let mut s = Snapshot::default();
        s.accounts.push(Account {
            id: "cc".into(),
            kind: Kind::Card,
            name: "card".into(),
            currency: "BRL".into(),
            balance: 6300,
            expected_balance: false,
        });
        s.entries.push(Entry {
            id: "id".into(),
            account: "cc".into(),
            amount: -5200,
            date: "2026-01-11".parse().unwrap(),
            pending: true,
            description: "test".into(),
            bill_month: None,
        });
        let p = plan(
            &fixture(&s),
            &[],
            &Budget::default(),
            "2026-01-01".parse().unwrap(),
            "2026-01-31".parse().unwrap(),
            &History::new(),
        )
        .unwrap();
        assert_eq!(p.review.len(), 1);
        assert_eq!(p.review[0].reason, Reason::UnassignedCardCharges);
        assert_eq!(p.review[0].account.as_deref(), Some("cc"));
    }
    #[test]
    fn incomplete_transfer_and_new_description_held() {
        let mut s = Snapshot::default();
        s.accounts.push(Account {
            id: "bank".into(),
            kind: Kind::Bank,
            name: "bank".into(),
            currency: "EUR".into(),
            balance: 6300,
            expected_balance: false,
        });
        s.entries.push(Entry {
            id: "id".into(),
            account: "bank".into(),
            amount: -5200,
            date: "2026-01-11".parse().unwrap(),
            pending: false,
            description: "wire".into(),
            bill_month: None,
        });
        let b = Budget {
            transfers: vec!["wire".into()],
            ..Budget::default()
        };
        let p = plan(
            &fixture(&s),
            &[],
            &b,
            "2026-01-01".parse().unwrap(),
            "2026-01-31".parse().unwrap(),
            &History::new(),
        )
        .unwrap();
        assert_eq!(p.review.len(), 1);
        assert_eq!(p.review[0].reason, Reason::UnpairedTransfer);
        assert!(p.rows.is_empty());
    }
}

#[test]
fn overdue_unpaid_expense_must_not_inflate_spending_room() -> Result<()> {
    let mut b = Budget::default();
    b.cash.insert("EUR".into(), 10_000);
    let date: NaiveDate = "2026-03-14".parse()?;
    let overdue = Row {
        date,
        amount: -3600,
        description: "Unpaid".into(),
        currency: "EUR".into(),
        estimated: true,
    };
    let past_income = Row {
        amount: 9999,
        ..overdue.clone()
    };
    let later = date.succ_opt().unwrap();
    let result = forecast(
        &Snapshot::default(),
        &[overdue, past_income],
        &b,
        later,
        later,
    )?;
    assert_eq!(result[0].remaining, 6400);
    Ok(())
}

#[test]
fn month_figures_count_only_estimates_still_due_this_month() -> Result<()> {
    let mut b = Budget::default();
    b.cash.insert("EUR".into(), 10_000);
    b.cash.insert("BRL".into(), 50_000);
    b.reserve.insert("EUR".into(), 1_000);
    let today: NaiveDate = "2026-03-14".parse()?;
    let estimate = |date: &str, amount: i64, currency: &str| Row {
        date: date.parse().unwrap(),
        amount,
        description: "Planned".into(),
        currency: currency.into(),
        estimated: true,
    };
    let rows = [
        estimate("2026-03-20", 30_000, "EUR"),
        estimate("2026-03-25", -36_000, "EUR"),
        estimate("2026-03-10", -2_000, "EUR"),
        estimate("2026-03-10", 7_777, "EUR"),
        estimate("2026-04-02", -5_000, "EUR"),
        estimate("2026-03-31", -10_000, "BRL"),
        Row {
            estimated: false,
            ..estimate("2026-03-15", -4_444, "EUR")
        },
    ];
    let until: NaiveDate = "2026-03-31".parse()?;
    let figures = month_figures(&Snapshot::default(), &rows, &b, today, until)?;
    let brl = &figures[0];
    assert_eq!(
        (brl.currency.as_str(), brl.current, brl.spendable),
        ("BRL", 50_000, 40_000)
    );
    assert_eq!((brl.expected_income, brl.expected_expenses), (0, 10_000));
    let eur = &figures[1];
    assert_eq!((eur.currency.as_str(), eur.current), ("EUR", 10_000));
    // 10000 - 2000 overdue + 30000 - 36000 leaves a low of 2000, then the reserve
    assert_eq!(eur.spendable, 1_000);
    assert_eq!(
        (eur.expected_income, eur.expected_expenses),
        (30_000, 38_000)
    );
    Ok(())
}
