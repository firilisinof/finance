//! An operator's agent can report a real cash purchase independently of bank imports.
use super::{Settings, Store, Workbook, commit};
use crate::{
    budget::Plan,
    sheets::{Batch, Row},
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Months, NaiveDate};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expense {
    date: NaiveDate,
    currency: String,
    description: String,
    spent: i64,
}

/// Only explicit cash input reaches this path. A model reply cannot select it.
pub fn cash_expense(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    input: &[u8],
    apply: bool,
) -> Result<Value> {
    let expense: Expense = serde_json::from_slice(input)
        .map_err(|_| anyhow::anyhow!("expected cash expense with date, currency, description and positive spent in minor units"))?;
    let cash = conf
        .budget
        .sheet_cash
        .as_ref()
        .context("missing budget.sheet_cash configuration")?;
    ensure!(
        expense.currency == cash.currency && !conf.budget.cash.contains_key(&cash.currency),
        "cash currency must match the single sheet cash source"
    );
    ensure!(
        (cash.from..=today).contains(&expense.date) && (today - cash.from).num_days() <= 3660,
        "cash expense must be between the opening date and today, within the ten-year cash window"
    );
    ensure!(
        (1..100_000_000_000_000).contains(&expense.spent),
        "invalid cash expense amount"
    );
    let name = expense.description.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 256
            && !expense.description.chars().any(char::is_control)
            && !name.starts_with(['=', '+', '-', '@'])
            && !cash.tagged(&expense.currency, name),
        "invalid cash description, omit the cash label"
    );
    let label = format!("{name} ({})", cash.label.trim());
    let book = Workbook::open(conf.sheets()?)?;
    let mut months = vec![];
    let mut month = cash
        .from
        .with_day(1)
        .context("invalid cash opening month")?;
    while month <= today {
        store.require_settled(month)?;
        months.push(book.read(month)?);
        month = month
            .checked_add_months(Months::new(1))
            .context("invalid cash month")?;
    }
    let before = months
        .iter()
        .find(|m| Some(m.month) == expense.date.with_day(1))
        .context("cash month missing")?;
    let rows: Vec<_> = months
        .iter()
        .flat_map(|m| &m.rows)
        .filter(|r| !r.estimated && cash.tagged(&r.currency, &r.description))
        .cloned()
        .collect();
    let balance = cash.amount(&rows, today)?;
    let mut duplicate = false;
    for row in &before.rows {
        if row.date != expense.date || row.currency != expense.currency {
            continue;
        }
        let existing = row.description.trim().to_lowercase();
        if existing == label.to_lowercase() {
            ensure!(
                !duplicate && !row.estimated && row.amount == -expense.spent,
                "similar cash row exists, review it first"
            );
            duplicate = true;
        } else if existing == name.to_lowercase() && row.amount == -expense.spent {
            anyhow::bail!("similar untagged row exists, review it first");
        }
    }

    let after = if duplicate {
        balance
    } else {
        // A backdated expense must not rely on a later cash deposit.
        let mut available = cash.amount(&rows, expense.date)?;
        let mut future: Vec<_> = rows
            .iter()
            .filter(|r| r.date > expense.date && r.date <= today)
            .collect();
        future.sort_by_key(|r| r.date);
        for day in future.chunk_by(|a, b| a.date == b.date) {
            ensure!(
                available >= expense.spent,
                "cash expense exceeds cash on hand"
            );
            for row in day {
                available = available
                    .checked_add(row.amount)
                    .context("cash balance overflow")?;
            }
        }
        ensure!(
            balance >= expense.spent,
            "cash expense exceeds cash on hand"
        );
        let mut plan = Plan {
            rows: before.rows.clone(),
            added: 1,
            ..Default::default()
        };
        plan.rows.push(Row {
            date: expense.date,
            amount: -expense.spent,
            currency: expense.currency.clone(),
            description: label,
            estimated: false,
        });
        let batch = Batch::new(before, &plan)?;
        if apply {
            book.verify_months(months.iter().filter(|m| m.month != before.month))?;
            commit(store, &book, &batch, None)?;
        }
        balance - expense.spent
    };
    Ok(
        json!({"date":expense.date,"currency":expense.currency,"spent":expense.spent,
        "cash_after":after,"already_recorded":duplicate,"applied":apply && !duplicate}),
    )
}
