use super::{Budget, Kind, Plan, Reason, Review, Row, Snapshot};
use chrono::NaiveDate;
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
    FinancedBill {
        debit: Reference,
        card: String,
        due: NaiveDate,
        statement: i64,
        payment_label: String,
    },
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
    pub(super) fn reserves(&self, currency: &str, name: &str) -> bool {
        self.currency == currency
            && match &self.action {
                Action::Receipts(receipts) => receipts.iter().any(|r| r.label == name),
                Action::FinancedBill { payment_label, .. } => payment_label == name,
                Action::Transfer { .. } => false,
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
    s: &Snapshot,
    b: &'a Budget,
    from: NaiveDate,
    until: NaiveDate,
    p: &mut Plan,
    used: &mut HashSet<usize>,
) -> (HashSet<Key<'a>>, HashSet<usize>) {
    let mut financed = HashSet::new();
    let mut claimed = HashSet::new();
    for (index, rule) in b
        .reviewed
        .iter()
        .enumerate()
        .filter(|(_, r)| (from..=until).contains(&r.date))
    {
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
