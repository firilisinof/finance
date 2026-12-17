mod telegram;

use crate::{Settings, Store};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Months, NaiveDate};
use finance::{budget, sheets};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
pub struct Forecast {
    label: &'static str,
    until: NaiveDate,
    pub balances: Vec<budget::Outlook>,
}

#[derive(Serialize)]
pub struct Daily {
    date: NaiveDate,
    summary: String,
    provisional: usize,
    pub review: BTreeSet<budget::Review>,
    added: usize,
    updated: usize,
    applied: bool,
    pub forecasts: Vec<Forecast>,
    #[serde(skip)]
    notes: Vec<Note>,
}

fn horizons(
    today: NaiveDate,
    end: NaiveDate,
    next: Option<NaiveDate>,
) -> Vec<(&'static str, NaiveDate)> {
    let mut result = Vec::new();
    if let Some(d) = next.filter(|d| *d > today && *d <= end) {
        result.push(("Before stipend", d.pred_opt().unwrap()));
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

pub fn daily(conf: &Settings, store: &mut Store, today: NaiveDate, apply: bool) -> Result<Daily> {
    let sheet = conf
        .sheets
        .as_ref()
        .context("missing [sheets] configuration")?;
    let tabs = sheets::list_months(sheet)?;
    let end = conf
        .planning_end
        .or_else(|| tabs.last()?.checked_add_months(Months::new(1))?.pred_opt())
        .context("no budget horizon")?;
    ensure!(
        (0..=3660).contains(&(end - today).num_days()),
        "invalid budget end date"
    );
    let current = today.with_day(1).unwrap();
    let mut month = current;
    if today.day() <= 7
        && let Some(previous) = current.checked_sub_months(Months::new(1))
        && tabs.contains(&previous)
    {
        month = previous;
    }
    let snapshot = store.read()?;
    let history = store.history()?;
    let mut changes = vec![];
    // each month repeats the card checks, while distinct records stay distinct
    let mut reviews = BTreeSet::new();
    let mut planned = vec![];
    if let Some(cash) = &conf.budget.sheet_cash {
        // include only confirmed history before the first reconciliation month
        let mut past = cash.from.with_day(1).context("invalid cash start")?;
        ensure!(
            (0..=3660).contains(&(today - cash.from).num_days()),
            "cash opening must be within the last ten years"
        );
        while past < month {
            let previous = sheets::read(sheet, past)?;
            planned.extend(
                previous
                    .rows
                    .into_iter()
                    .filter(|row| !row.estimated && cash.tagged(&row.currency, &row.description)),
            );
            past = past
                .checked_add_months(Months::new(1))
                .context("invalid cash month")?;
        }
    }
    let mut provisional = 0;
    let mut added = 0;
    let mut updated = 0;
    while month <= end {
        let next = month
            .checked_add_months(Months::new(1))
            .context("invalid date")?;
        let before = sheets::read(sheet, month)?;
        let plan = budget::plan(
            &snapshot,
            &before.rows,
            &conf.budget,
            month,
            next.pred_opt().unwrap(),
            &history,
        )?;
        sheets::validate(&before, &plan.rows)?;
        reviews.extend(plan.review.clone());
        planned.extend(plan.rows.clone());
        provisional += plan
            .matched
            .iter()
            .filter(|e| e.id.starts_with("provisional:"))
            .count();
        added += plan.added;
        updated += plan.updated;
        changes.push((before, plan));
        month = next;
    }
    let next = conf.stipend_label.as_ref().and_then(|label| {
        planned
            .iter()
            .filter(|r| {
                r.estimated && r.amount > 0 && r.date > today && r.description.starts_with(label)
            })
            .map(|r| r.date)
            .min()
    });
    let mut summary = format!("Finance {today}");
    let mut forecasts = Vec::new();
    let mut notes = Vec::new();
    let approved = apply && reviews.is_empty();
    if reviews.is_empty() {
        summary.push_str(&format!(
            "\n{} • {added} new, {updated} updated",
            if approved { "Applied" } else { "Preview" }
        ));
        for (i, (label, date)) in horizons(today, end, next).into_iter().enumerate() {
            let values = budget::forecast(&snapshot, &planned, &conf.budget, today, date)?;
            if i == 0 {
                summary.push_str(&format!(
                    "\nNow  {}",
                    values
                        .iter()
                        .map(|f| format!("{} {}", f.currency, amount(f.current)))
                        .collect::<Vec<_>>()
                        .join(" / ")
                ));
            }
            summary.push_str(&format!(
                "\n{label} ({date})  {}",
                values
                    .iter()
                    .map(|f| format!("{} {}", f.currency, amount(f.remaining)))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ));
            forecasts.push(Forecast {
                label,
                until: date,
                balances: values,
            });
        }
        let expected: BTreeSet<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.expected_balance && !conf.budget.exclude_accounts.contains(&a.id))
            .map(|a| a.name.as_str())
            .collect();
        for bank in expected {
            let name = if bank.len() <= 48 && bank.chars().all(|c| c.is_alphanumeric() || c == ' ')
            {
                bank
            } else {
                "Bank"
            };
            notes.push(Note::Expected(name.to_owned()));
        }
        for rule in &conf.budget.reviewed {
            if let Some(note) = financing_note(rule, today) {
                notes.push(note);
            }
        }
        for note in &notes {
            summary.push('\n');
            summary.push_str(&note.plain());
        }
        if approved {
            for (before, plan) in changes {
                sheets::apply(sheet, &before, &plan.rows)?;
                store.record(&plan.matched)?;
            }
        }
    } else {
        summary.push_str(&format!(
            "\n{} items need review. No writes or forecast.",
            reviews.len()
        ));
    }
    if provisional > 0 {
        summary.push_str(&format!(
            "\nReview transactions without a bank reference ({provisional})."
        ));
    }
    Ok(Daily {
        date: today,
        summary,
        provisional,
        review: reviews,
        added,
        updated,
        applied: approved,
        forecasts,
        notes,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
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
        let due = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        assert!(financing_note(&reviewed, due.pred_opt().unwrap()).is_none());
        let note = financing_note(&reviewed, due).unwrap().plain();
        assert!(note.contains("EUR 19.00 financed") && note.contains("installments and fees"));
    }

    #[test]
    fn report_intervals_end_before_the_stipend_and_clamp_at_budget_end() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let next = NaiveDate::from_ymd_opt(2026, 1, 16).unwrap();
        let periods = horizons(start, end, Some(next));
        assert_eq!(
            periods,
            vec![
                ("Before stipend", next.pred_opt().unwrap()),
                ("Three months", "2026-04-01".parse().unwrap()),
                ("Budget end", end)
            ]
        );
        assert_eq!(horizons(start, next, None), vec![("Budget end", next)]);
    }
}
