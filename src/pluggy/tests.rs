use super::*;
use serde_json::json;

#[test]
fn signed_minor_units_do_not_round() {
    for (input, expected) in [
        ("-12.05", -1205),
        ("0.10", 10),
        ("0", 0),
        ("123.4", 12340),
        ("99999999999999.99", 9999999999999999),
    ] {
        assert_eq!(
            minor(&serde_json::from_str(input).unwrap()).unwrap(),
            expected
        );
    }
    for input in ["0.001", "92233720368547759", "null", "\"1.99\""] {
        assert!(minor(&serde_json::from_str(input).unwrap()).is_err());
    }
}

fn current_item() -> serde_json::Value {
    json!({"status":"UPDATED","executionStatus":"SUCCESS","lastUpdatedAt":"2026-03-01T04:05:06.000Z","consentExpiresAt":"2026-08-03T00:00:00Z"})
}

#[test]
fn unhealthy_data_is_not_a_quiet_day() {
    let now = "2026-03-02T00:00:00Z".parse().unwrap();
    check_item(&current_item(), now, 48).unwrap();
    for (key, value) in [
        ("status", "LOGIN_ERROR"),
        ("executionStatus", "PARTIAL_SUCCESS"),
        ("lastUpdatedAt", "2026-02-25T00:00:00Z"),
        ("consentExpiresAt", "2026-02-24T11:00:00Z"),
    ] {
        let mut item = current_item();
        item[key] = value.into();
        assert!(check_item(&item, now, 48).is_err());
    }
}

fn account_json() -> Value {
    json!({"id":"a1","type":"CREDIT","subtype":"CREDIT_CARD","currencyCode":"BRL","balance":52.34,"creditData":{"balanceDueDate":"2026-03-10"}})
}

fn purchase() -> Value {
    json!({"id":"t1","accountId":"a1","date":"2026-02-20T00:00:00.000Z","description":"Example","currencyCode":"BRL","status":"PENDING","amount":42.55,"creditCardMetadata":{"billForecastDate":"2026-03"}})
}

#[test]
fn provider_ids_cannot_be_mistaken_for_provisional_entries() {
    let card = account("sample", &account_json()).unwrap();
    let mut tx = purchase();
    tx["id"] = json!("provisional:private-id");
    tx["status"] = json!("POSTED");
    let error = transaction(&card, "a1", &tx).unwrap_err();
    assert_eq!(error.to_string(), "reserved Pluggy transaction ID");
}

#[test]
fn card_and_bank_signs_and_foreign_currency() {
    let mut raw = account_json();
    let card = account("sample", &raw).unwrap();
    assert_eq!(card.id, "pluggy:sample:a1");
    assert_eq!(card.kind, Kind::Card);
    let mut tx = purchase();
    let charge = transaction(&card, "a1", &tx).unwrap();
    assert!(charge.pending);
    assert_eq!(charge.amount, -4255);
    assert_eq!(charge.bill_month.as_deref(), Some("2026-03"));
    tx["amount"] = json!(-10.22);
    assert_eq!(transaction(&card, "a1", &tx).unwrap().amount, 1022);
    raw["type"] = json!("BANK");
    raw["subtype"] = json!("CHECKING_ACCOUNT");
    let bank = account("sample", &raw).unwrap();
    tx["status"] = json!("POSTED");
    let entry = transaction(&bank, "a1", &tx).unwrap();
    assert!(!entry.pending);
    assert_eq!(entry.amount, -1022);
    tx["currencyCode"] = json!("USD");
    assert!(transaction(&bank, "a1", &tx).is_err());
    tx["amountInAccountCurrency"] = json!(-53.11);
    assert_eq!(transaction(&bank, "a1", &tx).unwrap().amount, -5311);
    tx["accountId"] = json!("different");
    assert!(transaction(&bank, "a1", &tx).is_err());
}

#[test]
fn invoices_use_exact_totals_and_keep_pending_charges_separate() {
    let raw = account_json();
    let card = account("sample", &raw).unwrap();
    let closed = json!({"dueDate":"2026-03-10T00:00:00Z","totalAmount":98.64,"totalAmountCurrencyCode":"BRL"});
    let pending = transaction(&card, "a1", &purchase()).unwrap();
    let mut next = pending.clone();
    next.bill_month = Some("2026-04".into());
    let mut credit = next.clone();
    credit.amount = 123;
    let bills = card_bills(&card, &raw, &[pending, next, credit], &[closed]).unwrap();
    assert_eq!(
        bills,
        vec![
            Bill {
                account: card.id.clone(),
                due: "2026-03-10".parse().unwrap(),
                amount: 9864,
                closed: true,
                needs_review: false
            },
            Bill {
                account: card.id.clone(),
                due: "2026-04-10".parse().unwrap(),
                amount: 4132,
                closed: false,
                needs_review: false
            },
        ]
    );
}

#[test]
fn used_credit_limit_never_substitutes_for_card_invoice() {
    let mut raw = account_json();
    raw["balance"] = json!(9876.54);
    let card = account("sample", &raw).unwrap();
    let charge = transaction(&card, "a1", &purchase()).unwrap();
    let mut installment = charge.clone();
    installment.id = "next".into();
    installment.bill_month = Some("2026-04".into());
    let bills = card_bills(&card, &raw, &[charge.clone(), installment.clone()], &[]).unwrap();
    assert_eq!(
        bills.iter().map(|b| b.amount).collect::<Vec<_>>(),
        vec![4255, 4255]
    );
    assert!(bills.iter().all(|bill| !bill.closed));
    assert!(card_bills(&card, &raw, &[], &[]).unwrap().is_empty());
    installment.bill_month = None;
    assert!(
        card_bills(&card, &raw, &[charge.clone(), installment], &[])
            .unwrap()
            .is_empty()
    );
    raw["creditData"] = json!(null);
    assert!(card_bills(&card, &raw, &[charge], &[]).unwrap().is_empty());
}

use std::collections::VecDeque;
struct FakeApi(VecDeque<(&'static str, Value)>);
impl Api for FakeApi {
    fn get(&mut self, path: &str) -> Result<Value> {
        let (expected, reply) = self.0.pop_front().unwrap();
        assert_eq!(path, expected);
        Ok(reply)
    }
}

#[test]
fn follows_provider_cursor_and_checks_all_accounts() {
    let mut second = purchase();
    second["id"] = json!("t2");
    let mut bank = account_json();
    bank["type"] = json!("BANK");
    bank["id"] = json!("a2");
    let mut api = FakeApi(VecDeque::from([
        ("/items/i1", current_item()),
        (
            "/accounts?itemId=i1&page=1",
            json!({"page":1,"totalPages":2,"results":[account_json()]}),
        ),
        (
            "/accounts?itemId=i1&page=2",
            json!({"page":2,"totalPages":2,"results":[bank]}),
        ),
        (
            "/v2/transactions?accountId=a1",
            json!({"results":[purchase()],"next":"?accountId=a1&after=abc%3D"}),
        ),
        (
            "/v2/transactions?accountId=a1&after=abc%3D",
            json!({"results":[second],"next":null}),
        ),
        (
            "/bills?accountId=a1&page=1",
            json!({"page":1,"totalPages":0,"results":[]}),
        ),
        (
            "/v2/transactions?accountId=a2&dateFrom=2026-02-01",
            json!({"results":[],"next":null}),
        ),
    ]));
    let now = "2026-03-02T00:00:00Z".parse().unwrap();
    let result = collect(
        &mut api,
        &BTreeMap::from([("bank".into(), "i1".into())]),
        "2026-02-01".parse().unwrap(),
        now,
        48,
    )
    .unwrap();
    assert_eq!(result.entries.len(), 2);
    assert_eq!(result.accounts.len(), 2);
    assert_eq!(result.bills.len(), 1);
    assert!(api.0.is_empty());
}

#[test]
fn rejects_broken_or_foreign_cursors() {
    for cursor in [
        "https://example.com",
        "?accountId=a2&after=ab",
        "?accountId=a1&after=abc",
    ] {
        let reply = json!({"results":[],"next":cursor});
        let mut api = FakeApi(VecDeque::from([
            (
                "/v2/transactions?accountId=a1&dateFrom=2026-02-01",
                reply.clone(),
            ),
            ("/v2/transactions?accountId=a1&after=abc", reply),
        ]));
        assert!(transactions(&mut api, "a1", Some("2026-02-01".parse().unwrap())).is_err());
    }
}

#[test]
fn config_and_auth_keep_item_ids_and_secrets_private() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("credentials");
    let config: Config = toml::from_str(&format!("credentials_file='{}'", file.display())).unwrap();
    assert_eq!(config.max_age_hours, 48);
    std::fs::write(
        &file,
        r#"{"clientId":"demo","clientSecret":"synthetic","items":{"example":"i1"}}"#,
    )
    .unwrap();
    let credentials = config.load().unwrap();
    assert_eq!(credentials.items["example"], "i1");
    let request = credentials
        .auth_request(&reqwest::blocking::Client::new())
        .unwrap();
    assert_eq!(request.url().as_str(), "https://api.pluggy.ai/auth");
    let body: Value = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
    assert_eq!(body, json!({"clientId":"demo","clientSecret":"synthetic"}));
    for items in [
        json!({}),
        json!({"demo":"i/1"}),
        json!({"a":"i1","b":"i1"}),
        json!({"":"id"}),
    ] {
        std::fs::write(
            &file,
            json!({"clientId":"demo","clientSecret":"synthetic","items":items}).to_string(),
        )
        .unwrap();
        let err = config.load().err().unwrap();
        assert!(!format!("{err:#}").contains("synthetic"));
    }
}

#[test]
fn malformed_results_cannot_panic_or_masquerade_as_empty() {
    for mut body in [json!("unexpected"), json!({}), json!({"results":{}})] {
        assert!(results(&mut body).is_err());
    }
}

#[test]
fn wrong_institution_is_rejected_before_fetching_transactions() {
    let mut account = account_json();
    account["itemId"] = json!("foreign");
    let mut api = FakeApi(VecDeque::from([
        ("/items/i1", current_item()),
        (
            "/accounts?itemId=i1&page=1",
            json!({"page":1,"totalPages":1,"results":[account]}),
        ),
    ]));
    let now = "2026-03-02T00:00:00Z".parse().unwrap();
    let err = collect(
        &mut api,
        &BTreeMap::from([("bank".into(), "i1".into())]),
        "2026-02-01".parse().unwrap(),
        now,
        48,
    )
    .unwrap_err();
    assert!(err.to_string().contains("item"));
}

#[test]
fn cursor_page_total_mismatch_fails_closed() {
    let mut api = FakeApi(VecDeque::from([(
        "/accounts?itemId=i1&page=1",
        json!({"page":1,"totalPages":1,"total":2,"results":[account_json()]}),
    )]));
    assert!(pages(&mut api, "/accounts?itemId=i1").is_err());
}

#[test]
fn fractional_brl_statement_requires_corresponding_cent_payment() {
    let raw = account_json();
    let card = account("sample", &raw).unwrap();
    let make = |total: Value, paid: Value| {
        let row = json!({"dueDate":"2026-03-10","totalAmount":total,"totalAmountCurrencyCode":"BRL","payments":[{"amount":paid,"currencyCode":"BRL"}]});
        Ok::<Bill, anyhow::Error>(card_bills(&card, &raw, &[], &[row])?.remove(0))
    };
    for (total, paid, expected) in [
        ("10.0043", "10.00", 1000),
        ("9.9985", "10.00", 1000),
        ("10.0050", "10.01", 1001),
        ("10.005", "10", 1000),
    ] {
        let bill = make(
            serde_json::from_str(total).unwrap(),
            serde_json::from_str(paid).unwrap(),
        )
        .unwrap();
        assert_eq!(bill.amount, expected);
        assert!(bill.closed);
        assert!(!bill.needs_review);
    }
    let partial = make(json!(15.1234), json!(10)).unwrap();
    assert!(partial.needs_review);
    assert_eq!(partial.amount, 1512);
    assert!(make(json!(15.12345), json!(15.12)).is_err());
    assert!(minor(&json!(10.0043)).is_err());
}
