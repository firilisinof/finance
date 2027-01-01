//! Bank-backed actions. Decisions reference entries and rows in one proposal,
//! never arbitrary cells, amounts, bank IDs or formulas.

use super::{
    Budget, Evidence, History, Plan, Reason, Review, Row, account, finish, label, reviewed,
};
use crate::{Bill, Entry, Kind, Snapshot};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Keep the original evidence and target, independent of sheet row order.
/// A transfer has no target row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Link {
    pub(crate) entries: Vec<Entry>,
    pub(crate) row: Option<Row>,
    // older transfers have no stored currency
    currency: Option<String>,
    statement: Option<Statement>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Statement {
    card: String,
    due: NaiveDate,
}

impl Statement {
    fn matches(&self, bill: &Bill) -> bool {
        self.card == bill.account && self.due == bill.due
    }
}

/// Indexes refer to the current sheet, never to the saved order.
pub(crate) struct Conflict {
    pub link: usize,
    pub reason: Reason,
    pub candidates: Vec<usize>,
}

fn payment_label<'a>(s: &Snapshot, b: &'a Budget, bill: &Bill, debit: &Entry) -> Option<&'a str> {
    let card = account(s, &bill.account).ok()?;
    let bank = account(s, &debit.account).ok()?;
    let name = b.card_labels.get(&bill.account)?;
    (card.kind == Kind::Card
        && bank.kind == Kind::Bank
        && card.currency == bank.currency
        && bill.closed
        && !bill.needs_review
        && bill.amount > 0
        && !debit.is_provisional()
        && !debit.pending
        && debit.amount == -bill.amount
        && same_window(debit.date, bill.due, 7)
        && !name.trim().is_empty()
        && !b.transfers.contains(&debit.description)
        && (!b.reserved(&card.currency, label(b, debit)) || name == label(b, debit))
        && !b.tagged_cash(&card.currency, name)
        && !b
            .reviewed
            .iter()
            .any(|rule| rule.reserves(&card.currency, name))
        && b.card_labels.values().filter(|v| *v == name).count() == 1)
        .then_some(name)
}

impl Link {
    pub(crate) fn stable(&self) -> bool {
        !self.entries.iter().any(Entry::is_provisional)
    }

    fn candidates(&self, rows: &[Row]) -> Vec<usize> {
        let Some(target) = &self.row else {
            return vec![];
        };
        let mut exact = vec![];
        let mut possible = vec![];
        for (i, row) in rows.iter().enumerate() {
            if row == target {
                exact.push(i);
            } else if (row.date == target.date
                && row.amount == target.amount
                && row.currency == target.currency)
                || (row.description == target.description
                    && (row.date == target.date || row.amount == target.amount))
            {
                possible.push(i);
            }
        }
        if exact.is_empty() { possible } else { exact }
    }

    fn accepts(&self, b: &Budget, actual: &Row) -> bool {
        let Some(saved) = &self.row else { return false };
        if self.statement.is_some() {
            return actual == saved;
        }
        !actual.estimated
            && actual.date == saved.date
            && actual.amount == saved.amount
            && actual.currency == saved.currency
            && !b.reserved(&saved.currency, &saved.description)
            && !b.reserved(&actual.currency, &actual.description)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Decision {
    PayBill {
        entry: usize,
        bill: usize,
        row: Option<usize>,
    },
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
    AdjacentTransfer {
        entry: usize,
    },
}

impl Decision {
    /// Future confirmed rows do not contribute to today's balance check.
    pub(crate) fn check_date(&self, rows: &[Row], today: NaiveDate) -> Result<()> {
        if let Self::Match { row, .. } | Self::PayBill { row: Some(row), .. } = self
            && let Some(target) = rows.get(*row)
        {
            ensure!(
                target.estimated || target.date <= today,
                "cannot match a future confirmed row {row}"
            );
        }
        Ok(())
    }
}

pub(crate) struct Work<'a> {
    pub plan: Plan,
    pub used: HashSet<usize>,
    pub financed: HashSet<usize>,
    pub entries: Vec<&'a Entry>,
    pub counterparts: Vec<Option<&'a Entry>>,
    pub conflicts: Vec<Conflict>,
}

/// Match only mutually unique pairs. The other end can be just outside the
/// active month, so include reservations made by rules and links on other tabs.
fn counterparts<'a>(
    evidence: &Evidence<'a>,
    b: &Budget,
    history: &History,
    entries: &[&'a Entry],
    from: NaiveDate,
    until: NaiveDate,
) -> Vec<Option<&'a Entry>> {
    if entries.is_empty() {
        return vec![];
    }
    let s = evidence.snapshot;
    let claimed: HashSet<_> = history
        .links
        .iter()
        .flat_map(|l| &l.entries)
        .chain(history.pending.values().flatten())
        .chain(history.applied.values())
        .map(|e| (e.account.as_str(), e.id.as_str()))
        .collect();
    let mut groups = HashMap::<_, Vec<&Entry>>::new();
    for e in &s.entries {
        // the reverse uniqueness check can reach three more days past the peer
        if e.pending
            || e.is_provisional()
            || e.date > evidence.today
            || e.amount == 0
            || (from - e.date).num_days() > 6
            || (e.date - until).num_days() > 6
            || b.exclude_accounts.contains(&e.account)
            || claimed.contains(&(e.account.as_str(), e.id.as_str()))
            || b.reviewed.iter().any(|rule| rule.claims(e))
            || e.date
                .with_day(1)
                .is_some_and(|m| history.pending.contains_key(&m))
        {
            continue;
        }
        let Ok(a) = account(s, &e.account) else {
            continue;
        };
        if a.kind == Kind::Bank && !label(b, e).is_empty() && !b.reserved(&a.currency, label(b, e))
        {
            groups
                .entry((
                    a.currency.as_str(),
                    e.amount,
                    b.transfers.contains(&e.description),
                ))
                .or_default()
                .push(e);
        }
    }
    let unique = |e: &Entry| {
        let key = (
            account(s, &e.account).ok()?.currency.as_str(),
            e.amount.checked_neg()?,
            b.transfers.contains(&e.description),
        );
        let mut matches = groups
            .get(&key)?
            .iter()
            .copied()
            .filter(|other| other.account != e.account && same_window(e.date, other.date, 3));
        let peer = matches.next()?;
        matches.next().is_none().then_some(peer)
    };
    entries
        .iter()
        .map(|e| unique(e).filter(|peer| unique(peer) == Some(*e)))
        .collect()
}

/// First reserve the operator's reviewed matches and verified links. Subsequent
/// runs cannot reassign one of these rows or silently drop a changed link.
pub(crate) fn prepare<'a>(
    evidence: &Evidence<'a>,
    old: &[Row],
    b: &Budget,
    from: NaiveDate,
    until: NaiveDate,
    history: &History,
) -> Result<Work<'a>> {
    evidence.require_settled(history, from, until)?;
    let s = evidence.snapshot;
    let mut plan = Plan {
        rows: old.to_vec(),
        ..Plan::default()
    };
    let mut used = HashSet::new();
    let (mut claimed, financed) = reviewed::resolve(evidence, b, from, until, &mut plan, &mut used);
    let mut conflicts = Vec::new();
    let window = from..=until;
    // exact targets have priority regardless of the order links were saved
    let exact: HashSet<_> = history
        .links
        .iter()
        .filter_map(|link| link.row.as_ref())
        .collect();
    for (index, link) in history.links.iter().enumerate() {
        if !link.entries.iter().any(|e| {
            window.contains(&e.date)
                || evidence
                    .current(e)
                    .is_some_and(|now| window.contains(&now.date))
        }) {
            continue;
        }
        let first = link.entries.first().context("empty saved match")?;
        let currency = link
            .currency
            .as_deref()
            .or_else(|| link.row.as_ref().map(|r| r.currency.as_str()))
            .or_else(|| account(s, &first.account).ok().map(|a| a.currency.as_str()));
        let mut reason = None;
        for e in &link.entries {
            // retain the claim even on conflict so this movement cannot be posted again
            if !claimed.insert((&e.account, &e.id))
                || b.exclude_accounts.contains(&e.account)
                || e.date > evidence.today
                || !evidence
                    .current(e)
                    .is_some_and(|now| !now.pending && now.amount == e.amount && now.date == e.date)
                || !account(s, &e.account)
                    .is_ok_and(|a| a.kind == Kind::Bank && Some(a.currency.as_str()) == currency)
            {
                reason = Some(Reason::SavedSourceConflict);
            }
        }
        let candidates = link.candidates(old);
        if link.row.is_some() {
            let mut eligible = candidates.iter().copied().filter(|&i| {
                link.accepts(b, &old[i])
                    && (!exact.contains(&old[i]) || link.row.as_ref() == Some(&old[i]))
            });
            if let Some(i) = eligible.next()
                && eligible.next().is_none()
                && used.insert(i)
            {
                if let Some(statement) = &link.statement {
                    if let Some((id, bill)) = s
                        .bills
                        .iter()
                        .enumerate()
                        .find(|(_, v)| statement.matches(v))
                        && payment_label(s, b, bill, first) == Some(&old[i].description)
                        && !financed.contains(&id)
                        && reason.is_none()
                        && plan.paid.insert(id)
                    {
                        continue;
                    }
                    reason.get_or_insert(Reason::SavedPaymentConflict);
                }
            } else {
                reason.get_or_insert(Reason::SavedRowConflict);
            }
        }
        if let Some(reason) = reason {
            plan.review
                .push(Review::entry(reason, first, currency.unwrap_or("unknown")));
            conflicts.push(Conflict {
                link: index,
                reason,
                candidates,
            });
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
            if e.date > evidence.today {
                plan.review.push(Review::entry(
                    Reason::FutureBooking,
                    e,
                    &account(s, &e.account)?.currency,
                ));
            } else {
                entries.push(e);
            }
        }
    }
    let counterparts = counterparts(evidence, b, history, &entries, from, until);
    Ok(Work {
        plan,
        used,
        financed,
        entries,
        counterparts,
        conflicts,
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

impl Plan {
    /// Two loaded months must explicitly agree on the same pair. The earlier
    /// plan owns its single durable link and both duplicate guards.
    pub(crate) fn check_boundary(&mut self, previous: &Plan, boundary: NaiveDate) -> Result<()> {
        let crosses = |link: &Link| {
            link.row.is_none()
                && link.entries.iter().any(|e| e.date < boundary)
                && link.entries.iter().any(|e| e.date >= boundary)
        };
        let expected: Vec<_> = previous.links.iter().filter(|link| crosses(link)).collect();
        ensure!(
            self.links.iter().filter(|link| crosses(link)).count() == expected.len()
                && expected.iter().all(|l| self.links.contains(l)),
            "both months must approve the same adjacent transfer"
        );
        self.links.retain(|l| !crosses(l));
        self.matched
            .retain(|e| !expected.iter().any(|l| l.entries.contains(e)));
        Ok(())
    }

    /// A payment either links a manual row, confirms an estimate or adds one debit.
    fn pay_bill(
        &mut self,
        debit: &Entry,
        name: &str,
        currency: &str,
        row: Option<usize>,
        history: &History,
        expected: &mut [i64; 2],
    ) -> Result<Row> {
        let mut matching = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.currency == currency && r.description == name);
        ensure!(
            matching.next().map(|(i, _)| i) == row && matching.next().is_none(),
            "select the unique bill row"
        );
        if let Some(i) = row {
            let existing = &self.rows[i];
            ensure!(
                existing.amount == debit.amount && same_window(existing.date, debit.date, 7),
                "row {i} does not match the payment"
            );
            if !existing.estimated {
                return Ok(existing.clone());
            }
        }
        ensure!(
            !history
                .applied
                .contains_key(&(debit.account.clone(), debit.id.clone()))
                && !self.rows.iter().enumerate().any(|(i, r)| Some(i) != row
                    && r.currency == currency
                    && r.amount == debit.amount
                    && same_window(r.date, debit.date, 7)),
            "possible duplicate payment"
        );
        let target = Row {
            date: debit.date,
            amount: debit.amount,
            currency: currency.into(),
            description: name.into(),
            estimated: false,
        };
        adjust(expected, currency, debit.amount)?;
        if let Some(i) = row {
            self.rows[i] = target.clone();
            self.updated += 1;
        } else {
            self.rows.push(target.clone());
            self.added += 1;
        }
        Ok(target)
    }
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
        if !self.conflicts.is_empty() {
            return Ok(self.plan);
        }
        // A matched deposit already appears in the sheet. Transfers net to zero.
        // Only new postings and confirmed estimates can change confirmed totals.
        let mut expected = confirmed_totals(&self.plan.rows)?;
        let mut claimed = HashSet::new();
        let mut take = |index: usize, payment: bool| -> Result<&Entry> {
            let &e = self.entries.get(index).context("unknown entry index")?;
            ensure!(claimed.insert(index), "repeated entry index {index}");
            let currency = &account(s, &e.account)?.currency;
            ensure!(
                e.amount != 0
                    && !label(b, e).is_empty()
                    && (payment || !b.reserved(currency, label(b, e))),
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
        // rows added by this review for booked entries, each with its own bank reference
        let mut posted = HashSet::new();
        for decision in decisions {
            let mut statement = None;
            let (entries, row) = match decision {
                Decision::PayBill { entry, bill, row } => {
                    let e = take(entry, true)?;
                    let (id, invoice) = s
                        .bills
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| (from..=until).contains(&v.due))
                        .nth(bill)
                        .context("unknown bill index")?;
                    let name = payment_label(s, b, invoice, e).context(
                        "payment requires a matching debit and verified closed statement",
                    )?;
                    let currency = &account(s, &e.account)?.currency;
                    ensure!(
                        !self.financed.contains(&id) && self.plan.paid.insert(id),
                        "bill {bill} already accounted for"
                    );
                    if let Some(i) = row {
                        reserve(i)?;
                    }
                    let target =
                        self.plan
                            .pay_bill(e, name, currency, row, history, &mut expected)?;
                    statement = Some(Statement {
                        card: invoice.account.clone(),
                        due: invoice.due,
                    });
                    (vec![e.clone()], Some(target))
                }
                Decision::AdjacentTransfer { entry } => {
                    let local = take(entry, false)?;
                    let peer = self.counterparts[entry]
                        .filter(|e| e.date.with_day(1) != local.date.with_day(1))
                        .context("no unique available transfer in the adjacent month")?;
                    let (debit, credit) = if local.amount < 0 {
                        (local, peer)
                    } else {
                        (peer, local)
                    };
                    (vec![debit.clone(), credit.clone()], None)
                }
                Decision::Transfer { debit, credit } => {
                    let outgoing = take(debit, false)?;
                    let incoming = take(credit, false)?;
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
                            && !b.reserved(&target.currency, &target.description),
                        "row {row} requires a confirmed noncash match"
                    );
                    let mut group = Vec::new();
                    let mut total = 0_i64;
                    for index in entries {
                        let e = take(index, false)?;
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
                    let e = take(entry, false)?;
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
                            && !b.reserved(&target.currency, &target.description)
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
                    let e = take(entry, false)?;
                    let currency = &account(s, &e.account)?.currency;
                    let mut name = description
                        .as_deref()
                        .unwrap_or_else(|| label(b, e))
                        .trim()
                        .to_owned();
                    ensure!(
                        !name.is_empty()
                            && name.len() <= 512
                            && !name.chars().any(char::is_control)
                            && !b.reserved(currency, &name)
                            && !b.transfers.contains(&e.description)
                            && !history
                                .applied
                                .contains_key(&(e.account.clone(), e.id.clone())),
                        "invalid posting for entry {entry}"
                    );
                    ensure!(
                        !self
                            .plan
                            .rows
                            .iter()
                            .enumerate()
                            .any(|(i, r)| (e.is_provisional() || !posted.contains(&i))
                                && r.currency == *currency
                                && ((r.date == e.date
                                    && (r.amount == e.amount || r.description == name))
                                    || (r.estimated
                                        && (r.description == name
                                            || r.description == label(b, e)))
                                    || (r.amount == e.amount
                                        && same_window(r.date, e.date, 7)
                                        && (r.estimated
                                            || r.description == name
                                            || r.description == label(b, e))))),
                        "possible duplicate for entry {entry}, match or defer"
                    );
                    // identical rows would leave their saved links ambiguous on the next run
                    let base = name.clone();
                    let mut copy = 1;
                    while self.plan.rows.iter().any(|r| {
                        r.date == e.date
                            && r.amount == e.amount
                            && r.currency == *currency
                            && r.description == name
                    }) {
                        copy += 1;
                        name = format!("{base} ({copy})");
                    }
                    let target = Row {
                        date: e.date,
                        amount: e.amount,
                        currency: currency.clone(),
                        description: name,
                        estimated: false,
                    };
                    adjust(&mut expected, currency, e.amount)?;
                    if !e.is_provisional() {
                        posted.insert(self.plan.rows.len());
                    }
                    self.plan.rows.push(target.clone());
                    self.plan.added += 1;
                    (vec![e.clone()], Some(target))
                }
            };
            self.plan.matched.extend(entries.iter().cloned());
            // provisional groups are needed for replay but never saved as active links
            let currency = Some(account(s, &entries[0].account)?.currency.clone());
            self.plan.links.push(Link {
                entries,
                row,
                currency,
                statement,
            });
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
