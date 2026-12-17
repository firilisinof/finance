//! Enable Banking personal account access.
//! <https://enablebanking.com/docs/api/reference/>
use std::{collections::HashSet, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::blocking::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Account, Entry, Kind, Snapshot};

mod onboard;
pub use onboard::onboard;

#[derive(Deserialize)]
pub struct Config {
    pub app_id: String,
    pub key_file: PathBuf,
    #[serde(default)]
    pub sessions: Vec<String>,
    #[serde(default)]
    pub exclude_currencies: Vec<String>,
}

const HOST: &str = "https://api.enablebanking.com";

fn minor(value: &str) -> Result<i64> {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    ensure!(
        digits(whole) && digits(fraction) && fraction.bytes().skip(2).all(|b| b == b'0'),
        "invalid Enable Banking amount"
    );
    let sign = if value.starts_with('-') { "-" } else { "" };
    let cents = &fraction[..fraction.len().min(2)];
    format!("{sign}{whole}{cents:0<2}")
        .parse()
        .map_err(|_| anyhow::anyhow!("Enable Banking amount out of range"))
}

fn field<'a>(item: &'a Value, key: &str) -> Result<&'a str> {
    item[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("invalid or missing Enable Banking {key}"))
}

fn list<'a>(item: &'a Value, key: &str) -> Result<&'a [Value]> {
    item[key]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("missing Enable Banking {key} list"))
}

fn account(bank: &str, hash: &str, body: &Value) -> Result<Account> {
    let balances = list(body, "balances")?;
    let mut currency = None;
    for balance in balances {
        let c = field(&balance["balance_amount"], "currency")?;
        ensure!(
            matches!(c, "EUR" | "BRL"),
            "unsupported Enable Banking currency"
        );
        ensure!(
            currency.replace(c).is_none_or(|old| old == c),
            "inconsistent account currencies"
        );
    }
    let currency = currency.context("missing balances")?;
    for kind in ["ITBD", "CLBD", "ITAV", "CLAV", "XPCD"] {
        let mut matches = balances.iter().filter(|b| b["balance_type"] == kind);
        if let Some(balance) = matches.next() {
            ensure!(matches.next().is_none(), "ambiguous Enable Banking balance");
            return Ok(Account {
                id: format!("enable:{hash}:{currency}"),
                name: bank.to_owned(),
                currency: currency.into(),
                kind: Kind::Bank,
                balance: minor(field(&balance["balance_amount"], "amount")?)?,
                expected_balance: kind == "XPCD",
            });
        }
    }
    bail!("no usable Enable Banking balance")
}

fn booked(account: &Account, tx: &Value) -> Result<Option<Entry>> {
    match field(tx, "status")? {
        "PDNG" => return Ok(None),
        "BOOK" => (),
        _ => bail!("unexpected Enable Banking transaction status"),
    }
    let amount = &tx["transaction_amount"];
    ensure!(
        field(amount, "currency")? == account.currency,
        "unexpected transaction currency"
    );
    let value = minor(field(amount, "amount")?)?;
    ensure!(value >= 0, "negative unsigned transaction amount");
    let (amount, party) = match field(tx, "credit_debit_indicator")? {
        "DBIT" => (-value, "creditor"),
        "CRDT" => (value, "debtor"),
        _ => bail!("invalid debit or credit indicator"),
    };
    let details = tx["remittance_information"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let has_details = !details.trim().is_empty();
    let description = if !has_details {
        field(&tx[party], "name")
            .unwrap_or("Bank transaction")
            .to_owned()
    } else {
        details
    };
    let date = field(tx, "booking_date")?
        .parse::<NaiveDate>()
        .context("invalid booking date")?;
    // transaction_id may change across reads, even for a booked transaction
    // https://enablebanking.com/docs/faq
    let id = if tx["entry_reference"].is_null() {
        ensure!(has_details, "missing bank reference and remittance");
        let key = serde_json::to_vec(&(&account.id, date, amount, &description))?;
        format!("provisional:{:x}", Sha256::digest(key))
    } else {
        let reference = field(tx, "entry_reference")?;
        ensure!(
            !reference.starts_with("provisional:"),
            "reserved bank reference"
        );
        reference.to_owned()
    };
    Ok(Some(Entry {
        id,
        account: account.id.clone(),
        date,
        amount,
        description,
        pending: false,
        bill_month: None,
    }))
}

fn identifier(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid Enable Banking identifier"
    );
    Ok(id)
}

fn collect(
    sessions: &[String],
    excluded: &[String],
    since: NaiveDate,
    now: DateTime<Utc>,
    mut get: impl FnMut(&str, &[(&str, &str)]) -> Result<Value>,
) -> Result<Snapshot> {
    ensure!(!sessions.is_empty(), "configure an Enable Banking session");
    ensure!(
        excluded
            .iter()
            .all(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase())),
        "invalid currency exclusion"
    );
    let mut snapshot = Snapshot::default();
    let mut account_ids = HashSet::new();
    for sid in sessions {
        let session = get(&format!("/sessions/{}", identifier(sid)?), &[])?;
        let until = field(&session["access"], "valid_until")?.parse::<DateTime<Utc>>()?;
        ensure!(
            session["status"] == "AUTHORIZED" && until > now,
            "renew Enable Banking consent"
        );
        let bank = field(&session["aspsp"], "name")?;
        let refs = list(&session, "accounts_data")?;
        let mut uids: HashSet<_> = list(&session, "accounts")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        ensure!(
            !refs.is_empty()
                && refs.len() == uids.len()
                && uids.len() == list(&session, "accounts")?.len(),
            "incomplete Enable Banking account list"
        );
        for item in refs {
            let uid = identifier(field(item, "uid")?)?;
            ensure!(uids.remove(uid), "inconsistent Enable Banking account IDs");
            let hash = field(item, "identification_hash")?;
            let body = get(&format!("/accounts/{uid}/balances"), &[])?;
            let balances = list(&body, "balances")?;
            if !balances.is_empty()
                && excluded.iter().any(|currency| {
                    balances
                        .iter()
                        .all(|v| v["balance_amount"]["currency"] == currency.as_str())
                })
            {
                continue;
            }
            let bank_account = account(bank, hash, &body)?;
            ensure!(
                account_ids.insert(bank_account.id.clone()),
                "duplicate Enable Banking account"
            );
            transactions(&bank_account, uid, since, &mut get, &mut snapshot.entries)?;
            snapshot.accounts.push(bank_account);
        }
    }
    Ok(snapshot)
}

fn transactions(
    account: &Account,
    uid: &str,
    since: NaiveDate,
    get: &mut impl FnMut(&str, &[(&str, &str)]) -> Result<Value>,
    entries: &mut Vec<Entry>,
) -> Result<()> {
    let path = format!("/accounts/{uid}/transactions");
    let from = since.to_string();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    let mut ids = HashSet::new();
    loop {
        let mut query = vec![("date_from", from.as_str()), ("transaction_status", "BOOK")];
        if let Some(key) = cursor.as_deref() {
            query.push(("continuation_key", key));
        }
        let page = get(&path, &query)?;
        for tx in list(&page, "transactions")? {
            if let Some(entry) = booked(account, tx)? {
                ensure!(
                    ids.insert(entry.id.clone()),
                    "duplicate Enable Banking entry reference"
                );
                if entry.date >= since {
                    entries.push(entry);
                }
            }
        }
        if page["continuation_key"].is_null() {
            break;
        }
        let key = field(&page, "continuation_key")?;
        ensure!(
            seen.len() < 1000 && seen.insert(key.to_owned()),
            "Enable Banking pagination did not converge"
        );
        cursor = Some(key.to_owned());
    }

    Ok(())
}

fn signature_parts(id: &str, now: i64) -> (Header, Value) {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(id.into());
    (
        header,
        json!({"iss":"enablebanking.com","aud":"api.enablebanking.com","iat":now,"exp":now+300}),
    )
}

struct Api {
    client: Client,
    app_id: String,
    key: EncodingKey,
}

impl Api {
    fn new(cfg: &Config) -> Result<Self> {
        identifier(&cfg.app_id)?;
        let pem = std::fs::read(&cfg.key_file)
            .map_err(|_| anyhow::anyhow!("could not read Enable Banking key"))?;
        let key = EncodingKey::from_rsa_pem(&pem)
            .map_err(|_| anyhow::anyhow!("invalid Enable Banking RSA key"))?;
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .context("Enable Banking client initialization failed")?;
        Ok(Self {
            client,
            app_id: cfg.app_id.clone(),
            key,
        })
    }

    fn send(&self, request: RequestBuilder) -> Result<Value> {
        let (header, claims) = signature_parts(&self.app_id, Utc::now().timestamp());
        let token = encode(&header, &claims, &self.key)
            .map_err(|_| anyhow::anyhow!("could not sign Enable Banking request"))?;
        // strip request URLs, private response bodies and session IDs from diagnostics
        let response = request
            .bearer_auth(token)
            .send()
            .map_err(|_| anyhow::anyhow!("Enable Banking network error"))?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "Enable Banking failed with HTTP {status}"
        );
        response
            .json()
            .map_err(|_| anyhow::anyhow!("invalid Enable Banking response"))
    }
}

pub fn fetch(cfg: &Config, since: NaiveDate) -> Result<Snapshot> {
    ensure!(
        !cfg.sessions.is_empty(),
        "configure an Enable Banking session"
    );
    let api = Api::new(cfg)?;
    collect(
        &cfg.sessions,
        &cfg.exclude_currencies,
        since,
        Utc::now(),
        |path, query| api.send(api.client.get(format!("{HOST}{path}")).query(query)),
    )
}

fn consent_request(
    catalog: &Value,
    bank: &str,
    country: &str,
    redirect: &str,
    state: &str,
    now: DateTime<Utc>,
) -> Result<Value> {
    let callback = reqwest::Url::parse(redirect).context("invalid callback URL")?;
    let local = matches!(
        callback.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    );
    ensure!(
        callback.scheme() == "https" || (callback.scheme() == "http" && local),
        "callback must use HTTPS or loopback"
    );
    ensure!(!state.trim().is_empty(), "missing authorization state");
    let institution = list(catalog, "aspsps")?
        .iter()
        .find(|a| a["name"] == bank && a["country"] == country)
        .context("Enable Banking institution not found for country")?;
    let seconds = institution["maximum_consent_validity"]
        .as_i64()
        .filter(|v| *v > 0)
        .context("missing maximum consent validity")?
        .min(180 * 86400);
    let until = (now + chrono::Duration::seconds(seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    Ok(json!({
        "access":{"valid_until":until},
        "aspsp":{"name":bank,"country":country},
        "psu_type":"personal",
        "state":state,
        "redirect_url":redirect
    }))
}

fn consent_link(response: &Value) -> Result<String> {
    let value = field(response, "url")?;
    let url = reqwest::Url::parse(value)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            // both origins are in use during the migration from tilisy
            // https://enablebanking.com/blog/2026/06/12/enable-banking-changelog-may-2026
            && matches!(url.host_str(), Some("auth.enablebanking.com" | "tilisy.enablebanking.com")),
        "unexpected consent URL"
    );
    Ok(value.to_owned())
}

fn session_id(response: &Value) -> Result<String> {
    Ok(identifier(field(response, "session_id")?)?.to_owned())
}

/// Start account information consent. The caller must provide a random, single-use
/// state and treat the returned authorization URL as private.
pub fn authorize(
    cfg: &Config,
    bank: &str,
    country: &str,
    redirect: &str,
    state: &str,
) -> Result<String> {
    let api = Api::new(cfg)?;
    let catalog = api.send(api.client.get(format!("{HOST}/aspsps")).query(&[
        ("country", country),
        ("service", "AIS"),
        ("psu_type", "personal"),
    ]))?;
    let body = consent_request(&catalog, bank, country, redirect, state, Utc::now())?;
    consent_link(&api.send(api.client.post(format!("{HOST}/auth")).json(&body))?)
}

/// Call only after checking callback state. Keep the session ID in private config.
pub fn exchange(cfg: &Config, code: &str) -> Result<String> {
    ensure!(!code.trim().is_empty(), "missing authorization code");
    let api = Api::new(cfg)?;
    session_id(
        &api.send(
            api.client
                .post(format!("{HOST}/sessions"))
                .json(&json!({"code":code})),
        )?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_minor_units_without_rounding() {
        for (text, cents) in [
            ("0", 0),
            ("1.2", 120),
            ("-42.32", -4232),
            ("90071992547409.91", 9007199254740991),
            ("1.0200", 102),
        ] {
            assert_eq!(minor(text).unwrap(), cents);
        }
        for invalid in ["", "+2", "1.001", "0.", "1e2", ".1", "92233720368547758.08"] {
            assert!(minor(invalid).is_err());
        }
    }

    fn balances() -> Value {
        json!({"balances":[
            {"balance_type":"ITAV","balance_amount":{"currency":"EUR","amount":"5.01"}},
            {"balance_type":"CLBD","balance_amount":{"currency":"EUR","amount":"7.02"}},
            {"balance_type":"ITBD","balance_amount":{"currency":"EUR","amount":"8.03"}}
        ]})
    }
    fn debit() -> Value {
        json!({"status":"BOOK", "entry_reference":"entry1", "transaction_id":"temporary", "credit_debit_indicator":"DBIT",
            "booking_date":"2026-03-01", "transaction_date":"2026-02-28",
            "transaction_amount":{"amount":"12.01","currency":"EUR"},
            "remittance_information":["Shop", "purchase"]})
    }
    #[test]
    fn expected_balance_is_a_labelled_fallback_only() {
        let expected =
            json!({"balance_type":"XPCD","balance_amount":{"currency":"EUR","amount":"6.09"}});
        let only = json!({"balances":[expected]});
        let a = account("N26", "sample", &only).unwrap();
        assert_eq!(a.balance, 609);
        assert_eq!(serde_json::to_value(a).unwrap()["expected_balance"], true);
        let mut both = balances();
        both["balances"]
            .as_array_mut()
            .unwrap()
            .push(expected.clone());
        assert_eq!(account("N26", "sample", &both).unwrap().balance, 803);
        assert!(account("N26", "sample", &json!({"balances":[expected,expected]})).is_err());
    }
    #[test]
    fn prefer_current_booked_balance_and_stable_identifier() {
        let a = account("Example", "stable", &balances()).unwrap();
        assert_eq!(a.id, "enable:stable:EUR");
        assert_eq!(a.balance, 803);
        let mut bad = balances();
        bad["balances"][2]["balance_amount"]["currency"] = json!("BRL");
        assert!(account("Example", "stable", &bad).is_err());
        assert!(account("Example", "stable", &json!({"balances":[]})).is_err());
    }
    #[test]
    fn posted_transactions_have_immutable_references_sign_and_booking_date() {
        let a = Account {
            id: "bank".into(),
            kind: Kind::Bank,
            currency: "EUR".into(),
            name: "Example".into(),
            balance: 100,
            expected_balance: false,
        };
        let mut tx = debit();
        let entry = booked(&a, &tx).unwrap().unwrap();
        assert_eq!(entry.amount, -1201);
        assert_eq!(entry.id, "entry1");
        assert_eq!(entry.date.to_string(), "2026-03-01");
        assert_eq!(entry.description, "Shop purchase");
        tx["credit_debit_indicator"] = json!("CRDT");
        assert_eq!(booked(&a, &tx).unwrap().unwrap().amount, 1201);
        tx["transaction_amount"]["currency"] = json!("BRL");
        assert!(booked(&a, &tx).is_err());
        tx["transaction_amount"]["currency"] = json!("EUR");
        tx["entry_reference"] = Value::Null;
        tx["remittance_information"] = Value::Null;
        assert!(booked(&a, &tx).is_err());
        tx["status"] = json!("PDNG");
        assert_eq!(booked(&a, &tx).unwrap(), None);
    }

    fn session() -> Value {
        json!({"status":"AUTHORIZED","access":{"valid_until":"2026-04-04T00:00:00Z"},
               "aspsp":{"name":"Example"},"accounts":["temp"],"accounts_data":[{"uid":"temp","identification_hash":"stable"}]})
    }

    fn import(session: Value, first: Value, last: Value) -> Result<Snapshot> {
        let since = "2026-03-01".parse().unwrap();
        let now = "2026-03-05T00:00:00Z".parse().unwrap();
        let mut pages = [first, last].into_iter();
        collect(
            &["session".into()],
            &[],
            since,
            now,
            |path, query| match path {
                "/sessions/session" => Ok(session.clone()),
                "/accounts/temp/balances" => Ok(balances()),
                "/accounts/temp/transactions" => {
                    assert!(query.contains(&("transaction_status", "BOOK")));
                    assert!(query.contains(&("date_from", "2026-03-01")));
                    assert_eq!(
                        query.contains(&("continuation_key", "page2")),
                        pages.len() == 1
                    );
                    Ok(pages.next().expect("unexpected page"))
                }
                _ => panic!("unexpected request"),
            },
        )
    }

    #[test]
    fn only_explicitly_excluded_single_currency_accounts_skip_transactions() {
        let run = |excluded: &[String], extra: Value| {
            let mut s = session();
            s["accounts"] = json!(["temp", "other"]);
            s["accounts_data"]
                .as_array_mut()
                .unwrap()
                .push(json!({"uid":"other","identification_hash":"other-stable"}));
            collect(
                &["session".into()],
                excluded,
                "2026-03-01".parse().unwrap(),
                "2026-03-05T00:00:00Z".parse().unwrap(),
                |path, _| match path {
                    "/sessions/session" => Ok(s.clone()),
                    "/accounts/temp/balances" => Ok(balances()),
                    "/accounts/temp/transactions" => Ok(json!({"transactions":[]})),
                    "/accounts/other/balances" => Ok(extra.clone()),
                    _ => panic!("unexpected transaction call"),
                },
            )
        };
        let mut usd = json!({"balances":[{"balance_type":"ITAV","balance_amount":{"currency":"USD","amount":"5.01"}}]});
        let excluded = ["USD".to_owned()];
        assert!(run(&[], usd.clone()).is_err());
        assert_eq!(run(&excluded, usd.clone()).unwrap().accounts.len(), 1);
        usd["balances"]
            .as_array_mut()
            .unwrap()
            .push(balances()["balances"][0].clone());
        assert!(run(&excluded, usd).is_err());
        assert!(run(&excluded, json!({"balances":[]})).is_err());
    }
    #[test]
    fn missing_reference_requires_an_unambiguous_booked_record() {
        let mut tx = debit();
        tx["entry_reference"] = Value::Null;
        let load = |tx: &Value| import(session(), json!({"transactions":[tx]}), Value::Null);
        let first = load(&tx).unwrap().entries.remove(0);
        assert!(first.id.starts_with("provisional:"));
        assert!(!first.id.contains("Shop"));
        tx["transaction_id"] = json!("changed");
        assert_eq!(load(&tx).unwrap().entries[0].id, first.id);
        assert!(import(session(), json!({"transactions":[tx,tx]}), Value::Null).is_err());
        tx["remittance_information"] = json!(["different"]);
        assert_ne!(load(&tx).unwrap().entries[0].id, first.id);
        tx["remittance_information"] = Value::Null;
        assert!(load(&tx).is_err());
    }
    #[test]
    fn follows_cursor_and_keeps_stable_account() {
        let mut next = debit();
        next["entry_reference"] = json!("entry2");
        let s = import(
            session(),
            json!({"transactions":[debit()],"continuation_key":"page2"}),
            json!({"transactions":[next],"continuation_key":null}),
        )
        .unwrap();
        assert_eq!(s.accounts.len(), 1);
        assert_eq!(s.entries.len(), 2);
        assert_eq!(s.entries[1].account, "enable:stable:EUR");
    }

    #[test]
    fn expired_revoked_and_incomplete_sessions_fail() {
        let mut s = session();
        for (ptr, val) in [
            ("/access/valid_until", json!("2026-03-04T00:00:00Z")),
            ("/status", json!("REVOKED")),
            ("/accounts_data", json!([])),
            ("/accounts_data/0/uid", json!("other")),
        ] {
            *s.pointer_mut(ptr).unwrap() = val;
            assert!(import(s, json!({"transactions":[]}), Value::Null).is_err());
            s = session();
        }
    }

    #[test]
    fn duplicate_entries_and_cursor_loops_fail() {
        let page = json!({"transactions":[debit()],"continuation_key":"page2"});
        assert!(import(session(), page.clone(), json!({"transactions":[debit()]})).is_err());
        assert!(
            import(
                session(),
                page,
                json!({"transactions":[],"continuation_key":"page2"})
            )
            .is_err()
        );
    }

    #[test]
    fn short_lived_rsa_application_token() {
        let (header, claims) = signature_parts("test-id", 100);
        assert_eq!(header.kid.as_deref(), Some("test-id"));
        assert_eq!(header.alg, jsonwebtoken::Algorithm::RS256);
        assert_eq!(header.typ.as_deref(), Some("JWT"));
        assert_eq!(
            claims,
            json!({"iss":"enablebanking.com","aud":"api.enablebanking.com","iat":100,"exp":400})
        );
    }
    #[test]
    fn fail_before_network_without_a_valid_key_or_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg = Config {
            app_id: "example".into(),
            key_file: temp.path().join("private-path"),
            sessions: Vec::new(),
            exclude_currencies: Vec::new(),
        };
        let date = "2026-03-01".parse().unwrap();
        assert!(
            fetch(&cfg, date)
                .unwrap_err()
                .to_string()
                .contains("session")
        );
        cfg.sessions.push("test-consent".to_owned());
        for _ in 0..2 {
            let error = format!("{:#}", fetch(&cfg, date).unwrap_err());
            for secret in ["test-consent", "private-path", "SECRET"] {
                assert!(!error.contains(secret));
            }
            std::fs::write(&cfg.key_file, b"SECRET").unwrap();
        }
    }

    #[test]
    fn request_only_personal_access_for_registered_bank_with_its_limit() {
        let catalog =
            json!({"aspsps":[{"name":"Example","country":"FR","maximum_consent_validity":86400}]});
        let now = "2026-03-01T00:00:00Z".parse().unwrap();
        let body = consent_request(
            &catalog,
            "Example",
            "FR",
            "https://example.test/return",
            "nonce",
            now,
        )
        .unwrap();
        assert_eq!(body["access"]["valid_until"], "2026-03-02T00:00:00Z");
        assert_eq!(body["psu_type"], "personal");
        assert_eq!(body["state"], "nonce");
        assert_eq!(body["aspsp"]["name"], "Example");
        assert!(
            consent_request(
                &catalog,
                "Example",
                "FR",
                "http://example.test/return",
                "nonce",
                now
            )
            .is_err()
        );
        assert!(
            consent_request(
                &catalog,
                "Other",
                "FR",
                "https://example.test/return",
                "nonce",
                now
            )
            .is_err()
        );
        assert!(
            consent_request(
                &catalog,
                "Example",
                "FR",
                "https://example.test/return",
                "",
                now
            )
            .is_err()
        );
    }
    #[test]
    fn accept_both_enable_banking_origins_only() {
        let legacy = "https://tilisy.enablebanking.com/ais/start?sessionid=example";
        assert_eq!(consent_link(&json!({"url":legacy})).unwrap(), legacy);
        for bad in [
            "http://tilisy.enablebanking.com/ais/start",
            "https://tilisy.enablebanking.com.test.invalid/ais/start",
            "https://auth.enablebanking.com:444/ais/start",
            "https://user@tilisy.enablebanking.com/ais/start",
            "https://other.enablebanking.com/ais/start",
        ] {
            assert!(consent_link(&json!({"url":bad})).is_err());
        }
    }

    #[test]
    fn validate_private_onboarding_responses() {
        let url = "https://auth.enablebanking.com/ais/start?sessionid=example";
        assert_eq!(consent_link(&json!({"url":url})).unwrap(), url);
        assert!(
            consent_link(&json!({"url":"https://auth.enablebanking.com.example.test/fake"}))
                .is_err()
        );
        assert_eq!(
            session_id(&json!({"session_id":"abc-123"})).unwrap(),
            "abc-123"
        );
        assert!(session_id(&json!({"session_id":"../bad"})).is_err());
    }
}
