//! The daily check: plan every loaded month, forecast spending room and optionally apply.

use crate::{
    budget::{self, Outlook, Plan},
    config::Settings,
    sheets::{self, Month, Row},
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

/// Result of [`daily`]. `summary` is the plain-text message for notifications.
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

fn financing_note(rule: &budget::Reviewed, today: NaiveDate) -> Option<String> {
    let (currency, due, principal) = rule.financing()?;
    (due <= today).then(|| format!(
        "{currency} {} financed on the {due} statement. Forecast excludes any installments and fees missing from later bills or estimates.",
        amount(principal)
    ))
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
    sheet: &sheets::Config,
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
            sheets::read(sheet, month)?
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

fn summary(report: &Daily, notes: impl IntoIterator<Item = String>) -> String {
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
                "{} ({})  {}",
                h.label,
                h.until,
                join(&h.balances, |f| f.remaining)
            ));
        }
        lines.extend(notes);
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
    crate::app::require_fresh(store, today)?;
    let sheet = conf.sheets()?;
    let tabs = sheets::list_months(sheet)?;
    let end = match options.until.or(conf.planning_end) {
        Some(end) => end,
        None => last_day(*tabs.last().context("no budget horizon")?)?,
    };
    ensure!(
        (0..=3660).contains(&(end - today).num_days()),
        "invalid budget end date"
    );
    let snapshot = store.read()?;
    let history = store.history()?;
    let first = first_month(today, &tabs);
    let mut planned = earlier_cash(conf, sheet, today, first)?;
    let mut months: Vec<(Month, Plan)> = vec![];
    // each month repeats the card checks, so collapse identical items
    let mut review = BTreeSet::new();
    let mut month = first;
    while month <= end {
        let before = sheets::read(sheet, month)?;
        let plan = budget::plan(
            &snapshot,
            &before.rows,
            &conf.budget,
            month,
            last_day(month)?,
            &history,
        )?;
        sheets::validate(&before, &plan.rows)?;
        review.extend(plan.review.iter().cloned());
        planned.extend(plan.rows.iter().cloned());
        months.push((before, plan));
        month = month
            .checked_add_months(Months::new(1))
            .context("invalid date")?;
    }
    let mut report = Daily {
        date: today,
        summary: String::new(),
        provisional: months
            .iter()
            .flat_map(|(_, plan)| &plan.matched)
            .filter(|e| e.id.starts_with("provisional:"))
            .count(),
        review,
        added: months.iter().map(|(_, plan)| plan.added).sum(),
        updated: months.iter().map(|(_, plan)| plan.updated).sum(),
        applied: false,
        forecasts: vec![],
    };
    let mut notes = vec![];
    if report.review.is_empty() {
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
        for (label, until) in horizons(today, end, stipend) {
            let balances = budget::forecast(&snapshot, &planned, &conf.budget, today, until)?;
            report.forecasts.push(Horizon {
                label,
                until,
                balances,
            });
        }
        let expected: BTreeSet<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.expected_balance && !conf.budget.exclude_accounts.contains(&a.id))
            .map(|a| display_name(&a.name))
            .collect();
        notes.extend(
            expected
                .into_iter()
                .map(|bank| format!("{bank} expected balance may include pending activity.")),
        );
        notes.extend(
            conf.budget
                .reviewed
                .iter()
                .filter_map(|rule| financing_note(rule, today)),
        );
        if options.apply {
            for (before, plan) in &months {
                sheets::apply(sheet, before, &plan.rows)?;
                store.record(&plan.matched)?;
            }
            report.applied = true;
        }
    }
    report.summary = summary(&report, notes);
    Ok(report)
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
        assert_eq!(financing_note(&reviewed, due.pred_opt().unwrap()), None);
        let note = financing_note(&reviewed, due).unwrap();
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
            forecasts: vec![Horizon {
                label: "Budget end",
                until: date("2026-03-31"),
                balances: vec![outlook(12345, -50)],
            }],
        };
        let text = summary(&report, ["Note.".to_owned()]);
        assert_eq!(
            text,
            "Finance 2026-03-01\nPreview • 3 new, 1 updated\nNow  EUR 123.45\n\
             Budget end (2026-03-31)  EUR -0.50\nNote.\n\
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
            summary(&report, ["Hidden.".to_owned()]),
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
