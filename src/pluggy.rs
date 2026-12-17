//! Read-only imports from preauthorized Meu Pluggy items.

use crate::{Account, Bill, Entry, Kind, Snapshot};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Months, NaiveDate, Utc};
use reqwest::{
    blocking::{Client, Request},
    header::HeaderValue,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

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
        expected_balance: false,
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

// Some BRL statements arrive in ten-thousandths of a real. Accept a cent
// amount only if the corresponding payments corroborate it to half a cent.
fn statement_amount(row: &Value, currency: &str) -> Result<(i64, bool)> {
    let value = &row["totalAmount"];
    if let Ok(exact) = minor(value) {
        return Ok((exact, false));
    }
    let raw = value
        .as_number()
        .context("missing statement amount")?
        .to_string();
    let (main, fraction) = raw.split_once('.').context("invalid statement amount")?;
    let digits = fraction.trim_end_matches('0');
    ensure!(
        currency == "BRL"
            && (3..=4).contains(&digits.len())
            && digits.bytes().all(|c| c.is_ascii_digit()),
        "unsupported statement precision"
    );
    let units = format!("{main}{digits:0<4}")
        .parse::<i128>()
        .context("invalid statement amount")?;
    let near = i64::try_from(units / 100).context("statement overflow")?;
    let nearest = if (units % 100).abs() >= 50 {
        near.checked_add(units.signum() as i64)
            .context("statement overflow")?
    } else {
        near
    };
    let paid = row["payments"]
        .as_array()
        .filter(|v| !v.is_empty())
        .and_then(|payments| {
            payments.iter().try_fold(0i64, |sum, p| {
                if p["currencyCode"] != currency {
                    return None;
                }
                sum.checked_add(minor(&p["amount"]).ok()?)
            })
        });
    if let Some(total) = paid
        && (units - i128::from(total) * 100).abs() <= 50
    {
        return Ok((total, false));
    }
    Ok((nearest, true))
}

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
        let (amount, needs_review) = statement_amount(row, &card.currency)?;
        let bill = Bill {
            account: card.id.clone(),
            due,
            amount,
            closed: true,
            needs_review,
        };
        ensure!(
            bills.insert(due.with_day(1).unwrap(), bill).is_none(),
            "ambiguous Pluggy statement month"
        );
    }
    // open finance card balances are used credit limits, not invoice totals
    let Some(value) = raw["creditData"]["balanceDueDate"].as_str() else {
        return Ok(bills.into_values().collect());
    };
    let due = date(value)?;
    let start = due.with_day(1).unwrap();
    // a charge with no cycle could change any of the provisional totals
    if entries.iter().any(|e| e.pending && e.bill_month.is_none()) {
        return Ok(bills.into_values().collect());
    }
    for e in entries.iter().filter(|e| e.pending) {
        let month = e.bill_month.as_deref().context("missing card cycle")?;
        let cycle: NaiveDate = format!("{month}-01").parse()?;
        if cycle < start {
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
            needs_review: false,
        });
        if !bill.closed {
            bill.amount = bill.amount.checked_sub(e.amount).context("bill overflow")?;
        }
    }
    Ok(bills
        .into_values()
        .filter(|b| b.closed || b.amount > 0)
        .collect())
}

trait Api {
    fn get(&mut self, path: &str) -> Result<Value>;
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn results(page: &mut Value) -> Result<Vec<Value>> {
    match page
        .get_mut("results")
        .context("missing Pluggy page results")?
        .take()
    {
        Value::Array(v) => Ok(v),
        _ => anyhow::bail!("missing Pluggy page results"),
    }
}

fn pages(api: &mut impl Api, query: &str) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for number in 1..=1000 {
        let mut page = api.get(&format!("{query}&page={number}"))?;
        let count = page["totalPages"]
            .as_u64()
            .context("missing Pluggy page count")?;
        ensure!(
            page["page"] == number && number <= count.max(1),
            "invalid Pluggy page number"
        );
        rows.extend(results(&mut page)?);
        if number >= count {
            if let Some(total) = page.get("total") {
                ensure!(
                    total.as_u64() == Some(rows.len() as u64),
                    "incomplete Pluggy results"
                );
            }
            return Ok(rows);
        }
    }
    anyhow::bail!("too many Pluggy pages")
}

fn transactions(api: &mut impl Api, id: &str, since: Option<NaiveDate>) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let mut query = format!("?accountId={id}");
    if let Some(date) = since {
        query.push_str(&format!("&dateFrom={date}"));
    }
    for _ in 0..1000 {
        ensure!(seen.insert(query.clone()), "repeated Pluggy cursor");
        let mut page = api.get(&format!("/v2/transactions{query}"))?;
        rows.extend(results(&mut page)?);
        let cursor = page.get("next").context("missing Pluggy cursor")?;
        if cursor.is_null() {
            return Ok(rows);
        }
        let next = cursor.as_str().context("invalid Pluggy cursor")?;
        let mut url = reqwest::Url::parse("https://api.pluggy.ai/v2/transactions")?;
        let params = next
            .strip_prefix('?')
            .filter(|s| !s.contains('#'))
            .context("invalid Pluggy next query")?;
        url.set_query(Some(params));
        let mut account_ids = url.query_pairs().filter(|(k, _)| k == "accountId");
        ensure!(
            account_ids.next().is_some_and(|(_, v)| v == id)
                && account_ids.next().is_none()
                && url
                    .query_pairs()
                    .any(|(k, v)| k == "after" && !v.is_empty()),
            "unexpected Pluggy cursor scope"
        );
        query = next.to_owned();
    }
    anyhow::bail!("too many Pluggy cursors")
}

fn collect(
    api: &mut impl Api,
    items: &BTreeMap<String, String>,
    since: NaiveDate,
    now: DateTime<Utc>,
    max_age: u32,
) -> Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    let mut account_ids = BTreeSet::new();
    for (alias, item) in items {
        let item_status = api.get(&format!("/items/{item}"))?;
        check_item(&item_status, now, max_age)
            .with_context(|| format!("check Pluggy connection {alias}"))?;
        let accounts = pages(api, &format!("/accounts?itemId={item}"))?;
        ensure!(
            !accounts.is_empty(),
            "no Pluggy accounts available for {alias}"
        );
        for raw in accounts {
            if let Some(returned) = raw.get("itemId") {
                ensure!(
                    returned.as_str() == Some(item.as_str()),
                    "unexpected Pluggy item for account"
                );
            }
            let id = string(&raw, "id")?;
            ensure!(
                valid_id(id) && account_ids.insert(id.to_owned()),
                "invalid or duplicate Pluggy account"
            );
            let account = account(alias, &raw)?;
            let mut ids = BTreeSet::new();
            let mut entries = Vec::new();
            // earlier installments may still affect the current bill
            let cutoff = (account.kind == Kind::Bank).then_some(since);
            for entry in transactions(api, id, cutoff)? {
                let entry = transaction(&account, &entry)?;
                ensure!(ids.insert(entry.id.clone()), "duplicate Pluggy transaction");
                if entry.pending || entry.date >= since {
                    entries.push(entry);
                }
            }
            if account.kind == Kind::Card {
                let closed = pages(api, &format!("/bills?accountId={id}"))?;
                snapshot
                    .bills
                    .extend(card_bills(&account, &raw, &entries, &closed)?);
            }
            snapshot.accounts.push(account);
            snapshot.entries.extend(entries);
        }
    }
    Ok(snapshot)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub credentials_file: PathBuf,
    #[serde(default = "default_age")]
    pub max_age_hours: u32,
}

fn default_age() -> u32 {
    48
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Credentials {
    client_id: String,
    client_secret: String,
    items: BTreeMap<String, String>,
}

impl Config {
    fn load(&self) -> Result<Credentials> {
        let bytes =
            std::fs::read(&self.credentials_file).context("cannot read Pluggy credentials file")?;
        let creds: Credentials = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Pluggy credentials file"))?;
        let mut unique = BTreeSet::new();
        ensure!(
            self.max_age_hours > 0
                && !creds.client_id.trim().is_empty()
                && !creds.client_secret.trim().is_empty()
                && !creds.items.is_empty()
                && creds
                    .items
                    .iter()
                    .all(|(name, id)| valid_id(name) && valid_id(id) && unique.insert(id)),
            "invalid Pluggy configuration, item aliases or duplicate IDs"
        );
        Ok(creds)
    }
}

impl Credentials {
    fn auth_request(&self, client: &Client) -> Result<Request> {
        client
            .post("https://api.pluggy.ai/auth")
            .json(&serde_json::json!({"clientId":self.client_id,"clientSecret":self.client_secret}))
            .build()
            .map_err(|_| anyhow::anyhow!("invalid Pluggy auth request"))
    }
}

struct Pluggy {
    client: Client,
    api_key: HeaderValue,
}

fn execute(client: &Client, request: Request) -> Result<Value> {
    let response = client
        .execute(request)
        .map_err(|_| anyhow::anyhow!("Pluggy network request failed"))?;
    ensure!(
        response.status().is_success(),
        "Pluggy HTTP error {}",
        response.status().as_u16()
    );
    response
        .json()
        .map_err(|_| anyhow::anyhow!("invalid Pluggy response"))
}

impl Api for Pluggy {
    fn get(&mut self, path: &str) -> Result<Value> {
        let request = self
            .client
            .get(format!("https://api.pluggy.ai{path}"))
            .header("X-API-KEY", self.api_key.clone())
            .build()
            .map_err(|_| anyhow::anyhow!("invalid Pluggy request"))?;
        execute(&self.client, request)
    }
}

/// Read a complete snapshot or fail without publishing a partial import.
pub fn fetch(config: &Config, since: NaiveDate) -> Result<Snapshot> {
    let credentials = config.load()?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .context("cannot initialize Pluggy client")?;
    let auth = execute(&client, credentials.auth_request(&client)?)?;
    let mut api_key =
        HeaderValue::from_str(string(&auth, "apiKey")?).context("invalid Pluggy API key")?;
    api_key.set_sensitive(true);
    collect(
        &mut Pluggy { client, api_key },
        &credentials.items,
        since,
        Utc::now(),
        config.max_age_hours,
    )
}

#[cfg(test)]
mod tests;
