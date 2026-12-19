//! User-reported cash goes through the agent's explicit input channel, never a bank proposal.
use super::*;
use std::io::Write;
use std::process::Stdio;

fn fixture() -> Sandbox {
    let s = agent_sandbox();
    let dir = s.0.path();
    let path = dir.join("finance.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!(
            "{config}\n[budget.sheet_cash]\nfrom='{}'\nlabel='Cash'\ncurrency='EUR'\n",
            test_day()
        ),
    )
    .unwrap();
    let day = (test_day() - "1899-12-30".parse::<chrono::NaiveDate>().unwrap()).num_days();
    let mut grid: Value = serde_json::from_slice(&fs::read(dir.join("before")).unwrap()).unwrap();
    grid["values"].as_array_mut().unwrap().insert(
        3,
        json!([
            day,
            "Cash",
            "Receita",
            "Confirmado",
            25,
            "EUR",
            "=A1",
            "=A1"
        ]),
    );
    fs::write(dir.join("before"), grid.to_string()).unwrap();
    grid["values"][4] = json!([
        day,
        "Bakery (Cash)",
        "Despesa",
        "Confirmado",
        2.45,
        "EUR",
        "=A1",
        "=A1"
    ]);
    fs::write(dir.join("after"), grid.to_string()).unwrap();
    s
}

fn expense() -> Value {
    json!({"date":test_day(), "currency":"EUR", "description":"Bakery","spent":245})
}

fn submit(s: &Sandbox, input: &Value, flags: &[&str]) -> Output {
    let _spawning = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
    let mut child = Command::new(env!("CARGO_BIN_EXE_finance"))
        .env_clear()
        .env("TZ", &CLOCK.1)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("FINANCE_CONFIG", s.0.path().join("finance.toml"))
        .args(["execute", "--cash", "--json"])
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes());
    child.wait_with_output().unwrap()
}

fn accepted(s: &Sandbox, flags: &[&str]) -> Value {
    let output = submit(s, &expense(), flags);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn report_cash_before_bank_refresh_then_retry_without_double_spending() {
    let s = fixture();
    let dir = s.0.path();
    fs::write(dir.join("example.json"), "invalid").unwrap();
    assert!(!s.run(&["sync"]).status.success());
    let preview = accepted(&s, &[]);
    assert_eq!(preview["cash_after"], 2255);
    assert_eq!(preview["applied"], false);
    assert!(!dir.join("batch").exists());
    let result = accepted(&s, &["--apply"]);
    assert_eq!(result["applied"], true);
    assert_eq!(result["cash_after"], 2255);
    let batch = fs::read(dir.join("batch")).unwrap();
    let edits: Value = serde_json::from_slice(&batch).unwrap();
    assert_eq!(edits.as_array().unwrap().len(), 1);
    let values = &edits[0]["updateCells"]["rows"][0]["values"];
    assert_eq!(
        values[1]["userEnteredValue"]["stringValue"],
        "Bakery (Cash)"
    );
    assert_eq!(values[2]["userEnteredValue"]["stringValue"], "Despesa");
    assert_eq!(values[3]["userEnteredValue"]["stringValue"], "Confirmado");
    assert_eq!(values[4]["userEnteredValue"]["numberValue"], 2.45);
    let retry = accepted(&s, &["--apply"]);
    assert_eq!(retry["already_recorded"], true);
    assert_eq!(retry["applied"], false);
    assert_eq!(retry["cash_after"], 2255);
    assert_eq!(s.json(&["recover"])["state"], "none");
    let mut conflict = expense();
    conflict["spent"] = json!(255);
    assert!(!submit(&s, &conflict, &["--apply"]).status.success());
    assert_eq!(fs::read(dir.join("batch")).unwrap(), batch);
}

#[test]
fn invalid_cash_requests_and_automatic_decisions_cannot_write() {
    let s = fixture();
    for (field, value) in [
        ("spent", json!(0)),
        ("spent", json!(-1)),
        ("spent", json!(2501)),
        ("spent", json!(1.03)),
        ("currency", json!("BRL")),
        ("date", json!(test_day().succ_opt())),
        ("date", json!(test_day().pred_opt())),
        ("description", json!(" ")),
        ("description", json!("private-secret\nline")),
        ("description", json!("=private-secret()")),
        ("description", json!("Bakery (Cash)")),
        ("apply", json!(true)),
        ("action", json!("post")),
    ] {
        let mut data = expense();
        data[field] = value;
        let output = submit(&s, &data, &["--apply"]);
        assert!(!output.status.success(), "{field}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-secret"));
    }
    for flags in [
        &["--notify"][..],
        &["--decisions", "-"],
        &["--review-month", "2026-03-01"],
    ] {
        assert!(!submit(&s, &expense(), flags).status.success());
    }
    let file = s.0.path().join("cash-as-decision.json");
    fs::write(&file, expense().to_string()).unwrap();
    assert!(
        !s.run(&["execute", "--decisions", file.to_str().unwrap(), "--apply"])
            .status
            .success()
    );
    assert!(!s.0.path().join("batch").exists());
    assert!(
        !submit(&agent_sandbox(), &expense(), &["--apply"])
            .status
            .success()
    );
}

#[test]
fn an_uncertain_cash_write_uses_the_existing_recovery_journal() {
    let s = fixture();
    let dir = s.0.path();
    let script = dir.join("fake-gog");
    write_script(
        &script,
        &fs::read_to_string(&script)
            .unwrap()
            .replace("cat >batch ;;", "cat >batch; exit 1 ;;"),
    );
    assert!(!submit(&s, &expense(), &["--apply"]).status.success());
    assert_eq!(s.json(&["recover"])["state"], "written");
    assert!(!submit(&s, &expense(), &["--apply"]).status.success());
    assert_eq!(s.json(&["recover", "--apply"])["sheet_changes"], 0);
    assert_eq!(accepted(&s, &["--apply"])["already_recorded"], true);
}

#[test]
fn cash_checks_prior_months_and_does_not_spend_a_later_deposit() {
    use chrono::{Datelike, Months, NaiveDate};
    let s = agent_sandbox();
    let dir = s.0.path();
    let now = test_day();
    let opening = now
        .with_day(1)
        .unwrap()
        .checked_sub_months(Months::new(1))
        .unwrap();
    let serial = |d: NaiveDate| (d - NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()).num_days();
    let config = dir.join("finance.toml");
    let prior_config = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!(
            "{prior_config}\n[budget.sheet_cash]\nfrom='{opening}'\nlabel='Cash'\ncurrency='EUR'\n"
        ),
    )
    .unwrap();
    let prior_name = finance::sheets::tab_title(opening);
    let this_name = finance::sheets::tab_title(now);
    let tabs = json!({"sheets":[{"properties":{"title":prior_name,"sheetId":1}},{"properties":{"title":this_name,"sheetId":2}}]});
    fs::write(dir.join("metadata"), tabs.to_string()).unwrap();
    let mut grid: Value = serde_json::from_slice(&fs::read(dir.join("before")).unwrap()).unwrap();
    grid["values"].as_array_mut().unwrap().insert(
        3,
        json!([
            serial(opening),
            "Cash",
            "Receita",
            "Confirmado",
            1,
            "EUR",
            "=A1",
            "=A1"
        ]),
    );
    fs::write(dir.join("old"), grid.to_string()).unwrap();
    grid["values"][3][4] = json!(2);
    fs::write(dir.join("changed"), grid.to_string()).unwrap();
    grid["values"][3] = json!([
        serial(now),
        "Top up (Cash)",
        "Receita",
        "Confirmado",
        5,
        "EUR",
        "=A1",
        "=A1"
    ]);
    fs::write(dir.join("current"), grid.to_string()).unwrap();
    write_script(
        &dir.join("fake-gog"),
        &format!(
            r#"#!/bin/sh
set -eu
cd "${{0%/*}}"
case "$2" in
  metadata) cat metadata ;;
  get) case "$4" in
    *"{prior_name}"*) if test -f edited; then cat changed; else cat old; fi ;;
    *"{this_name}"*) cat current; if test -f race; then touch edited; fi ;;
    *) exit 2 ;;
  esac ;;
  batch-request) touch batch; exit 3 ;;
  *) exit 4 ;;
esac
"#
        ),
    );
    let mut earlier = expense();
    earlier["date"] = json!(opening);
    let out = submit(&s, &earlier, &["--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exceeds cash on hand"));
    assert_eq!(accepted(&s, &[])["cash_after"], 355);
    fs::write(dir.join("race"), "").unwrap();
    let out = submit(&s, &expense(), &["--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("monthly tab changed"));
    assert!(!dir.join("batch").exists());
    assert_eq!(s.json(&["recover"])["state"], "none");
}
