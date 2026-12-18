use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

/// Writers of fake executables exclude every spawn. On Linux a child forked by
/// another thread can briefly inherit the open write handle, and executing the
/// script then fails with ETXTBSY ("Text file busy").
static SCRIPTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(unix)]
fn write_script(path: &std::path::Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    let _writing = SCRIPTS.write().unwrap_or_else(|e| e.into_inner());
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Sandbox(tempfile::TempDir);
impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("finance.toml"),
            "database='book.db'\nfixture_file='example.json'\n",
        )
        .unwrap();
        fs::write(dir.path().join("example.json"),json!({
            "accounts":[{"id":"demo","name":"Example","currency":"EUR","balance":30000,"kind":"bank"}],
            "entries":[{"id":"post","account":"demo","amount":-412,"description":"Lunch","date":"2026-03-15","pending":false,"bill_month":null}],
            "bills":[]
        }).to_string()).unwrap();
        Self(dir)
    }
    fn run(&self, args: &[&str]) -> Output {
        let _spawning = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        Command::new(env!("CARGO_BIN_EXE_finance"))
            .env_clear()
            // the fake gog needs coreutils from the Nix sandbox
            .env("PATH", std::env::var_os("PATH").unwrap())
            .args([
                "--config",
                self.0.path().join("finance.toml").to_str().unwrap(),
            ])
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        let o = self.run(args);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }
}
#[test]
fn sync_and_query_from_another_directory() {
    let s = Sandbox::new();
    for _ in 0..2 {
        assert_eq!(s.json(&["sync", "--since", "2026-03-01"])["entries"], 1);
    }
    assert!(s.0.path().join("book.db").exists());
    assert_eq!(s.json(&["balances"])[0]["balance"], 30000);
    assert_eq!(
        s.json(&["transactions", "--since", "2026-03-01"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        s.json(&["transactions", "--since", "2026-03-16"]),
        json!([])
    );
    assert_eq!(s.json(&["bills", "--open"]), json!([]));
    assert_eq!(s.json(&["status"])["ready"], true);
    assert_eq!(s.json(&["connections"])[0]["source"], "fixture");
    let future = s.run(&["sync", "--since", "9999-12-31"]);
    assert!(!future.status.success());
    assert!(String::from_utf8_lossy(&future.stderr).contains("in the future"));
    assert_eq!(s.json(&["status"])["ready"], true);
}
#[test]
fn failed_refresh_keeps_data_but_blocks_writes() {
    let s = Sandbox::new();
    s.json(&["sync", "--since", "2026-03-01"]);
    fs::write(s.0.path().join("example.json"), "sensitive-fixture-text").unwrap();
    let o = s.run(&["sync"]);
    assert!(!o.status.success());
    assert!(!String::from_utf8_lossy(&o.stderr).contains("sensitive-fixture-text"));
    assert_eq!(s.json(&["status"])["ready"], false);
    assert_eq!(s.json(&["balances"])[0]["balance"], 30000);
    assert!(!s.run(&["reconcile", "--apply"]).status.success());
}

#[cfg(unix)]
fn fake_sheet(s: &Sandbox) {
    let dir = s.0.path();
    let script = dir.join("fake-gog");
    write_script(
        &script,
        r#"#!/bin/sh
set -eu
cd "${0%/*}"
case "$2" in
    metadata) echo '{"sheets":[{"properties":{"title":"Março 2026","sheetId":2}}]}' ;;
    get) if test -e batch; then cat after; else cat before; fi ;;
    batch-request) cat >batch ;;
    *) exit 2 ;;
esac
"#,
    );
    fs::write(
        dir.join("url"),
        "https://docs.google.com/spreadsheets/d/example/edit",
    )
    .unwrap();
    let mut table = json!({"values":[["Data","Descrição","Tipo","Situação","Valor","Moeda","BRL","EUR"],[null,null,null,null,"=B7","BRL"],[null,null,null,null,"=C7","EUR"],[null,null,null,null,null,null,"=A1","=A1"]]});
    fs::write(dir.join("before"), table.to_string()).unwrap();
    let serial = ("2026-03-15".parse::<chrono::NaiveDate>().unwrap()
        - "1899-12-30".parse::<chrono::NaiveDate>().unwrap())
    .num_days();
    table["values"][3] = json!([
        serial,
        "Lunch",
        "Despesa",
        "Confirmado",
        4.12,
        "EUR",
        "=A1",
        "=A1"
    ]);
    fs::write(dir.join("after"), table.to_string()).unwrap();
    fs::write(dir.join("finance.toml"),format!("database='book.db'\nfixture_file='example.json'\n[sheets]\naccount='test@example.org'\nurl_file='url'\ngog='{}'\n",script.display())).unwrap();
}
#[cfg(unix)]
#[test]
fn preview_then_apply_then_replay() {
    let s = Sandbox::new();
    fake_sheet(&s);
    s.json(&["sync", "--since", "2026-03-01"]);
    let mut cmd = vec!["reconcile", "--month", "2026-03-01", "--dry-run"];
    assert_eq!(s.json(&cmd)["added"], 1);
    assert!(!s.0.path().join("batch").exists());
    cmd[3] = "--apply";
    assert_eq!(s.json(&cmd)["applied"], true);
    let request: Value =
        serde_json::from_slice(&fs::read(s.0.path().join("batch")).unwrap()).unwrap();
    assert_eq!(request[0]["updateCells"]["start"]["rowIndex"], 12);
    assert_eq!(s.json(&cmd)["edits"], 0);
}

#[test]
fn provider_secrets_are_redacted_and_mixed_fixture_is_rejected() {
    let s = Sandbox::new();
    let path = s.0.path().join("finance.toml");
    let source =
        "[enable]\napp_id='private-id'\nsessions=['private-session']\nkey_file='missing.pem'";
    fs::write(&path, format!("database='book.db'\n{source}")).unwrap();
    let result = s.run(&["sync"]);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("Enable Banking") && !error.contains("private-"),
        "{error}"
    );
    fs::write(
        &path,
        format!("database='book.db'\nfixture_file='example.json'\n{source}"),
    )
    .unwrap();
    assert!(!s.run(&["sync"]).status.success());
}

#[test]
#[cfg(unix)]
fn estimates_are_previewed_and_duplicates_are_skipped() {
    let s = Sandbox::new();
    fake_sheet(&s);
    let args = [
        "estimate",
        "--date",
        "2026-03-15",
        "--amount=-412",
        "--currency",
        "EUR",
        "--description",
        "Lunch",
    ];
    assert_eq!(s.json(&args)["edits"], 1);
    assert!(!s.0.path().join("batch").exists());
    let mut args2 = args.to_vec();
    args2.extend(["--apply"]);
    assert!(
        !s.run(&args2).status.success(),
        "a confirmed response must not verify as an estimate"
    );
}
#[test]
fn no_unattended_authorization_or_delivery_on_empty_settings() {
    let s = Sandbox::new();
    let out = s.run(&[
        "authorize",
        "--bank",
        "Test",
        "--country",
        "FR",
        "--redirect",
        "http://localhost:7000",
        "--output",
        "temp",
    ]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing [enable]"));
    let out = s.run(&["daily", "--notify"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing Telegram"));
}

#[cfg(unix)]
#[test]
fn daily_uses_the_same_ledger_as_forecast_and_leaves_preview_unchanged() {
    use chrono::{Datelike, Local};
    let s = Sandbox::new();
    fake_sheet(&s);
    let dir = s.0.path();
    let now = Local::now().date_naive();
    let name = [
        "Janeiro",
        "Fevereiro",
        "Março",
        "Abril",
        "Maio",
        "Junho",
        "Julho",
        "Agosto",
        "Setembro",
        "Outubro",
        "Novembro",
        "Dezembro",
    ][now.month0() as usize];
    let path = dir.join("fake-gog");
    write_script(
        &path,
        &fs::read_to_string(&path)
            .unwrap()
            .replace("Março 2026", &format!("{name} {}", now.year())),
    );
    let mut before: Value = serde_json::from_slice(&fs::read(dir.join("before")).unwrap()).unwrap();
    before["values"]
        .as_array_mut()
        .unwrap()
        .push(json!([null, null, null, null, null, null, "=A1", "=A1"]));
    fs::write(dir.join("before"), before.to_string()).unwrap();
    let data = json!({"accounts":[{"id":"demo","kind":"bank","name":"N26","balance":30000,"currency":"EUR","expected_balance":true},{"id":"card","kind":"card","name":"example","balance":75000,"currency":"EUR"}],"entries":[{"id":"provisional:sample","account":"demo","pending":false,"date":now,"description":"Book","amount":-315}],"bills":[{"account":"card","due":now,"closed":false,"amount":7000}]});
    fs::write(dir.join("example.json"), data.to_string()).unwrap();
    let config = dir.join("finance.toml");
    let full = format!(
        "{}\n[budget.card_labels]\ncard='Fatura'\n",
        fs::read_to_string(&config).unwrap()
    );
    fs::write(config, full).unwrap();
    s.json(&["sync"]);
    let report = s.json(&["daily"]);
    assert_eq!(report["forecasts"][0]["balances"][0]["remaining"], 23000);
    assert_eq!(report["provisional"], 1);
    assert!(
        report["summary"]
            .as_str()
            .unwrap()
            .contains("without a bank reference (1)")
    );
    assert!(
        report["summary"]
            .as_str()
            .unwrap()
            .contains("N26 expected balance")
    );
    assert_eq!(
        s.json(&["forecast", "--until", &now.to_string()])[0]["remaining"],
        23000
    );
    assert!(!dir.join("batch").exists());

    // a failed delivery still prints the completed report, with a distinct status
    fs::write(
        dir.join("telegram.json"),
        r#"{"bot_token":"not-a-token","chat_id":"1"}"#,
    )
    .unwrap();
    let config = dir.join("finance.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("telegram_file='telegram.json'\n{text}")).unwrap();
    let o = s.run(&["daily", "--notify"]);
    assert_eq!(o.status.code(), Some(3));
    let printed: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(printed["summary"].as_str().unwrap().starts_with("Finance "));
    assert_eq!(printed["applied"], false);
    assert!(String::from_utf8_lossy(&o.stderr).contains("Telegram"));

    // a delivery failure after the batch must leave a record of the write
    let serial = (now - "1899-12-30".parse::<chrono::NaiveDate>().unwrap()).num_days();
    let mut after = before;
    after["values"][3] = json!([
        serial,
        "Book",
        "Despesa",
        "Confirmado",
        3.15,
        "EUR",
        "=A1",
        "=A1"
    ]);
    after["values"][4] = json!([
        serial, "Fatura", "Despesa", "Estimado", 70, "EUR", "=A1", "=A1"
    ]);
    fs::write(dir.join("after"), after.to_string()).unwrap();
    let o = s.run(&["daily", "--apply", "--notify"]);
    assert_eq!(
        o.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let printed: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(printed["applied"], true);
    assert_eq!(printed["added"], 2);
    assert!(dir.join("batch").exists());
    assert_eq!(s.json(&["daily"])["added"], 0);
}

#[test]
fn sync_declines_to_overlap_a_ledger_job() {
    let s = Sandbox::new();
    let lock = fs::File::create(s.0.path().join("book.db.lock")).unwrap();
    lock.try_lock().unwrap();
    let o = s.run(&["sync"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("already running"));
}

#[cfg(unix)]
#[test]
fn daily_and_forecast_read_prior_cash_without_reconciling_closed_months() {
    use chrono::{Datelike, Local, Months, NaiveDate};
    let s = Sandbox::new();
    fake_sheet(&s);
    let dir = s.0.path();
    let today = Local::now().date_naive();
    let current = today.with_day(1).unwrap();
    let opening = current.checked_sub_months(Months::new(2)).unwrap();
    let last = current.checked_sub_months(Months::new(1)).unwrap();
    let months = [
        "Janeiro",
        "Fevereiro",
        "Março",
        "Abril",
        "Maio",
        "Junho",
        "Julho",
        "Agosto",
        "Setembro",
        "Outubro",
        "Novembro",
        "Dezembro",
    ];
    let mut tabs = vec![];
    let mut script = String::from(
        "#!/bin/sh\nset -eu\ncd \"${0%/*}\"\ncase \"$2\" in\nmetadata) cat metadata;;\nget) case \"$4\" in\n",
    );
    let empty: Value = serde_json::from_slice(&fs::read(dir.join("before")).unwrap()).unwrap();
    for (i, d) in [opening, last, current].into_iter().enumerate() {
        let name = format!("{} {}", months[d.month0() as usize], d.year());
        tabs.push(json!({"properties":{"title":name,"sheetId":i+1}}));
        let serial = (d - NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()).num_days();
        let mut table = empty.clone();
        let rows = table["values"].as_array_mut().unwrap();
        if i == 0 {
            rows.push(json!([
                serial,
                "Cash",
                "Receita",
                "Confirmado",
                50,
                "EUR",
                "=A1",
                "=A1"
            ]));
            rows.push(json!([
                serial,
                "Retired plan",
                "Despesa",
                "Estimado",
                60,
                "EUR",
                "=A1",
                "=A1"
            ]));
        } else if i == 1 {
            rows.push(json!([
                serial,
                "Market (CASH)",
                "Despesa",
                "Confirmado",
                17,
                "EUR",
                "=A1",
                "=A1"
            ]));
        }
        fs::write(dir.join(i.to_string()), table.to_string()).unwrap();
        script.push_str(&format!("*\"{name}\"*) cat {i};;\n"));
    }
    script.push_str("*) exit 2;; esac;;\n*) exit 3;; esac\n");
    write_script(&dir.join("fake-gog"), &script);
    fs::write(dir.join("metadata"), json!({"sheets":tabs}).to_string()).unwrap();
    fs::write(dir.join("example.json"),json!({"accounts":[{"id":"demo","kind":"bank","name":"Example","balance":10000,"currency":"EUR"}],"entries":[],"bills":[]}).to_string()).unwrap();
    let config = dir.join("finance.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        format!("{text}\n[budget.sheet_cash]\nfrom='{opening}'\nlabel='Cash'\ncurrency='EUR'\n"),
    )
    .unwrap();
    s.json(&["sync"]);
    let daily = s.json(&["daily"]);
    assert_eq!(daily["forecasts"][0]["balances"][0]["current"], 13300);
    assert_eq!(daily["applied"], false);
    assert_eq!(
        s.json(&["forecast", "--until", &today.to_string()])[0]["remaining"],
        13300
    );
    assert!(!dir.join("batch").exists());
}
