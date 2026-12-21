use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};
use std::sync::LazyLock;

// keep every CLI subprocess near noon on the same UTC date across midnight
static CLOCK: LazyLock<(chrono::NaiveDate, String)> = LazyLock::new(|| {
    use chrono::Timelike;
    let now = chrono::Utc::now();
    (now.date_naive(), format!("UTC{:+}", now.hour() as i32 - 12))
});

fn test_day() -> chrono::NaiveDate {
    CLOCK.0
}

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
        self.invoke(args, true)
    }
    fn plain(&self, args: &[&str]) -> String {
        let o = self.invoke(args, false);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
    fn invoke(&self, args: &[&str], json: bool) -> Output {
        let _spawning = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        Command::new(env!("CARGO_BIN_EXE_finance"))
            .env_clear()
            .env("TZ", &CLOCK.1)
            // the fake gog needs coreutils from the Nix sandbox
            .env("PATH", std::env::var_os("PATH").unwrap())
            .args([
                "--config",
                self.0.path().join("finance.toml").to_str().unwrap(),
            ])
            .args(args)
            .args(json.then_some("--json"))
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
    metadata) echo '{"sheets":[{"properties":{"title":"March 2026","sheetId":2}}]}' ;;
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
    let mut table = json!({"values":[["Date","Description","Type","Status","Amount","Currency","BRL","EUR"],[null,null,null,null,"=B7","BRL"],[null,null,null,null,"=C7","EUR"],[null,null,null,null,null,null,"=A1","=A1"]]});
    fs::write(dir.join("before"), table.to_string()).unwrap();
    let serial = ("2026-03-15".parse::<chrono::NaiveDate>().unwrap()
        - "1899-12-30".parse::<chrono::NaiveDate>().unwrap())
    .num_days();
    table["values"][3] = json!([
        serial,
        "Lunch",
        "Expense",
        "Confirmed",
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
    let s = Sandbox::new();
    fake_sheet(&s);
    let dir = s.0.path();
    let now = test_day();
    let name = finance::sheets::tab_title(now);
    let path = dir.join("fake-gog");
    write_script(
        &path,
        &fs::read_to_string(&path)
            .unwrap()
            .replace("March 2026", &name),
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
        "planning_end='{now}'\n{}\n[budget.card_labels]\ncard='Card bill'\n",
        fs::read_to_string(&config).unwrap()
    );
    fs::write(config, full).unwrap();
    s.json(&["sync"]);
    let report = s.json(&["daily"]);
    assert_eq!(report["forecasts"][0]["balances"][0]["remaining"], 23000);
    assert_eq!(
        report["month"],
        json!({"until":now,"balances":[{"currency":"EUR","current":30000,
            "spendable":23000,"expected_income":0,"expected_expenses":7000}]})
    );
    let text = s.plain(&["daily"]);
    assert!(text.contains("forecasts=") && !text.contains("month="));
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
    let forecast = s.json(&["forecast", "--until", &now.to_string()]);
    assert_eq!(forecast, report["forecasts"][0]["balances"]);
    assert!(forecast[0].get("expected_expenses").is_none());
    assert!(forecast[0].get("expected_income").is_none());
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
        "Expense",
        "Confirmed",
        3.15,
        "EUR",
        "=A1",
        "=A1"
    ]);
    after["values"][4] = json!([
        serial,
        "Card bill",
        "Expense",
        "Estimated",
        70,
        "EUR",
        "=A1",
        "=A1"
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
    use chrono::{Datelike, Months, NaiveDate};
    let s = Sandbox::new();
    fake_sheet(&s);
    let dir = s.0.path();
    let today = test_day();
    let current = today.with_day(1).unwrap();
    let opening = current.checked_sub_months(Months::new(2)).unwrap();
    let last = current.checked_sub_months(Months::new(1)).unwrap();
    let mut tabs = vec![];
    let mut script = String::from(
        "#!/bin/sh\nset -eu\ncd \"${0%/*}\"\ncase \"$2\" in\nmetadata) echo metadata >> calls; cat metadata;;\nget) case \"$4\" in\n",
    );
    let empty: Value = serde_json::from_slice(&fs::read(dir.join("before")).unwrap()).unwrap();
    for (i, d) in [opening, last, current].into_iter().enumerate() {
        let name = finance::sheets::tab_title(d);
        tabs.push(json!({"properties":{"title":name,"sheetId":i+1}}));
        let serial = (d - NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()).num_days();
        let mut table = empty.clone();
        let rows = table["values"].as_array_mut().unwrap();
        if i == 0 {
            rows.push(json!([
                serial,
                "Cash",
                "Income",
                "Confirmed",
                50,
                "EUR",
                "=A1",
                "=A1"
            ]));
            rows.push(json!([
                serial,
                "Retired plan",
                "Expense",
                "Estimated",
                60,
                "EUR",
                "=A1",
                "=A1"
            ]));
        } else if i == 1 {
            rows.push(json!([
                serial,
                "Market (CASH)",
                "Expense",
                "Confirmed",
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
    assert_eq!(fs::read_to_string(dir.join("calls")).unwrap(), "metadata\n");
    assert_eq!(daily["forecasts"][0]["balances"][0]["current"], 13300);
    assert_eq!(daily["month"]["balances"][0]["current"], 13300);
    assert_eq!(daily["applied"], false);
    assert_eq!(
        s.json(&["forecast", "--until", &today.to_string()])[0]["remaining"],
        13300
    );
    assert!(!dir.join("batch").exists());
}

#[cfg(unix)]
fn agent_sandbox() -> Sandbox {
    let s = Sandbox::new();
    fake_sheet(&s);
    let today = test_day();
    let dir = s.0.path();
    let path = dir.join("fake-gog");
    write_script(
        &path,
        &fs::read_to_string(&path)
            .unwrap()
            .replace("March 2026", &finance::sheets::tab_title(today))
            .replace("get) if",r#"get) case "$4" in *E11:F12) echo '{"values":[[0,"BRL"],[304.12,"EUR"]]}'; exit 0;; esac; if"#),
    );
    let data = json!({
        "accounts":[{"id":"private-account","kind":"bank","name":"Example","currency":"EUR","balance":30000}],
        "entries":[{"id":"private-entry","account":"private-account","pending":false,"date":today,"description":"Lunch","amount":-412}],
        "bills":[]
    });
    fs::write(dir.join("example.json"), data.to_string()).unwrap();
    let mut after: Value = serde_json::from_slice(&fs::read(dir.join("after")).unwrap()).unwrap();
    after["values"][3][0] =
        json!((today - "1899-12-30".parse::<chrono::NaiveDate>().unwrap()).num_days());
    fs::write(dir.join("after"), after.to_string()).unwrap();
    let path = dir.join("finance.toml");
    fs::write(
        &path,
        format!("require_agent=true\n{}", fs::read_to_string(&path).unwrap()),
    )
    .unwrap();
    s.json(&["sync"]);
    s
}

#[cfg(unix)]
#[test]
fn agent_must_decide_before_any_write_and_replay_is_safe() {
    let s = agent_sandbox();
    let dir = s.0.path();
    for cmd in ["daily", "reconcile"] {
        assert!(!s.run(&[cmd, "--apply"]).status.success());
    }
    let packet = s.json(&["propose"]);
    assert!(!packet.to_string().contains("private-"));
    let month = &packet["months"][0];
    assert_eq!(month["entries"][0]["amount"], -412);
    assert_eq!(month["suggestions"][0]["description"], "Lunch");
    let path = dir.join("decision.json");
    let args = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let mut decision = json!({"snapshot":packet["snapshot"],"action":"approve","months":[{"month":month["month"],"decisions":[]}]});
    fs::write(&path, decision.to_string()).unwrap();
    assert!(!s.run(&args).status.success());
    decision["months"][0]["decisions"] = json!([{"action":"post","entry":0}]);
    fs::write(&path, decision.to_string()).unwrap();
    let preview = s.json(&args[..3]);
    assert_eq!(preview["added"], 1);
    assert_eq!(preview["month"]["balances"][0]["current"], 30000);
    let text = s.plain(&args[..3]);
    assert!(text.contains("changes=") && !text.contains("month="));
    assert!(!dir.join("batch").exists());
    assert_eq!(s.json(&args)["applied"], true);
    assert!(dir.join("batch").exists());
    assert!(!s.run(&args).status.success());
    let again = s.json(&["propose"]);
    assert_eq!(again["months"][0]["entries"], json!([]));
    decision["snapshot"] = again["snapshot"].clone();
    decision["months"][0]["decisions"] = json!([]);
    fs::write(&path, decision.to_string()).unwrap();
    assert_eq!(s.json(&args)["added"], 0);
}

#[cfg(unix)]
#[test]
fn deferred_and_changed_proposals_cannot_write() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let packet = s.json(&["propose"]);
    let path = dir.join("decision.json");
    let args = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    fs::write(
        &path,
        json!({"snapshot":packet["snapshot"],"action":"defer","question":"Which payment is this?"})
            .to_string(),
    )
    .unwrap();
    let pending = s.json(&args);
    assert_eq!(pending["applied"], false);
    assert_eq!(pending["question"], "Which payment is this?");
    assert_eq!(pending.get("month"), Some(&Value::Null));
    let text = s.plain(&args);
    assert!(text.contains("Which payment is this?") && !text.contains("month="));
    fs::write(&path,json!({"snapshot":packet["snapshot"],"action":"approve","months":[{"month":packet["months"][0]["month"],"decisions":[{"action":"post","entry":0}]}]}).to_string()).unwrap();
    let before = dir.join("before");
    fs::write(
        &before,
        fs::read_to_string(&before).unwrap().replace("=A1", "=B1"),
    )
    .unwrap();
    let out = s.run(&args);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stale"));
    assert!(!dir.join("batch").exists());
}

#[test]
#[cfg(unix)]
fn runner_submits_only_the_final_reply_and_stops_on_reviewer_failure() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let snapshot = s.json(&["propose"])["snapshot"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::write(dir.join("notes"), "Review the combined deposit").unwrap();
    let runner = |flags: &[&str]| {
        let _spawning = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        Command::new(env!("CARGO_BIN_EXE_finance"))
            .args(["agent", "--json"])
            .arg("--context")
            .arg(dir.join("notes"))
            .args(flags)
            .env_clear()
            .env("TZ", &CLOCK.1)
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("CODEX_HOME", dir.join("personal"))
            .env("CREDENTIALS_DIRECTORY", dir.join("private"))
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .env("FINANCE_CONFIG", dir.join("finance.toml"))
            .output()
            .unwrap()
    };
    write_script(
        &dir.join("codex"),
        &format!(
            r#"#!/bin/sh
set -eu
test -z "${{FINANCE_CONFIG:-}}"
test -z "${{CREDENTIALS_DIRECTORY:-}}"
test "$HOME" != "${{0%/*}}"
test "$CODEX_HOME" = "${{0%/*}}/.local/share/finance-codex"
for flag in --ignore-user-config --ignore-rules --ephemeral --json "disable shell_tool" "disable plugins" "disable apps" "disable hooks" "sandbox read-only" "mcp_servers={{}}"; do
    case " $* " in *"$flag "*) ;; *) exit 5;; esac
done
while test "$1" != "--output-last-message"; do shift; done
cat >"${{0%/*}}/model-input"
echo 'model diagnostics' >&2
echo '{{"type":"thread.started"}}'
echo '{{"type":"turn.started"}}'
if test -e "${{0%/*}}/tool"; then echo '{{"type":"item.completed","item":{{"type":"command_execution"}}}}'; fi
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"not JSON"}}}}'
echo '{{"type":"turn.completed"}}'
echo '{{"snapshot":"{snapshot}","action":"defer","question":"Which month?"}}' >"$2"
"#
        ),
    );
    let invalid = runner(&["--notify", "--review-month", "2026-03-01"]);
    assert!(!invalid.status.success());
    assert!(!dir.join("model-input").exists());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--notify"));
    let out = runner(&[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["question"],
        "Which month?"
    );
    let prompt = fs::read_to_string(dir.join("model-input")).unwrap();
    assert!(prompt.contains("Review the combined deposit") && prompt.contains(&snapshot));
    assert!(!prompt.contains("private-entry"));
    assert!(runner(&["--apply"]).status.success());
    fs::write(dir.join("tool"), "").unwrap();
    let out = runner(&["--apply"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("model diagnostics"));
    write_script(
        &dir.join("codex"),
        "#!/bin/sh\necho 'sensitive text' >&2\nexit 8\n",
    );
    let out = runner(&["--apply"]);
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive text"));
    assert!(!dir.join("batch").exists());
    assert!(
        !fs::read_dir(dir)
            .unwrap()
            .any(|e| e.unwrap().file_type().unwrap().is_dir())
    );
}

#[cfg(unix)]
#[test]
fn rejects_untrusted_decision_fields_without_echoing_them() {
    let s = agent_sandbox();
    let packet = s.json(&["propose"]);
    let path = s.0.path().join("decision.json");
    let args = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    for invalid in [
        json!({"action":"post","entry":0,"amount":42}),
        json!({"action":"sensitive-value"}),
        json!({"action":"delete","row":0}),
    ] {
        let choice = json!({"snapshot":packet["snapshot"],"action":"approve","months":[{"month":packet["months"][0]["month"],"decisions":[invalid]}]});
        fs::write(&path, choice.to_string()).unwrap();
        let out = s.run(&args);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive-value"));
    }
    assert!(!s.0.path().join("batch").exists());
}

#[test]
#[cfg(unix)]
fn the_agent_must_account_for_a_balance_gap_before_writing() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let script = dir.join("fake-gog");
    let text = fs::read_to_string(&script).unwrap();
    write_script(&script, &text.replace("304.12", "304.18"));
    let packet = s.json(&["propose"]);
    assert_eq!(packet["difference_before"]["EUR"], 418);
    let path = dir.join("decision.json");
    let args = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let mut choice = json!({"snapshot":packet["snapshot"],"action":"approve","months":[{"month":packet["months"][0]["month"],"decisions":[{"action":"post","entry":0}]}]});
    fs::write(&path, choice.to_string()).unwrap();
    assert!(!s.run(&args).status.success());
    assert!(!dir.join("batch").exists());
    choice["expected_difference"] = json!({"EUR":6});
    fs::write(&path, choice.to_string()).unwrap();
    assert!(!s.run(&args).status.success());
    assert!(!dir.join("batch").exists());
    choice
        .as_object_mut()
        .unwrap()
        .remove("expected_difference");
    let config = dir.join("finance.toml");
    let today = test_day();
    let prior = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{prior}\n[budget.accepted_difference]\n'{today}' = {{ EUR = 6 }}\n"),
    )
    .unwrap();
    fs::write(&path, choice.to_string()).unwrap();
    assert!(!s.run(&args).status.success());
    let fresh = s.json(&["propose"]);
    assert_eq!(fresh["accepted_difference"]["EUR"], 6);
    choice["snapshot"] = fresh["snapshot"].clone();
    fs::write(&path, choice.to_string()).unwrap();
    let applied = s.json(&args);
    assert_eq!(applied["difference_after"]["EUR"], 6);
    assert_eq!(applied["applied"], true);
}

#[test]
#[cfg(unix)]
fn a_configured_tolerance_accepts_a_small_balance_gap_only() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let script = dir.join("fake-gog");
    let text = fs::read_to_string(&script).unwrap();
    write_script(&script, &text.replace("304.12", "304.18"));
    let path = dir.join("decision.json");
    let args = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let config = dir.join("finance.toml");
    let prior = fs::read_to_string(&config).unwrap();
    let approve = |packet: &Value| {
        let choice = json!({"snapshot":packet["snapshot"],"action":"approve","months":[{"month":packet["months"][0]["month"],"decisions":[{"action":"post","entry":0}]}]});
        fs::write(&path, choice.to_string()).unwrap();
    };
    // the gap after posting is 6 cents, one more than the tolerance
    fs::write(&config, format!("{prior}\n[budget.tolerance]\nEUR = 5\n")).unwrap();
    let packet = s.json(&["propose"]);
    assert_eq!(packet["tolerance"]["EUR"], 5);
    approve(&packet);
    assert!(!s.run(&args).status.success());
    assert!(!dir.join("batch").exists());
    // the valid eur entry isolates the unknown currency
    for invalid in ["EUR = -6", "EUR = 6\nUSD = 6"] {
        fs::write(&config, format!("{prior}\n[budget.tolerance]\n{invalid}\n")).unwrap();
        let out = s.run(&["propose"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("budget tolerance"));
    }
    fs::write(&config, format!("{prior}\n[budget.tolerance]\nEUR = 6\n")).unwrap();
    let packet = s.json(&["propose"]);
    approve(&packet);
    let applied = s.json(&args);
    assert_eq!(applied["difference_after"]["EUR"], 6);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["changes"][0]["rows"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn saved_matches_keep_manual_names_and_report_conflicts_without_writes() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let before = dir.join("before");
    let empty = fs::read(&before).unwrap();
    let path = dir.join("decision.json");
    let apply = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let approve = |packet: &Value, decisions: Value| {
        fs::write(
            &path,
            json!({"snapshot":packet["snapshot"],"action":"approve",
            "months":[{"month":packet["months"][0]["month"],"decisions":decisions}]})
            .to_string(),
        )
        .unwrap();
        s.json(&apply)
    };
    let mut sheet: Value = serde_json::from_slice(&fs::read(dir.join("after")).unwrap()).unwrap();
    fs::write(&before, sheet.to_string()).unwrap();
    let saved = approve(
        &s.json(&["propose"]),
        json!([{"action":"match","entries":[0],"row":0}]),
    );
    assert_eq!(saved["applied"], true);
    let stale = s.json(&["propose"]);
    sheet["values"][3][1] = json!("Cafe");
    fs::write(&before, sheet.to_string()).unwrap();
    let fresh = s.json(&["propose"]);
    assert_ne!(stale["snapshot"], fresh["snapshot"]);
    assert_eq!(fresh["months"][0]["entries"], json!([]));
    assert_eq!(fresh["months"][0]["reserved_rows"], json!([0]));
    assert_eq!(fresh["months"][0]["rows"][0]["description"], "Cafe");
    assert_eq!(approve(&fresh, json!([]))["applied"], true);
    let mut other = sheet["values"][3].clone();
    other[1] = json!("Market");
    sheet["values"].as_array_mut().unwrap().push(other);
    for (data, candidates) in [
        (sheet.to_string().into_bytes(), json!([0, 1])),
        (empty, json!([])),
    ] {
        fs::write(&before, data).unwrap();
        let packet = s.json(&["propose"]);
        assert!(!packet.to_string().contains("private-"));
        let month = &packet["months"][0];
        assert_eq!(month["entries"], json!([]));
        let conflict = &month["saved_conflicts"][0];
        assert_eq!(conflict["reason"], "saved_row_conflict");
        assert_eq!(conflict["previous_row"]["description"], "Lunch");
        assert_eq!(conflict["candidate_rows"], candidates);
        assert_eq!(conflict["evidence"][0]["current"]["amount"], -412);
        for report in [s.json(&["daily"]), approve(&packet, json!([]))] {
            assert_eq!(report["review"][0]["reason"], "saved_row_conflict");
            assert_eq!(report["forecasts"], json!([]));
            assert_eq!(report.get("month"), Some(&Value::Null));
            assert_eq!(report["applied"], false);
            assert_eq!(report["added"], 0);
        }
    }
    assert!(!dir.join("batch").exists());
}

#[cfg(unix)]
#[test]
fn card_payments_require_an_explicit_decision_and_survive_a_refresh() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let config = dir.join("finance.toml");
    let prior = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{prior}\n[budget.card_labels]\nprivate-card='Card'\n"),
    )
    .unwrap();
    let fixture = dir.join("example.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    let today = test_day();
    data["accounts"].as_array_mut().unwrap().push(json!({
        "id":"private-card","kind":"card","name":"Example","currency":"EUR","balance":0
    }));
    data["bills"] = json!([{"account":"private-card","due":today,"amount":412,"closed":false}]);
    let refresh = |data: &Value| {
        fs::write(&fixture, data.to_string()).unwrap();
        s.json(&["sync"]);
        let packet = s.json(&["propose"]);
        assert!(!packet.to_string().contains("private-"));
        packet
    };
    let path = dir.join("decision.json");
    let apply = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let prepare = |packet: &Value, choice: Value| {
        fs::write(
            &path,
            json!({"snapshot":packet["snapshot"],"action":"approve",
            "months":[{"month":packet["months"][0]["month"],"decisions":[choice]}]})
            .to_string(),
        )
        .unwrap();
    };
    let open = refresh(&data);
    let pay = json!({"action":"pay_bill","bill":0,"entry":0});
    for choice in [
        json!({"action":"post","entry":0,"description":"Card"}),
        pay.clone(),
    ] {
        prepare(&open, choice);
        assert!(!s.run(&apply).status.success());
        assert!(!dir.join("batch").exists());
    }
    data["bills"][0]["closed"] = json!(true);
    let closed = refresh(&data);
    prepare(&closed, pay);
    let after = dir.join("after");
    fs::write(
        &after,
        fs::read_to_string(&after).unwrap().replace("Lunch", "Card"),
    )
    .unwrap();
    let report = s.json(&apply);
    assert_eq!(report["applied"], true);
    assert_eq!(report["added"], 1);
    assert_eq!(report["difference_after"]["EUR"], 0);
    let again = refresh(&data);
    assert_eq!(again["months"][0]["entries"], json!([]));
    assert_eq!(again["months"][0]["bills"][0]["paid"], true);
    assert_eq!(
        s.json(&["daily"])["forecasts"][0]["balances"][0]["closing"],
        30000
    );
    data["bills"][0]["amount"] = json!(413);
    let changed = refresh(&data);
    assert_eq!(
        changed["months"][0]["saved_conflicts"][0]["reason"],
        "saved_payment_conflict"
    );
    assert_eq!(s.json(&["daily"])["forecasts"], json!([]));
}

#[cfg(unix)]
#[test]
fn only_an_operator_can_reopen_a_current_conflict_for_a_fresh_match() {
    let s = agent_sandbox();
    let dir = s.0.path();
    let before = dir.join("before");
    let path = dir.join("decision.json");
    let apply = ["execute", "--decisions", path.to_str().unwrap(), "--apply"];
    let prepare = |packet: &Value, choice: Value| {
        fs::write(
            &path,
            json!({"snapshot":packet["snapshot"],"action":"approve",
            "months":[{"month":packet["months"][0]["month"],"decisions":[choice]}]})
            .to_string(),
        )
        .unwrap();
    };
    fs::copy(dir.join("after"), &before).unwrap();
    let initial = s.json(&["propose"]);
    let link = json!({"action":"match","entries":[0],"row":0});
    prepare(&initial, link.clone());
    assert_eq!(s.json(&apply)["applied"], true);
    let fixture = dir.join("example.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    data["entries"][0]["amount"] = json!(-413);
    data["accounts"][0]["balance"] = json!(29999);
    fs::write(&fixture, data.to_string()).unwrap();
    s.json(&["sync"]);
    let mut sheet: Value = serde_json::from_slice(&fs::read(&before).unwrap()).unwrap();
    sheet["values"][3][4] = json!(4.13);
    fs::write(&before, sheet.to_string()).unwrap();
    let conflict = s.json(&["propose"]);
    let month = &conflict["months"][0];
    assert_eq!(
        month["saved_conflicts"][0]["reason"],
        "saved_source_conflict"
    );
    let mut reopen = [
        "reopen-match",
        "--month",
        month["month"].as_str().unwrap(),
        "--conflict",
        "0",
        "--snapshot",
        initial["snapshot"].as_str().unwrap(),
        "--apply",
    ];
    assert!(!s.run(&reopen).status.success());
    reopen[6] = conflict["snapshot"].as_str().unwrap();
    assert_eq!(s.json(&reopen[..7])["applied"], false);
    assert_eq!(s.json(&["propose"]), conflict);
    assert_eq!(s.json(&reopen)["applied"], true);
    assert!(!s.run(&reopen).status.success());
    let fresh = s.json(&["propose"]);
    assert_eq!(fresh["months"][0]["saved_conflicts"], json!([]));
    assert_eq!(fresh["months"][0]["entries"][0]["previously_applied"], true);
    prepare(&fresh, json!({"action":"post","entry":0}));
    assert!(!s.run(&apply).status.success());
    prepare(&fresh, link);
    assert_eq!(s.json(&apply)["applied"], true);
    assert_eq!(s.json(&["propose"])["months"][0]["entries"], json!([]));
    assert!(!dir.join("batch").exists());
}

#[cfg(unix)]
#[path = "cli/review.rs"]
mod review;

#[test]
fn review_reads_only_the_saved_report_next_to_the_configured_database() {
    let s = Sandbox::new();
    let dir = s.0.path();
    let report = dir.join("latest.json");
    assert!(!s.run(&["review"]).status.success());
    fs::write(&report, "private-invalid-data").unwrap();
    let out = s.run(&["review"]);
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private-invalid-data"));
    let saved = json!({"date":"2026-03-16","summary":"Needs review","question":"Which month?",
        "review":[{"reason":"agent_deferred"}],"applied":false,"changes":["private-row"]});
    fs::write(&report, saved.to_string()).unwrap();
    assert_eq!(s.json(&["review"]), saved);
    assert_eq!(
        s.plain(&["review"]),
        "2026-03-16\nNeeds review\nWhich month?\n"
    );
    assert!(!dir.join("book.db").exists());
    assert!(!dir.join("book.db.lock").exists());
}

#[cfg(unix)]
#[path = "cli/cash.rs"]
mod cash;
