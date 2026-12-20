//! The daily check: plan every loaded month, forecast spending room and optionally apply.

pub mod agent;
mod telegram;

use crate::{
    budget::{self, Outlook, Plan},
    config::Settings,
    sheets::{self, Month, Row, Workbook},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Months, NaiveDate};
use serde::Serialize;
use std::collections::BTreeSet;

/// Projected balances up to one horizon date.
#[derive(Debug, Serialize)]
pub struct Horizon {
    pub label: &'static str,
    pub until: NaiveDate,
    pub balances: Vec<Outlook>,
}

/// Figures from today through the end of the current month or the budget end.
#[derive(Debug, Serialize)]
pub struct MonthOutlook {
    pub until: NaiveDate,
    pub balances: Vec<MonthFigures>,
}

/// One currency in minor units. Expenses include overdue estimates and are positive.
#[derive(Debug, Serialize)]
pub struct MonthFigures {
    pub currency: String,
    pub current: i64,
    pub spendable: i64,
    pub expected_income: i64,
    pub expected_expenses: i64,
}

/// Result of [`daily`]. `summary` is the plain-text summary for the CLI and JSON output.
#[derive(Debug, Serialize)]
pub struct Daily {
    pub date: NaiveDate,
    pub summary: String,
    /// Matched transactions whose bank reference is provisional.
    pub provisional: usize,
    pub review: BTreeSet<budget::Review>,
    pub added: usize,
    pub updated: usize,
    pub applied: bool,
    /// Empty while any item needs review.
    pub forecasts: Vec<Horizon>,
    /// The rest of the current month. Null for historical or blocked runs.
    pub month: Option<MonthOutlook>,
    #[serde(skip)]
    notes: Vec<Note>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Write the planned changes when nothing needs review.
    pub apply: bool,
    /// Override the configured planning end.
    pub until: Option<NaiveDate>,
}

fn horizons(
    today: NaiveDate,
    end: NaiveDate,
    next: Option<NaiveDate>,
) -> Vec<(&'static str, NaiveDate)> {
    let mut result = Vec::new();
    if let Some(day_before) = next
        .filter(|d| *d > today && *d <= end)
        .and_then(|d| d.pred_opt())
    {
        result.push(("Before stipend", day_before));
    }
    if let Some(d) = today
        .checked_add_months(Months::new(3))
        .filter(|d| *d < end)
    {
        result.push(("Three months", d));
    }
    result.push(("Budget end", end));
    result
}

fn amount(n: i64) -> String {
    let v = n.unsigned_abs();
    format!("{}{}.{:02}", if n < 0 { "-" } else { "" }, v / 100, v % 100)
}

fn last_day(month: NaiveDate) -> Result<NaiveDate> {
    month
        .checked_add_months(Months::new(1))
        .and_then(|d| d.pred_opt())
        .context("month out of range")
}

#[derive(Debug)]
enum Note {
    Expected(String),
    Financed {
        currency: String,
        due: NaiveDate,
        principal: i64,
    },
}

impl Note {
    fn plain(&self) -> String {
        match self {
            Self::Expected(name) => {
                format!("{name} expected balance may include pending activity.")
            }
            Self::Financed {
                currency,
                due,
                principal,
            } => format!(
                "{currency} {} financed on the {due} statement. Forecast excludes any installments and fees missing from later bills or estimates.",
                amount(*principal)
            ),
        }
    }
}

fn financing_note(rule: &budget::Reviewed, today: NaiveDate) -> Option<Note> {
    let (currency, due, principal) = rule.financing()?;
    (due <= today).then(|| Note::Financed {
        currency: currency.to_owned(),
        due,
        principal,
    })
}

/// The first month to reconcile: the previous month during the first week, if loaded.
fn first_month(today: NaiveDate, tabs: &[NaiveDate]) -> NaiveDate {
    let current = today.with_day(1).expect("day one exists in every month");
    match current.checked_sub_months(Months::new(1)) {
        Some(previous) if today.day() <= 7 && tabs.contains(&previous) => previous,
        _ => current,
    }
}

/// Confirmed cash rows from months before the reconciliation window.
fn earlier_cash(
    conf: &Settings,
    book: &Workbook,
    today: NaiveDate,
    first: NaiveDate,
) -> Result<Vec<Row>> {
    let Some(cash) = &conf.budget.sheet_cash else {
        return Ok(vec![]);
    };
    ensure!(
        (0..=3660).contains(&(today - cash.from).num_days()),
        "cash opening must be within the last ten years"
    );
    let mut rows = vec![];
    let mut month = cash.from.with_day(1).context("invalid cash start")?;
    while month < first {
        rows.extend(
            book.read(month)?
                .rows
                .into_iter()
                .filter(|row| !row.estimated && cash.tagged(&row.currency, &row.description)),
        );
        month = month
            .checked_add_months(Months::new(1))
            .context("invalid cash month")?;
    }
    Ok(rows)
}

fn summary(report: &Daily) -> String {
    let mut lines = vec![format!("Finance {}", report.date)];
    if report.review.is_empty() {
        lines.push(format!(
            "{} • {} new, {} updated",
            if report.applied { "Applied" } else { "Preview" },
            report.added,
            report.updated
        ));
        let join = |values: &[Outlook], pick: fn(&Outlook) -> i64| {
            values
                .iter()
                .map(|f| format!("{} {}", f.currency, amount(pick(f))))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        if let Some(first) = report.forecasts.first() {
            lines.push(format!("Now  {}", join(&first.balances, |f| f.current)));
        }
        for h in &report.forecasts {
            lines.push(format!(
                "{} ({})  room {}, end {}",
                h.label,
                h.until,
                join(&h.balances, |f| f.remaining),
                join(&h.balances, |f| f.closing)
            ));
        }
        lines.extend(report.notes.iter().map(Note::plain));
    } else {
        lines.push(format!(
            "{} items need review. No writes or forecast.",
            report.review.len()
        ));
    }
    if report.provisional > 0 {
        lines.push(format!(
            "Review transactions without a bank reference ({}).",
            report.provisional
        ));
    }
    lines.join("\n")
}

/// Bank names are provider data. Only short, plain names reach the summary.
fn display_name(bank: &str) -> &str {
    if bank.len() <= 48 && bank.chars().all(|c| c.is_alphanumeric() || c == ' ') {
        bank
    } else {
        "Bank"
    }
}

/// Plan the loaded months, forecast each horizon and, if requested and nothing
/// needs review, write the months one by one. A failed month leaves earlier
/// months written.
pub fn daily(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    options: Options,
) -> Result<Daily> {
    ensure!(
        !options.apply || !conf.require_agent,
        "agent decisions required, use finance execute"
    );
    let window = Window::load(conf, store, today, options.until, None)?;
    let evidence = budget::Evidence::new(&window.snapshot, today);
    let plans = window
        .months
        .iter()
        .map(|before| window.suggest(before, &evidence))
        .collect::<Result<Vec<_>>>()?;
    window.finish(store, plans, options.apply, None)
}

/// One consistent read of all inputs to either the planner or an agent review.
struct Window<'a> {
    conf: &'a Settings,
    book: Workbook<'a>,
    snapshot: crate::Snapshot,
    history: crate::store::History,
    today: NaiveDate,
    end: NaiveDate,
    cash: Vec<Row>,
    months: Vec<Month>,
    // a historical run checks the later confirmed balances without planning their rows
    balance_only: Vec<Month>,
}

impl<'a> Window<'a> {
    fn load(
        conf: &'a Settings,
        store: &Store,
        today: NaiveDate,
        until: Option<NaiveDate>,
        review_month: Option<NaiveDate>,
    ) -> Result<Self> {
        crate::app::require_fresh(store, today)?;
        let book = Workbook::open(conf.sheets()?)?;
        let tabs = book.months();
        let end = match review_month.map(|_| today).or(until).or(conf.planning_end) {
            Some(end) => end,
            None => last_day(*tabs.last().context("no budget horizon")?)?,
        };
        ensure!(
            (0..=3660).contains(&(end - today).num_days()),
            "invalid budget end date"
        );
        let snapshot = store.review_snapshot()?;
        let history = store.history()?;
        let first = match review_month {
            Some(month) => {
                ensure!(
                    month.day() == 1
                        && month < today.with_day(1).context("invalid date")?
                        && (today - month).num_days() <= 3660,
                    "select the first day of a past month within ten years"
                );
                month
            }
            None => first_month(today, &tabs),
        };
        let cash = earlier_cash(conf, &book, today, first)?;
        let mut months = vec![];
        let mut month = first;
        while month <= end {
            months.push(book.read(month)?);
            month = month
                .checked_add_months(Months::new(1))
                .context("invalid date")?;
        }
        let balance_only = if review_month.is_some() {
            let later = months.split_off(1);
            for m in &later {
                store.require_settled(m.month)?;
            }
            later
        } else {
            Vec::new()
        };
        Ok(Self {
            conf,
            book,
            snapshot,
            history,
            today,
            end,
            cash,
            months,
            balance_only,
        })
    }

    fn suggest(&self, before: &Month, evidence: &budget::Evidence<'_>) -> Result<Plan> {
        budget::plan(
            evidence,
            &before.rows,
            &self.conf.budget,
            before.month,
            last_day(before.month)?,
            &self.history,
        )
    }

    fn finish(
        self,
        store: &mut Store,
        plans: Vec<Plan>,
        apply: bool,
        opening: Option<&sheets::Opening>,
    ) -> Result<Daily> {
        ensure!(self.months.len() == plans.len(), "missing monthly plan");
        if apply
            && opening.is_some()
            && plans.iter().all(|p| p.review.is_empty())
            && plans
                .iter()
                .any(|p| p.added != 0 || p.updated != 0 || !p.matched.is_empty())
        {
            let first = self.months.first().context("missing review month")?.month;
            ensure!(
                earlier_cash(self.conf, &self.book, self.today, first)? == self.cash,
                "cash rows changed, request a fresh proposal"
            );
            self.book
                .verify_months(self.months.iter().chain(&self.balance_only))?;
        }
        let historical = !self.balance_only.is_empty();
        let Self {
            conf,
            book,
            snapshot,
            today,
            end,
            cash: mut planned,
            months,
            ..
        } = self;
        let months: Vec<_> = months.into_iter().zip(plans).collect();
        let mut review = BTreeSet::new();
        let mut batches = Vec::new();
        for (before, plan) in &months {
            batches.push(sheets::Batch::new(before, plan)?);
            review.extend(plan.review.iter().cloned());
            planned.extend(plan.rows.iter().cloned());
        }
        let mut report = Daily {
            date: today,
            summary: String::new(),
            provisional: months
                .iter()
                .flat_map(|(_, plan)| &plan.matched)
                .filter(|e| e.is_provisional())
                .count(),
            review,
            added: months.iter().map(|(_, plan)| plan.added).sum(),
            updated: months.iter().map(|(_, plan)| plan.updated).sum(),
            applied: false,
            forecasts: vec![],
            month: None,
            notes: vec![],
        };
        if report.review.is_empty() && !historical {
            let stipend = conf.stipend_label.as_ref().and_then(|label| {
                planned
                    .iter()
                    .filter(|r| {
                        r.estimated
                            && r.amount > 0
                            && r.date > today
                            && r.description.starts_with(label)
                    })
                    .map(|r| r.date)
                    .min()
            });
            let forecast =
                |until| budget::forecast(&snapshot, &planned, &conf.budget, today, until);
            for (label, until) in horizons(today, end, stipend) {
                report.forecasts.push(Horizon {
                    label,
                    until,
                    balances: forecast(until)?,
                });
            }
            let until = last_day(today.with_day(1).context("invalid date")?)?.min(end);
            report.month = Some(MonthOutlook {
                until,
                balances: forecast(until)?
                    .into_iter()
                    .map(|o| MonthFigures {
                        currency: o.currency,
                        current: o.current,
                        spendable: o.remaining,
                        expected_income: o.expected_income,
                        expected_expenses: o.expected_expenses,
                    })
                    .collect(),
            });
            let expected: BTreeSet<_> = snapshot
                .accounts
                .iter()
                .filter(|a| a.expected_balance && !conf.budget.exclude_accounts.contains(&a.id))
                .map(|a| display_name(&a.name))
                .collect();
            report.notes.extend(
                expected
                    .into_iter()
                    .map(|name| Note::Expected(name.to_owned())),
            );
            report.notes.extend(
                conf.budget
                    .reviewed
                    .iter()
                    .filter_map(|rule| financing_note(rule, today)),
            );
        }
        if apply && report.review.is_empty() {
            for batch in &batches {
                crate::app::commit(store, &book, batch, opening)?;
            }
            report.applied = true;
        }
        report.summary = summary(&report);
        if historical {
            report.summary.push_str(&format!(
                "\nHistorical review for {} only. No forecast.",
                months[0].0.month
            ));
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    #[test]
    fn daily_rejects_stale_data_before_accessing_the_sheet() -> Result<()> {
        let conf: Settings = toml::from_str("database = ':memory:'")?;
        let mut store = Store::open(&conf.database)?;
        for apply in [false, true] {
            let options = Options { apply, until: None };
            let err = daily(&conf, &mut store, date("2026-03-01"), options).unwrap_err();
            assert!(err.to_string().contains("data stale"), "{err}");
        }
        Ok(())
    }

    #[test]
    fn report_qualifies_financed_principal_without_guessing_installments() {
        let reviewed: budget::Reviewed = toml::from_str(
            r#"
            date="2026-01-04"
            currency="EUR"
            amount=1500
            action.financed_bill.debit={account="a",id="1"}
            action.financed_bill.card="cc"
            action.financed_bill.due="2026-01-05"
            action.financed_bill.statement=3400
            action.financed_bill.payment_label="Card (partial)"
        "#,
        )
        .unwrap();
        let due = date("2026-01-05");
        assert!(financing_note(&reviewed, due.pred_opt().unwrap()).is_none());
        let note = financing_note(&reviewed, due).unwrap().plain();
        assert!(note.contains("EUR 19.00 financed") && note.contains("installments and fees"));
    }

    #[test]
    fn report_intervals_end_before_the_stipend_and_clamp_at_budget_end() {
        let start = date("2026-01-01");
        let end = date("2026-08-31");
        let next = date("2026-01-16");
        let periods = horizons(start, end, Some(next));
        assert_eq!(
            periods,
            vec![
                ("Before stipend", next.pred_opt().unwrap()),
                ("Three months", date("2026-04-01")),
                ("Budget end", end)
            ]
        );
        assert_eq!(horizons(start, next, None), vec![("Budget end", next)]);
    }

    #[test]
    fn previous_month_only_in_the_first_week_and_when_loaded() {
        let tabs = [date("2026-02-01"), date("2026-03-01")];
        assert_eq!(first_month(date("2026-03-07"), &tabs), date("2026-02-01"));
        assert_eq!(first_month(date("2026-03-08"), &tabs), date("2026-03-01"));
        assert_eq!(
            first_month(date("2026-03-02"), &tabs[1..]),
            date("2026-03-01")
        );
    }

    fn outlook(current: i64, remaining: i64) -> Outlook {
        Outlook {
            currency: "EUR".into(),
            current,
            lowest: remaining,
            low_date: date("2026-03-02"),
            remaining,
            closing: current,
            expected_income: 0,
            expected_expenses: 0,
        }
    }

    #[test]
    fn summary_lists_horizons_notes_and_provisional_references() {
        let today = date("2026-03-01");
        let mut report = Daily {
            date: today,
            summary: String::new(),
            provisional: 2,
            review: BTreeSet::new(),
            added: 3,
            updated: 1,
            applied: false,
            month: None,
            notes: vec![Note::Expected("N26".into())],
            forecasts: vec![Horizon {
                label: "Budget end",
                until: date("2026-03-31"),
                balances: vec![outlook(12345, -50)],
            }],
        };
        let text = summary(&report);
        assert_eq!(
            text,
            "Finance 2026-03-01\nPreview • 3 new, 1 updated\nNow  EUR 123.45\n\
             Budget end (2026-03-31)  room EUR -0.50, end EUR 123.45\nN26 expected balance may include pending activity.\n\
             Review transactions without a bank reference (2)."
        );
        report.provisional = 0;
        report.review = [0, 1]
            .map(|index| {
                budget::Review::rule(
                    budget::Reason::ReviewedTransferMismatch,
                    today,
                    "EUR",
                    index,
                )
            })
            .into();
        assert_eq!(
            summary(&report),
            "Finance 2026-03-01\n2 items need review. No writes or forecast."
        );
    }

    #[test]
    fn only_plain_short_bank_names_reach_the_summary() {
        assert_eq!(display_name("N26"), "N26");
        assert_eq!(display_name("Evil <b>link</b>"), "Bank");
        assert_eq!(display_name(&"x".repeat(49)), "Bank");
    }
}
