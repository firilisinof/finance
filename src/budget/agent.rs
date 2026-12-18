//! Bank-backed actions. Decisions reference entries and rows in one proposal,
//! never arbitrary cells, amounts, bank IDs or formulas.

use super::{Budget, History, Plan, Row, account, finish, label, reviewed};
use crate::{Entry, Kind, Snapshot};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Keep the original evidence and target, independent of sheet row order.
/// A transfer has no target row.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Link {
    entries: Vec<Entry>,
    row: Option<Row>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Decision {
    Post {
        entry: usize,
        description: Option<String>,
    },
    Match {
        entries: Vec<usize>,
        row: usize,
    },
    Confirm {
        entry: usize,
        row: usize,
    },
    Transfer {
        debit: usize,
        credit: usize,
    },
}

pub(crate) struct Work<'a> {
    pub plan: Plan,
    pub used: HashSet<usize>,
    pub financed: HashSet<usize>,
    pub entries: Vec<&'a Entry>,
}

/// First reserve the operator's reviewed matches and verified links. Subsequent
/// runs cannot reassign one of these rows or silently drop a changed link.
pub(crate) fn prepare<'a>(
    s: &'a Snapshot,
    old: &[Row],
    b: &Budget,
    from: NaiveDate,
    until: NaiveDate,
    history: &History,
) -> Result<Work<'a>> {
    let mut plan = Plan {
        rows: old.to_vec(),
        ..Plan::default()
    };
    let mut used = HashSet::new();
    let (mut claimed, financed) = reviewed::resolve(s, b, from, until, &mut plan, &mut used);
    for link in &history.links {
        if !link
            .entries
            .iter()
            .any(|e| (from..=until).contains(&e.date))
        {
            continue;
        }
        for e in &link.entries {
            ensure!(
                s.entries.contains(e)
                    && !b.exclude_accounts.contains(&e.account)
                    && claimed.insert((&e.account, &e.id)),
                "saved bank match changed or overlaps a rule, review the ledger"
            );
            if let Some(row) = &link.row {
                ensure!(
                    account(s, &e.account)?.currency == row.currency,
                    "saved match currency changed"
                );
            }
        }
        if let Some(row) = &link.row {
            let positions: Vec<_> = old
                .iter()
                .enumerate()
                .filter(|(_, r)| *r == row)
                .map(|(i, _)| i)
                .collect();
            ensure!(
                positions.len() == 1 && used.insert(positions[0]),
                "saved sheet match missing or ambiguous, review the ledger"
            );
        }
    }
    let mut entries = Vec::new();
    for e in &s.entries {
        if !e.pending
            && (from..=until).contains(&e.date)
            && !claimed.contains(&(e.account.as_str(), e.id.as_str()))
            && !b.exclude_accounts.contains(&e.account)
            && account(s, &e.account)?.kind == Kind::Bank
        {
            entries.push(e);
        }
    }
    Ok(Work {
        plan,
        used,
        financed,
        entries,
    })
}

fn same_window(a: NaiveDate, b: NaiveDate, days: i64) -> bool {
    (a - b).num_days().abs() <= days
}

fn adjust(totals: &mut [i64; 2], currency: &str, delta: i64) -> Result<()> {
    let index = match currency {
        "EUR" => 0,
        "BRL" => 1,
        _ => anyhow::bail!("unsupported currency in approved plan"),
    };
    totals[index] = totals[index]
        .checked_add(delta)
        .context("confirmed total overflow")?;
    Ok(())
}

pub(crate) fn confirmed_totals(rows: &[Row]) -> Result<[i64; 2]> {
    let mut totals = [0, 0];
    for row in rows.iter().filter(|row| !row.estimated) {
        adjust(&mut totals, &row.currency, row.amount)?;
    }
    Ok(totals)
}

impl Work<'_> {
    pub(crate) fn decide(
        mut self,
        s: &Snapshot,
        b: &Budget,
        history: &History,
        from: NaiveDate,
        until: NaiveDate,
        decisions: Vec<Decision>,
    ) -> Result<Plan> {
        // A matched deposit already appears in the sheet. Transfers net to zero.
        // Only new postings and confirmed estimates can change confirmed totals.
        let mut expected = confirmed_totals(&self.plan.rows)?;
        let mut claimed = HashSet::new();
        let mut take = |index: usize| -> Result<&Entry> {
            let &e = self.entries.get(index).context("unknown entry index")?;
            ensure!(claimed.insert(index), "repeated entry index {index}");
            let currency = &account(s, &e.account)?.currency;
            ensure!(
                e.amount != 0 && !label(b, e).is_empty() && !b.tagged_cash(currency, label(b, e)),
                "entry {index} is not a valid bank movement"
            );
            if let Some(prior) = history.applied.get(&(e.account.clone(), e.id.clone())) {
                ensure!(
                    prior.date == e.date && prior.amount == e.amount,
                    "previously applied entry {index} changed"
                );
            }
            Ok(e)
        };
        let original_len = self.plan.rows.len() - self.plan.added;
        let mut reserve = |index: usize| -> Result<()> {
            ensure!(
                index < original_len && self.used.insert(index),
                "unknown or already used row {index}"
            );
            Ok(())
        };
        for decision in decisions {
            let (entries, row) = match decision {
                Decision::Transfer { debit, credit } => {
                    let outgoing = take(debit)?;
                    let incoming = take(credit)?;
                    ensure!(
                        outgoing.account != incoming.account
                            && outgoing.amount < 0
                            && incoming.amount.checked_neg() == Some(outgoing.amount)
                            && account(s, &outgoing.account)?.currency
                                == account(s, &incoming.account)?.currency
                            && same_window(outgoing.date, incoming.date, 3)
                            && !outgoing.is_provisional()
                            && !incoming.is_provisional()
                            && [outgoing, incoming].iter().all(|e| !history
                                .applied
                                .contains_key(&(e.account.clone(), e.id.clone()))),
                        "invalid transfer pair {debit} and {credit}"
                    );
                    (vec![outgoing.clone(), incoming.clone()], None)
                }
                Decision::Match { entries, row } => {
                    reserve(row)?;
                    let target = &self.plan.rows[row];
                    ensure!(
                        !entries.is_empty()
                            && !target.estimated
                            && !b.tagged_cash(&target.currency, &target.description),
                        "row {row} requires a confirmed noncash match"
                    );
                    let mut group = Vec::new();
                    let mut total = 0_i64;
                    for index in entries {
                        let e = take(index)?;
                        ensure!(
                            e.amount.signum() == target.amount.signum()
                                && account(s, &e.account)?.currency == target.currency
                                && same_window(e.date, target.date, 7),
                            "entry {index} cannot match row {row}"
                        );
                        total = total.checked_add(e.amount).context("match sum overflow")?;
                        group.push(e.clone());
                    }
                    ensure!(total == target.amount, "match does not sum to row {row}");
                    (group, Some(target.clone()))
                }
                Decision::Confirm { entry, row } => {
                    reserve(row)?;
                    let e = take(entry)?;
                    ensure!(
                        !self.plan.rows.iter().any(|r| !r.estimated
                            && r.date == e.date
                            && r.amount == e.amount
                            && r.currency == self.plan.rows[row].currency),
                        "confirmed movement already present for entry {entry}"
                    );
                    let target = &mut self.plan.rows[row];
                    ensure!(
                        target.estimated
                            && target.amount == e.amount
                            && target.currency == account(s, &e.account)?.currency
                            && same_window(target.date, e.date, 7)
                            && !b.tagged_cash(&target.currency, &target.description)
                            && !history
                                .applied
                                .contains_key(&(e.account.clone(), e.id.clone())),
                        "entry {entry} cannot confirm row {row}"
                    );
                    adjust(&mut expected, &target.currency, e.amount)?;
                    target.estimated = false;
                    target.date = e.date;
                    self.plan.updated += 1;
                    (vec![e.clone()], Some(target.clone()))
                }
                Decision::Post { entry, description } => {
                    let e = take(entry)?;
                    let currency = &account(s, &e.account)?.currency;
                    let name = description.as_deref().unwrap_or_else(|| label(b, e)).trim();
                    ensure!(
                        !name.is_empty()
                            && name.len() <= 512
                            && !name.chars().any(char::is_control)
                            && !b.tagged_cash(currency, name)
                            && !b.transfers.contains(&e.description)
                            && !history
                                .applied
                                .contains_key(&(e.account.clone(), e.id.clone())),
                        "invalid posting for entry {entry}"
                    );
                    ensure!(
                        !self.plan.rows.iter().any(|r| r.currency == *currency
                            && ((r.date == e.date
                                && (r.amount == e.amount || r.description == name))
                                || (r.estimated
                                    && (r.description == name || r.description == label(b, e)))
                                || (r.amount == e.amount
                                    && same_window(r.date, e.date, 7)
                                    && (r.estimated
                                        || r.description == name
                                        || r.description == label(b, e))))),
                        "possible duplicate for entry {entry}, match or defer"
                    );
                    let target = Row {
                        date: e.date,
                        amount: e.amount,
                        currency: currency.clone(),
                        description: name.to_owned(),
                        estimated: false,
                    };
                    adjust(&mut expected, currency, e.amount)?;
                    self.plan.rows.push(target.clone());
                    self.plan.added += 1;
                    (vec![e.clone()], Some(target))
                }
            };
            self.plan.matched.extend(entries.iter().cloned());
            // temporary bank references can disappear on a subsequent refresh
            if !entries.iter().any(Entry::is_provisional) {
                self.plan.links.push(Link { entries, row });
            }
        }
        ensure!(
            claimed.len() == self.entries.len(),
            "incomplete entry decisions for {from}"
        );
        let plan = finish(s, b, from, until, self.plan, &self.financed)?;
        ensure!(
            confirmed_totals(&plan.rows)? == expected,
            "confirmed movement totals differ for {from}"
        );
        Ok(plan)
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
