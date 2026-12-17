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
