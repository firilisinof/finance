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
