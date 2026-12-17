use super::{Budget, Kind, Plan, Row, Snapshot};
use chrono::NaiveDate;
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reviewed {
    date: NaiveDate,
    currency: String,
    amount: i64,
    action: Action,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Transfer { debit: Reference, credit: Reference },
    Receipts(Vec<Receipt>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    reference: Reference,
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    account: String,
    id: String,
}

type Key<'a> = (&'a str, &'a str);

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
) -> HashSet<Key<'a>> {
    let mut claimed = HashSet::new();
    for rule in b
        .reviewed
        .iter()
        .filter(|r| (from..=until).contains(&r.date))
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
                && !e.id.starts_with("provisional:")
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
                    p.review
                        .push(format!("{} reviewed transfer no longer matches", rule.date));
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
                    p.review
                        .push(format!("{} reviewed credits no longer match", rule.date));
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
    claimed
}
