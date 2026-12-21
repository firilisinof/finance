//! Two-phase review. The agent sees a suggestion plus supporting evidence.
//! The executor rebuilds that evidence under the job lock before trusting indexes.

use super::{Daily, Window, last_day};
use crate::{
    budget::{
        self,
        agent::{Conflict, Decision, confirmed_totals, prepare},
    },
    config::Settings,
    sheets::Opening,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type Difference = BTreeMap<String, i64>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MonthDecision {
    month: NaiveDate,
    decisions: Vec<Decision>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Approve {
        snapshot: String,
        months: Vec<MonthDecision>,
    },
    Defer {
        snapshot: String,
        question: String,
    },
}

pub enum Outcome {
    Reviewed {
        report: Daily,
        changes: Vec<Value>,
        difference: Difference,
    },
    Deferred(String),
}

impl Window<'_> {
    // Bind the reply to private identifiers and formula cells without exporting either.
    fn fingerprint(&self, difference: &Difference) -> Result<String> {
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                "finance-agent-v2",
                self.today,
                self.end,
                &self.snapshot,
                &self.months,
                &self.balance_only,
                &self.cash,
                difference,
                &self.conf.budget,
                &self.conf.stipend_label,
                self.history.applied.values().collect::<Vec<_>>(),
                &self.history.links,
                &self.history.pending,
            ),
        )?;
        Ok(format!("{:x}", hash.finalize()))
    }

    /// Confirmed sheet balance minus bank balances and counted cash. Each
    /// currency stands alone. Carry forward only the first month's opening.
    fn difference(&self, opening: &Opening) -> Result<Difference> {
        let mut rows = self.cash.clone();
        let mut difference = opening.balances.clone();
        for entry in self
            .months
            .iter()
            .chain(&self.balance_only)
            .flat_map(|m| &m.rows)
            .filter(|r| !r.estimated && r.date <= self.today)
        {
            let value = difference
                .get_mut(&entry.currency)
                .context("missing opening balance")?;
            *value = value
                .checked_add(entry.amount)
                .context("sheet balance overflow")?;
            rows.push(entry.clone());
        }
        for account in budget::forecast(
            &self.snapshot,
            &rows,
            &self.conf.budget,
            self.today,
            self.today,
        )? {
            let value = difference
                .get_mut(&account.currency)
                .context("missing bank currency")?;
            *value = value
                .checked_sub(account.current)
                .context("balance difference overflow")?;
        }
        Ok(difference)
    }
}

fn check_tolerance(tolerance: &Difference, difference: &Difference) -> Result<()> {
    ensure!(
        tolerance
            .iter()
            .all(|(c, t)| difference.contains_key(c) && *t >= 0),
        "budget tolerance must use EUR or BRL and a nonnegative amount"
    );
    Ok(())
}

fn describe_conflicts(
    window: &Window<'_>,
    evidence: &budget::Evidence<'_>,
    conflicts: &[Conflict],
) -> Vec<Value> {
    let accounts = &window.snapshot.accounts;
    conflicts
        .iter()
        .map(|conflict| {
            let link = &window.history.links[conflict.link];
            let movements = link
                .entries
                .iter()
                .map(|prior| {
                    let current = evidence.current(prior);
                    json!({
                        "source": accounts.iter().position(|a| a.id == prior.account),
                        "saved_date": prior.date, "saved_amount": prior.amount,
                        "current": current.map(|e| json!({"date":e.date,"amount":e.amount,
                            "pending":e.pending,"description":e.description}))
                    })
                })
                .collect::<Vec<_>>();
            json!({"reason":conflict.reason, "previous_row":link.row,
                "candidate_rows":conflict.candidates, "evidence":movements})
        })
        .collect::<Vec<_>>()
}

/// Single-tab inspection has a separate digest domain. It cannot authorize execution.
fn inspection<'a>(
    conf: &'a Settings,
    store: &Store,
    today: NaiveDate,
    month: NaiveDate,
) -> Result<(Window<'a>, Opening, String)> {
    use chrono::Datelike;
    ensure!(month.day() == 1, "specify the first day of a month");
    crate::app::require_fresh(store, today)?;
    let book = crate::sheets::Workbook::open(conf.sheets()?)?;
    let before = book.read(month)?;
    let opening = book.opening(month)?;
    let window = Window {
        book,
        conf,
        today,
        end: last_day(month)?,
        snapshot: store.review_snapshot()?,
        history: store.history()?,
        cash: Vec::new(),
        months: vec![before],
        balance_only: Vec::new(),
    };
    let token = format!("month-{}", window.fingerprint(&opening.balances)?);
    Ok((window, opening, token))
}

pub fn inspect(
    conf: &Settings,
    store: &Store,
    today: NaiveDate,
    month: NaiveDate,
) -> Result<Value> {
    let (window, _, token) = inspection(conf, store, today, month)?;
    let before = &window.months[0];
    let evidence = budget::Evidence::new(&window.snapshot, today);
    let work = prepare(
        &evidence,
        &before.rows,
        &conf.budget,
        month,
        window.end,
        &window.history,
    )?;
    Ok(json!({"date":today,"snapshot":token,"inspection_only":true,
        "months":[{"month":month,"rows":before.rows,
        "saved_conflicts":describe_conflicts(&window,&evidence,&work.conflicts)}]}))
}

/// No credentials, account IDs, bank references or raw formula expressions.
pub fn propose(
    conf: &Settings,
    store: &Store,
    today: NaiveDate,
    review_month: Option<NaiveDate>,
) -> Result<Value> {
    let window = Window::load(conf, store, today, None, review_month)?;
    let opening = window
        .book
        .opening(window.months.first().context("no review month")?.month)?;
    let evidence = budget::Evidence::new(&window.snapshot, today);
    let accounts = &window.snapshot.accounts;
    let mut months = vec![];
    for before in &window.months {
        let start = before.month;
        let end = last_day(start)?;
        let work = prepare(
            &evidence,
            &before.rows,
            &conf.budget,
            start,
            end,
            &window.history,
        )?;
        let plan = window.suggest(before, &evidence)?;
        let mut entries = Vec::new();
        for (index, e) in work.entries.iter().enumerate() {
            let (source, account) = accounts
                .iter()
                .enumerate()
                .find(|(_, a)| a.id == e.account)
                .context("missing bank account")?;
            let applied = window
                .history
                .applied
                .contains_key(&(e.account.clone(), e.id.clone()));
            let adjacent=work.counterparts[index].filter(|other|!(start..=end).contains(&other.date))
                .map(|other|json!({"date":other.date,"source":accounts.iter().position(|a|a.id==other.account),
                    "amount":other.amount,"currency":account.currency,"description":other.description}));
            entries.push(json!({
                "index": index,
                "source": source,
                "currency": account.currency,
                "date": e.date,
                "amount": e.amount,
                "description": e.description,
                "alias": conf.budget.aliases.get(&e.description),
                "adjacent_transfer": adjacent,
                "provisional": e.is_provisional(),
                "previously_applied": applied
            }));
        }
        let mut bills = Vec::new();
        for (id, bill) in window
            .snapshot
            .bills
            .iter()
            .enumerate()
            .filter(|(_, v)| (start..=end).contains(&v.due))
        {
            let account = accounts
                .iter()
                .find(|a| a.id == bill.account)
                .context("missing bill account")?;
            bills.push(json!({
                "due": bill.due,
                "label": conf.budget.card_labels.get(&bill.account),
                "currency": account.currency,
                "amount": bill.amount.checked_neg(),
                "closed": bill.closed,
                "financed": work.financed.contains(&id),
                "paid": work.plan.paid.contains(&id),
                "needs_review": bill.needs_review
            }));
        }
        let conflicts = describe_conflicts(&window, &evidence, &work.conflicts);
        let mut reserved = work.used.into_iter().collect::<Vec<_>>();
        reserved.sort_unstable();
        let suggestions = plan
            .rows
            .iter()
            .filter(|row| !before.rows.contains(row))
            .collect::<Vec<_>>();
        // the direct planner cannot match grouped or offset bookings, so give the agent
        // the per-entry previously_applied guard and require a fresh confirmed match
        let warnings = plan.review.iter().filter(|r| r.reason != budget::Reason::AppliedRowMissing).map(|r| {
            json!({"reason": r.reason, "date": r.date, "currency": r.currency, "amount": r.amount})
        }).collect::<Vec<_>>();
        months.push(json!({
            "month": start,
            "entries": entries,
            "rows": before.rows,
            "configured_additions": &work.plan.rows[before.rows.len()..],
            "reserved_rows": reserved,
            "saved_conflicts": conflicts,
            "formula_rows": before.formula_rows(),
            "bills": bills,
            "suggestions": suggestions,
            "warnings": warnings
        }));
    }
    let mut balances = Vec::new();
    for (id, account) in accounts.iter().enumerate() {
        if account.kind == crate::Kind::Bank && !conf.budget.exclude_accounts.contains(&account.id)
        {
            balances.push(json!({
                "source": id,
                "name": account.name,
                "amount": account.balance,
                "currency": account.currency,
                "expected": account.expected_balance
            }));
        }
    }
    let difference = window.difference(&opening)?;
    check_tolerance(&conf.budget.tolerance, &difference)?;
    Ok(json!({
        "version": 1,
        "date": today,
        "review_month":review_month,
        "balance_only_months":window.balance_only.iter().map(|m|m.month).collect::<Vec<_>>(),
        "snapshot": window.fingerprint(&difference)?,
        "difference_before": difference,
        "accepted_difference": conf.budget.accepted_difference.get(&today).cloned().unwrap_or_default(),
        "tolerance": conf.budget.tolerance,
        "balances": balances,
        "months": months
    }))
}

/// An operator can retire a specific conflicting link. The agent response
/// format deliberately cannot express this operation.
pub fn reopen(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    snapshot: &str,
    month: NaiveDate,
    conflict: usize,
    apply: bool,
) -> Result<Value> {
    let (window, opening, expected) = if snapshot.starts_with("month-") {
        inspection(conf, store, today, month)?
    } else {
        let window = Window::load(conf, store, today, None, None)?;
        let opening = window
            .book
            .opening(window.months.first().context("no review month")?.month)?;
        let expected = window.fingerprint(&window.difference(&opening)?)?;
        (window, opening, expected)
    };
    ensure!(expected == snapshot, "stale proposal, request a new review");
    let evidence = budget::Evidence::new(&window.snapshot, today);
    let before = window
        .months
        .iter()
        .find(|m| m.month == month)
        .context("unknown review month")?;
    let work = prepare(
        &evidence,
        &before.rows,
        &conf.budget,
        month,
        last_day(month)?,
        &window.history,
    )?;
    let selected = work
        .conflicts
        .get(conflict)
        .context("unknown saved conflict")?;
    let link = &window.history.links[selected.link];
    if apply {
        window.book.verify_unchanged(before)?;
        window.book.verify_opening(Some(&opening))?;
        store.reopen(selected.link, link, &window.snapshot, today)?;
    }
    Ok(
        json!({"applied":apply,"month":month,"conflict":conflict,"reason":selected.reason,
        "linked_entries":link.entries.len(),"sheet_changes":0}),
    )
}

/// Reconstruct all months before allowing the first write. Treat invalid JSON as
/// untrusted input and keep arbitrary response text out of diagnostics.
pub fn execute(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    review_month: Option<NaiveDate>,
    bytes: &[u8],
    apply: bool,
) -> Result<Outcome> {
    let response: Response = serde_json::from_slice(bytes).map_err(|e| {
        anyhow::anyhow!(
            "invalid decision document at line {}, column {}",
            e.line(),
            e.column()
        )
    })?;
    let window = Window::load(conf, store, today, None, review_month)?;
    let opening = window
        .book
        .opening(window.months.first().context("no review month")?.month)?;
    let evidence = budget::Evidence::new(&window.snapshot, today);
    let mut difference = window.difference(&opening)?;
    let fingerprint = match &response {
        Response::Approve { snapshot, .. } | Response::Defer { snapshot, .. } => snapshot,
    };
    ensure!(
        *fingerprint == window.fingerprint(&difference)?,
        "stale proposal, request a new review"
    );
    let months = match response {
        Response::Defer { question, .. } => {
            ensure!(
                !question.trim().is_empty()
                    && question.len() <= 1024
                    && !question.chars().any(char::is_control),
                "invalid clarification question"
            );
            return Ok(Outcome::Deferred(question));
        }
        Response::Approve { months, .. } => months,
    };
    ensure!(
        months.len() == window.months.len(),
        "expected one decision set per month"
    );
    let mut plans = Vec::new();
    let mut changes = Vec::new();
    let mut replay_history = window.history.clone();
    for (before, choice) in window.months.iter().zip(months) {
        let start = before.month;
        ensure!(
            start == choice.month,
            "missing or out-of-order decisions for {start}"
        );
        let end = last_day(start)?;
        let work = prepare(
            &evidence,
            &before.rows,
            &conf.budget,
            start,
            end,
            &window.history,
        )?;
        for decision in &choice.decisions {
            decision.check_date(&before.rows, today)?;
        }
        let mut plan = work.decide(
            &window.snapshot,
            &conf.budget,
            &window.history,
            start,
            end,
            choice.decisions,
        )?;
        if plan.review.is_empty() {
            if let Some(previous) = plans.last() {
                plan.check_boundary(previous, start)?;
            }
            ensure!(
                plan.matched.iter().all(|e| e.date <= today),
                "cannot approve a future bank movement"
            );
            replay_history.links.extend(plan.links.iter().cloned());
            for e in &plan.matched {
                replay_history
                    .applied
                    .insert((e.account.clone(), e.id.clone()), e.clone());
            }
            let replay = budget::plan(
                &evidence,
                &plan.rows,
                &conf.budget,
                start,
                end,
                &replay_history,
            )?;
            ensure!(
                replay.review.is_empty()
                    && replay.rows == plan.rows
                    && replay.added == 0
                    && replay.updated == 0,
                "approved month {start} does not reconcile on replay, review matches"
            );
        }
        let [eur, brl] = confirmed_totals(&plan.rows)?;
        for (rows, sign) in [(&before.rows, -1_i64), (&plan.rows, 1_i64)] {
            for row in rows.iter().filter(|r| !r.estimated && r.date <= today) {
                let value = difference
                    .get_mut(&row.currency)
                    .context("unknown row currency")?;
                *value = value
                    .checked_add(row.amount.checked_mul(sign).context("entry overflow")?)
                    .context("balance difference overflow")?;
            }
        }
        let rows: Vec<_> = plan
            .rows
            .iter()
            .filter(|r| !before.rows.contains(r))
            .collect();
        changes.push(json!({"month":start,"rows":rows,"confirmed_net":{"EUR":eur,"BRL":brl}}));
        plans.push(plan);
    }
    check_tolerance(&conf.budget.tolerance, &difference)?;
    if plans.iter().all(|plan| plan.review.is_empty()) {
        let expected = conf
            .budget
            .accepted_difference
            .get(&today)
            .cloned()
            .unwrap_or_default();
        let tolerance = &conf.budget.tolerance;
        ensure!(
            expected.keys().all(|c| difference.contains_key(c)),
            "unknown expected currency"
        );
        for (currency, amount) in &difference {
            let gap = amount
                .checked_sub(expected.get(currency).copied().unwrap_or_default())
                .context("balance difference overflow")?;
            ensure!(
                gap.unsigned_abs()
                    <= tolerance
                        .get(currency)
                        .copied()
                        .unwrap_or_default()
                        .unsigned_abs(),
                "unexpected {currency} difference after decisions, check the budget before applying"
            );
        }
    }
    Ok(Outcome::Reviewed {
        difference,
        report: window.finish(store, plans, apply, Some(&opening))?,
        changes,
    })
}
