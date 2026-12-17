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
