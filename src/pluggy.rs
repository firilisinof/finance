//! Read-only imports from preauthorized Meu Pluggy items.

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;

fn minor(value: &Value) -> Result<i64> {
    let repr = value
        .as_number()
        .context("missing Pluggy amount")?
        .to_string();
    let (whole, fraction) = repr.split_once('.').unwrap_or((&repr, ""));
    let fraction = fraction.trim_end_matches('0');
    ensure!(
        fraction.len() <= 2 && fraction.bytes().all(|n| n.is_ascii_digit()),
        "sub-cent Pluggy amount"
    );
    format!("{whole}{fraction:0<2}")
        .parse()
        .context("invalid Pluggy amount")
}

fn check_item(item: &Value, now: DateTime<Utc>, max_age: u32) -> Result<()> {
    ensure!(
        item["status"] == "UPDATED" && item["executionStatus"] == "SUCCESS",
        "Pluggy refresh incomplete. Check your connection and consent"
    );
    let timestamp = |key: &str| {
        item[key]
            .as_str()
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .context("invalid Pluggy freshness data")
    };
    if !item["consentExpiresAt"].is_null() {
        ensure!(
            timestamp("consentExpiresAt")? > now,
            "Pluggy consent expired"
        );
    }
    let elapsed = now - timestamp("lastUpdatedAt")?;
    ensure!(
        (0..=i64::from(max_age) * 3600).contains(&elapsed.num_seconds()),
        "stale Pluggy connection"
    );
    Ok(())
}

use crate::{Account, Entry, Kind};
use chrono::NaiveDate;

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing Pluggy {key}"))
}

fn date(value: &str) -> Result<NaiveDate> {
    if value.contains('T') {
        Ok(DateTime::parse_from_rfc3339(value)?.date_naive())
    } else {
        Ok(value.parse()?)
    }
}

fn account(alias: &str, v: &Value) -> Result<Account> {
    let id = string(v, "id")?;
    let kind = match string(v, "type")? {
        "BANK" => Kind::Bank,
        "CREDIT" if v["subtype"] == "CREDIT_CARD" => Kind::Card,
        _ => anyhow::bail!("unsupported Pluggy account type"),
    };
    let currency = string(v, "currencyCode")?;
    ensure!(
        matches!(currency, "BRL" | "EUR"),
        "unsupported Pluggy account currency"
    );
    Ok(Account {
        id: format!("pluggy:{alias}:{id}"),
        name: alias.into(),
        currency: currency.into(),
        kind,
        balance: minor(&v["balance"])?,
    })
}

fn transaction(account: &Account, v: &Value) -> Result<Entry> {
    ensure!(
        account.id.rsplit(':').next() == Some(string(v, "accountId")?),
        "unexpected Pluggy account"
    );
    let pending = match string(v, "status")? {
        "PENDING" => true,
        "POSTED" => false,
        _ => anyhow::bail!("unknown Pluggy transaction status"),
    };
    let amount = minor(if string(v, "currencyCode")? == account.currency {
        &v["amount"]
    } else {
        &v["amountInAccountCurrency"]
    })?;
    // pluggy uses positive values for card purchases and negative values for bank debits
    let amount = if account.kind == Kind::Card {
        amount.checked_neg().context("card amount overflow")?
    } else {
        amount
    };
    let bill_month = v["creditCardMetadata"]["billForecastDate"]
        .as_str()
        .map(str::to_owned);
    if let Some(month) = &bill_month {
        ensure!(
            month.len() == 7 && format!("{month}-01").parse::<NaiveDate>().is_ok(),
            "invalid Pluggy bill period"
        );
    }
    Ok(Entry {
        id: string(v, "id")?.into(),
        account: account.id.clone(),
        date: date(string(v, "date")?)?,
        description: string(v, "description")?.into(),
        amount,
        pending,
        bill_month,
    })
}

use crate::Bill;
use chrono::{Datelike, Months};
use std::collections::BTreeMap;

fn card_bills(
    card: &Account,
    raw: &Value,
    entries: &[Entry],
    closed: &[Value],
) -> Result<Vec<Bill>> {
    let mut bills = BTreeMap::new();
    for row in closed {
        ensure!(
            string(row, "totalAmountCurrencyCode")? == card.currency,
            "unexpected bill currency"
        );
        let due = date(string(row, "dueDate")?)?;
        let amount = minor(&row["totalAmount"])?;
        let bill = Bill {
            account: card.id.clone(),
            due,
            amount,
            closed: true,
        };
        ensure!(
            bills.insert(due.with_day(1).unwrap(), bill).is_none(),
            "ambiguous Pluggy statement month"
        );
    }
    // use the issuer's current total, which includes charges outside the requested window
    if let Some(value) = raw["creditData"]["balanceDueDate"].as_str() {
        let due = date(value)?;
        let start = due.with_day(1).unwrap();
        if card.balance > 0 {
            bills.entry(start).or_insert(Bill {
                account: card.id.clone(),
                due,
                amount: card.balance,
                closed: false,
            });
        }
        // only project later installments for which the issuer provided a cycle
        for e in entries.iter().filter(|e| e.pending) {
            let Some(month) = &e.bill_month else { continue };
            let cycle: NaiveDate = format!("{month}-01").parse()?;
            if cycle <= start {
                continue;
            }
            let days = (cycle
                .checked_add_months(Months::new(1))
                .context("invalid cycle")?
                - cycle)
                .num_days() as u32;
            let bill = bills.entry(cycle).or_insert_with(|| Bill {
                account: card.id.clone(),
                due: cycle.with_day(due.day().min(days)).unwrap(),
                amount: 0,
                closed: false,
            });
            if !bill.closed {
                bill.amount = bill.amount.checked_sub(e.amount).context("bill overflow")?;
            }
        }
    }
    Ok(bills
        .into_values()
        .filter(|b| b.closed || b.amount > 0)
        .collect())
}
