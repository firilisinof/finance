use super::{Budget, Evidence, Kind, Plan, Reason, Review, Row};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reviewed {
    date: NaiveDate,
    currency: String,
    amount: i64,
    action: Action,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Transfer {
        debit: Reference,
        credit: Reference,
    },
    Receipts(Vec<Receipt>),
    AdjacentDebit {
        debit: Reference,
        card: String,
        due: NaiveDate,
        resolution: Resolution,
    },
    FinancedBill {
        debit: Reference,
        card: String,
        due: NaiveDate,
        statement: i64,
        payment_label: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Resolution {
    Payment(String),
    Unrelated,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    reference: Reference,
    label: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    account: String,
    id: String,
}

type Key<'a> = (&'a str, &'a str);

impl Reviewed {
    /// Also reserve references from adjacent months during the transfer search.
    pub(super) fn claims(&self, e: &crate::Entry) -> bool {
        let key = (e.account.as_str(), e.id.as_str());
        match &self.action {
            Action::Transfer { debit, credit } => debit.key() == key || credit.key() == key,
            Action::Receipts(receipts) => receipts.iter().any(|r| r.reference.key() == key),
            Action::FinancedBill { debit, .. }
            | Action::AdjacentDebit {
                debit,
                resolution: Resolution::Payment(_),
                ..
            } => debit.key() == key,
            Action::AdjacentDebit {
                resolution: Resolution::Unrelated,
                ..
            } => false,
        }
    }

    pub(super) fn unrelated(&self, e: &crate::Entry, bill: &crate::Bill, currency: &str) -> bool {
        matches!(&self.action, Action::AdjacentDebit {
            debit, card, due, resolution: Resolution::Unrelated
        } if debit.key() == (e.account.as_str(), e.id.as_str())
            && !e.is_provisional() && e.date == self.date && self.currency == currency
            && self.amount == bill.amount && *card == bill.account && *due == bill.due)
    }

    pub(super) fn reserves(&self, currency: &str, name: &str) -> bool {
        self.currency == currency
            && match &self.action {
                Action::Receipts(receipts) => receipts.iter().any(|r| r.label == name),
                Action::FinancedBill { payment_label, .. } => payment_label == name,
                Action::AdjacentDebit {
                    resolution: Resolution::Payment(label),
                    ..
                } => label == name,
                Action::Transfer { .. } | Action::AdjacentDebit { .. } => false,
            }
    }

    pub fn financing(&self) -> Option<(&str, NaiveDate, i64)> {
        let Action::FinancedBill { due, statement, .. } = &self.action else {
            return None;
        };
        (self.amount > 0 && *statement > self.amount)
            .then(|| (self.currency.as_str(), *due, *statement - self.amount))
    }
}

impl Reference {
    fn key(&self) -> Key<'_> {
        (&self.account, &self.id)
    }
}

pub(super) fn resolve<'a>(
    evidence: &Evidence<'_>,
    b: &'a Budget,
    from: NaiveDate,
    until: NaiveDate,
    p: &mut Plan,
    used: &mut HashSet<usize>,
) -> (HashSet<Key<'a>>, HashSet<usize>) {
    let s = evidence.snapshot;
    let mut financed = HashSet::new();
    let mut claimed = HashSet::new();
    for (index, rule) in b.reviewed.iter().enumerate().filter(|(_, r)| {
        (from..=until).contains(&r.date)
            || matches!(&r.action, Action::AdjacentDebit {due, ..} if (from..=until).contains(due))
    }) {
        let mut verify = |r: &'a Reference, signed: i64| {
            let unique = claimed.insert(r.key());
            let mut found = s
                .entries
                .iter()
                .filter(|e| e.account == r.account && e.id == r.id);
            let e = found.next()?;
            (unique
                && found.next().is_none()
                && !e.pending
                && !e.is_provisional()
                && e.date <= evidence.today
                && e.date == rule.date
                && e.amount == signed
                && rule.amount > 0
                && !b.exclude_accounts.contains(&r.account)
                && s.accounts.iter().any(|a| {
                    a.id == r.account && a.kind == Kind::Bank && a.currency == rule.currency
                }))
            .then_some(e)
        };
        match &rule.action {
            Action::AdjacentDebit {
                resolution: Resolution::Unrelated,
                ..
            } => {}
            Action::AdjacentDebit {
                debit,
                card,
                due,
                resolution: Resolution::Payment(payment),
            } => {
                // check the same bank and statement evidence on both tabs
                let sent = rule.amount.checked_neg().and_then(|n| verify(debit, n));
                let bill = s
                    .bills
                    .iter()
                    .enumerate()
                    .find(|(_, v)| v.account == *card && v.due == *due);
                let mut payments = p
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.currency == rule.currency && r.description == *payment);
                if let Some(e) = sent
                    && rule.date.with_day(1) != due.with_day(1)
                    && (rule.date - *due).num_days().abs() <= 7
                    && let Some((id, bill)) = bill
                    && bill.closed
                    && !bill.needs_review
                    && bill.amount == rule.amount
                    && s.accounts.iter().any(|a| {
                        a.id == *card && a.kind == Kind::Card && a.currency == rule.currency
                    })
                    && let Some(label) = b.card_labels.get(card)
                    && !payment.trim().is_empty()
                    && !b.tagged_cash(&rule.currency, payment)
                    && !b.card_labels.values().any(|name| name == payment)
                {
                    if (from..=until).contains(due) {
                        if !p
                            .rows
                            .iter()
                            .any(|r| r.currency == rule.currency && r.description == *label)
                            && !financed.contains(&id)
                            && p.paid.insert(id)
                        {
                            continue;
                        }
                    } else if let Some((i, row)) = payments.next()
                        && payments.next().is_none()
                        && !row.estimated
                        && row.date == e.date
                        && row.amount == e.amount
                        && used.insert(i)
                    {
                        p.matched.push(e.clone());
                        continue;
                    }
                }
                p.review.push(Review::rule(
                    Reason::CrossMonthPayment,
                    rule.date,
                    &rule.currency,
                    index,
                ));
            }
            Action::Transfer { debit, credit } => {
                let sent = rule.amount.checked_neg().and_then(|n| verify(debit, n));
                let received = verify(credit, rule.amount);
                if debit.account == credit.account || sent.is_none() || received.is_none() {
                    p.review.push(Review::rule(
                        Reason::ReviewedTransferMismatch,
                        rule.date,
                        &rule.currency,
                        index,
                    ));
                }
            }
            Action::FinancedBill {
                debit,
                card,
                due,
                statement,
                payment_label,
            } => {
                let sent = rule.amount.checked_neg().and_then(|n| verify(debit, n));
                let bills: Vec<_> = s
                    .bills
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.account == *card && v.due == *due)
                    .collect();
                let payments: Vec<_> = p
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.currency == rule.currency && r.description == *payment_label)
                    .collect();
                if let Some(e) = sent
                    && (from..=until).contains(due)
                    && s.accounts.iter().any(|a| {
                        a.id == *card && a.kind == Kind::Card && a.currency == rule.currency
                    })
                    && let Some(label) = b.card_labels.get(card)
                    && !p.rows.iter().any(|r| {
                        r.date == *due && r.currency == rule.currency && r.description == *label
                    })
                    && let [(bill_index, bill)] = bills.as_slice()
                    && bill.closed
                    && !bill.needs_review
                    && bill.amount == *statement
                    && *statement > rule.amount
                    && !payment_label.trim().is_empty()
                    && !b.tagged_cash(&rule.currency, payment_label)
                    && let [(row_index, row)] = payments.as_slice()
                    && row.date == *due
                    && !row.estimated
                    && row.amount == e.amount
                    && used.insert(*row_index)
                    && !p.paid.contains(bill_index)
                    && financed.insert(*bill_index)
                {
                    p.matched.push(e.clone());
                } else {
                    p.review.push(Review::rule(
                        Reason::FinancedBillMismatch,
                        *due,
                        &rule.currency,
                        index,
                    ));
                }
            }
            Action::Receipts(receipts) => {
                let mut labels = HashSet::new();
                let mut confirmed = Vec::new();
                for receipt in receipts {
                    if let Some(e) = verify(&receipt.reference, rule.amount)
                        && !receipt.label.trim().is_empty()
                        && !b.tagged_cash(&rule.currency, &receipt.label)
                        && labels.insert(receipt.label.as_str())
                    {
                        confirmed.push(e);
                    }
                }
                let mut existing = HashSet::new();
                let mut conflict = receipts.is_empty() || confirmed.len() != receipts.len();
                for (i, row) in p.rows.iter().enumerate() {
                    if row.date != rule.date || row.currency != rule.currency {
                        continue;
                    }
                    let known = labels.contains(row.description.as_str());
                    if known || row.amount == rule.amount {
                        conflict |= !known
                            || row.estimated
                            || row.amount != rule.amount
                            || !existing.insert(row.description.clone())
                            || !used.insert(i);
                    }
                }
                if conflict {
                    p.review.push(Review::rule(
                        Reason::ReviewedReceiptsMismatch,
                        rule.date,
                        &rule.currency,
                        index,
                    ));
                    continue;
                }
                for receipt in receipts {
                    if !existing.contains(&receipt.label) {
                        p.rows.push(Row {
                            date: rule.date,
                            description: receipt.label.clone(),
                            currency: rule.currency.clone(),
                            amount: rule.amount,
                            estimated: false,
                        });
                        p.added += 1;
                    }
                }
                p.matched.extend(confirmed.into_iter().cloned());
            }
        }
    }
    (claimed, financed)
}
