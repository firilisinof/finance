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
fn card_and_bank_signs_and_foreign_currency() {
    let mut raw = account_json();
    let card = account("sample", &raw).unwrap();
    assert_eq!(card.id, "pluggy:sample:a1");
    assert_eq!(card.kind, Kind::Card);
    let mut tx = purchase();
    let charge = transaction(&card, &tx).unwrap();
    assert!(charge.pending);
    assert_eq!(charge.amount, -4255);
    assert_eq!(charge.bill_month.as_deref(), Some("2026-03"));
    tx["amount"] = json!(-10.22);
    assert_eq!(transaction(&card, &tx).unwrap().amount, 1022);
    raw["type"] = json!("BANK");
    raw["subtype"] = json!("CHECKING_ACCOUNT");
    let bank = account("sample", &raw).unwrap();
    tx["status"] = json!("POSTED");
    let entry = transaction(&bank, &tx).unwrap();
    assert!(!entry.pending);
    assert_eq!(entry.amount, -1022);
    tx["currencyCode"] = json!("USD");
    assert!(transaction(&bank, &tx).is_err());
    tx["amountInAccountCurrency"] = json!(-53.11);
    assert_eq!(transaction(&bank, &tx).unwrap().amount, -5311);
    tx["accountId"] = json!("different");
    assert!(transaction(&bank, &tx).is_err());
}
