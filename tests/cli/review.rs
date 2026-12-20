//! Exercise the public commands with a private SQLite database and fake Sheets.
use super::*;

struct Ledger(Sandbox, chrono::NaiveDate);

impl Ledger {
    fn new() -> Self {
        Self(agent_sandbox(), test_day())
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.0.0.path().join(name)
    }

    fn edit(&self, name: &str, change: impl FnOnce(&mut Value)) {
        let path = self.file(name);
        let mut data = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        change(&mut data);
        fs::write(path, data.to_string()).unwrap();
    }

    fn script(&self, old: &str, new: &str) {
        let path = self.file("fake-gog");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(old));
        write_script(&path, &text.replace(old, new));
    }

    fn config(&self, text: &str) {
        let path = self.file("finance.toml");
        let settings = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{settings}\n{text}\n")).unwrap();
    }

    fn extra_month(&self, date: chrono::NaiveDate) {
        let current = finance::sheets::tab_title(self.1);
        let title = finance::sheets::tab_title(date);
        fs::copy(self.file("before"), self.file("extra")).unwrap();
        self.script(&format!(r#""title":"{current}","sheetId":2"#),
            &format!(r#""title":"{current}","sheetId":2}}}},{{"properties":{{"title":"{title}","sheetId":3"#));
        self.script(
            "esac; if test -e batch;",
            &format!(
                r#"esac; case "$4" in *"{title}"*) cat extra; exit 0;; esac; if test -e batch;"#
            ),
        );
    }

    fn row(&self, description: &str, amount: f64, status: &str) -> Value {
        let serial = (self.1 - "1899-12-30".parse::<chrono::NaiveDate>().unwrap()).num_days();
        let kind = if amount < 0.0 { "Expense" } else { "Income" };
        json!([
            serial,
            description,
            kind,
            status,
            amount.abs(),
            "EUR",
            "=A1",
            "=A1"
        ])
    }

    fn rows(&self, name: &str, rows: Vec<Value>) {
        self.edit(name, |sheet| {
            let grid = sheet["values"].as_array_mut().unwrap();
            grid.truncate(3);
            grid.extend(rows);
        });
    }

    fn submit(&self, choices: Value, apply: bool) -> Output {
        let proposal = self.0.json(&["propose"]);
        let choice = json!({"snapshot":proposal["snapshot"],"action":"approve",
            "months":[{"month":proposal["months"][0]["month"],"decisions":choices}]});
        let path = self.file("decision.json");
        fs::write(&path, choice.to_string()).unwrap();
        let mut args = vec!["execute", "--decisions", path.to_str().unwrap()];
        if apply {
            args.push("--apply");
        }
        self.0.run(&args)
    }

    fn apply(&self, choices: Value) -> Value {
        let out = self.submit(choices, true);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["applied"], true, "{report}");
        report
    }
}

#[test]
fn provisional_member_survives_replay_but_requires_fresh_review() {
    let l = Ledger::new();
    l.script("304.12", "292.63");
    l.edit("example.json", |data| {
        let first = &mut data["entries"][0];
        first["amount"] = json!(320);
        let mut second = first.clone();
        second["id"] = json!("provisional:test");
        second["amount"] = json!(417);
        data["entries"].as_array_mut().unwrap().push(second);
    });
    l.0.json(&["sync"]);
    l.rows("before", vec![l.row("Joint deposit", 7.37, "Confirmed")]);
    let choice = json!([{"action":"match","entries":[0,1],"row":0}]);
    for _ in 0..2 {
        let result = l.apply(choice.clone());
        assert_eq!(result["provisional"], 1);
        assert!(!l.file("batch").exists());
        let next = l.0.json(&["propose"]);
        assert_eq!(next["months"][0]["entries"].as_array().unwrap().len(), 2);
        assert_eq!(next["months"][0]["warnings"], json!([]));
        assert!(
            next["months"][0]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["previously_applied"] == true)
        );
        assert!(
            !l.submit(
                json!([{"action":"post","entry":0},{"action":"post","entry":1}]),
                true
            )
            .status
            .success()
        );
    }
}

#[test]
fn selecting_two_estimates_preserves_their_identities() {
    let l = Ledger::new();
    l.script("304.12", "310.50");
    l.edit("example.json", |data| {
        let first = &mut data["entries"][0];
        first["amount"] = json!(-400);
        let mut second = first.clone();
        second["id"] = json!("second");
        second["amount"] = json!(-650);
        data["entries"].as_array_mut().unwrap().push(second);
    });
    l.0.json(&["sync"]);
    for (name, status) in [("before", "Estimated"), ("after", "Confirmed")] {
        l.rows(
            name,
            vec![l.row("Lunch", -6.5, status), l.row("Lunch", -4.0, status)],
        );
    }
    let result = l.apply(
        json!([{"action":"confirm","entry":0,"row":1},{"action":"confirm","entry":1,"row":0}]),
    );
    assert_eq!(result["updated"], 2);
    assert_eq!(l.0.json(&["propose"])["months"][0]["entries"], json!([]));
}

#[test]
fn match_only_keeps_manual_order_including_duplicates() {
    let l = Ledger::new();
    use chrono::Datelike;
    let mut early = l.row("Coffee", -1.0, "Estimated");
    let mut later = early.clone();
    let start = early[0].as_i64().unwrap() - i64::from(l.1.day0());
    early[0] = json!(start);
    later[0] = json!(start + 1);
    l.rows(
        "before",
        vec![
            later,
            early.clone(),
            early,
            l.row("Lunch", -4.12, "Confirmed"),
        ],
    );
    let result = l.apply(json!([{"action":"match","entries":[0],"row":3}]));
    assert_eq!(result["updated"], 0);
    assert!(!l.file("batch").exists());
    assert_eq!(
        l.0.json(&["propose"])["months"][0]["reserved_rows"],
        json!([3])
    );
}

#[test]
fn recalculation_after_snapshot_check_prevents_a_sheet_write() {
    let l = Ledger::new();
    l.script(
        "*E11:F12) echo",
        r#"*E11:F12)
        if test -e second; then echo '{"values":[[0,"BRL"],[305.12,"EUR"]]}'; exit 0; fi
        if test -e first; then touch second; else touch first; fi
        echo"#,
    );
    let out = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("carry-in"));
    assert!(!l.file("batch").exists());
    assert_eq!(
        l.0.json(&["propose"])["months"][0]["entries"][0]["amount"],
        -412
    );
}

#[test]
fn recalculation_while_staging_does_not_send_or_leave_an_intent() {
    let l = Ledger::new();
    l.script(
        "*E11:F12) echo",
        r#"*E11:F12)
        echo call >>reads
        if test "$(wc -l <reads)" -ge 4; then echo '{"values":[[0,"BRL"],[305.12,"EUR"]]}'; exit 0; fi
        echo"#,
    );
    let result = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!result.status.success());
    assert!(!l.file("batch").exists());
    assert_eq!(l.0.json(&["recover"])["state"], "none");
}

#[test]
fn recovery_reports_changes_to_a_calculated_balance_before_completion() {
    let l = Ledger::new();
    l.script(
        "*E11:F12) echo",
        r#"*E11:F12)
        if test -e batch; then echo '{"values":[[0,"BRL"],[305.12,"EUR"]]}'; exit 0; fi
        echo"#,
    );
    let result = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!result.status.success());
    assert_eq!(l.0.json(&["recover"])["opening_changed"], true);
    assert!(!l.0.run(&["recover", "--apply"]).status.success());
    l.script("305.12", "304.12");
    assert_eq!(l.0.json(&["recover", "--apply"])["state"], "written");
}

#[test]
fn carry_in_uses_decimal_cents() {
    let l = Ledger::new();
    l.script("304.12", "1073741824.09");
    let proposal = l.0.json(&["propose"]);
    assert_eq!(
        proposal["difference_before"]["EUR"],
        107374182409_i64 - 30000
    );
}

#[test]
fn omitted_bookings_survive_in_history_but_cannot_validate_a_saved_payment() {
    let l = Ledger::new();
    l.config("[budget.card_labels]\ncard='Card'");
    l.edit("example.json", |data| {
        data["accounts"].as_array_mut().unwrap().push(json!({
            "id":"card","kind":"card","name":"Example","currency":"EUR","balance":0
        }));
        data["bills"] = json!([{"account":"card","due":l.1,"amount":412,"closed":true}]);
    });
    l.0.json(&["sync"]);
    l.rows("after", vec![l.row("Card", -4.12, "Confirmed")]);
    l.script("cat >batch", "cat >batch; exit 9");
    let result = l.submit(json!([{"action":"pay_bill","entry":0,"bill":0}]), true);
    assert!(!result.status.success());
    assert_eq!(l.0.json(&["recover", "--apply"])["state"], "written");
    let approved = l.0.json(&["propose"]);
    assert_eq!(approved["months"][0]["bills"][0]["paid"], true);
    let original = fs::read(l.file("example.json")).unwrap();
    l.edit("example.json", |v| v["entries"] = json!([]));
    l.0.json(&["sync"]);
    assert_eq!(l.0.json(&["transactions"]).as_array().unwrap().len(), 1);
    let omitted = l.0.json(&["propose"]);
    assert_ne!(approved["snapshot"], omitted["snapshot"]);
    let month = &omitted["months"][0];
    assert_eq!(month["bills"][0]["paid"], false);
    assert_eq!(
        month["saved_conflicts"][0]["reason"],
        "saved_source_conflict"
    );
    assert_eq!(
        month["saved_conflicts"][0]["evidence"][0]["current"],
        Value::Null
    );
    assert_eq!(l.0.json(&["daily"])["forecasts"], json!([]));
    fs::write(l.file("example.json"), original).unwrap();
    l.0.json(&["sync"]);
    assert_eq!(l.0.json(&["propose"]), approved);
}

#[test]
fn recovery_rejects_displaced_rows_and_preserves_a_failed_local_commit() {
    let l = Ledger::new();
    let blank = json!([null, null, null, null, null, null, "=A1", "=A1"]);
    for file in ["before", "after"] {
        l.edit(file, |v| {
            v["values"].as_array_mut().unwrap().push(blank.clone())
        });
    }
    let db = rusqlite::Connection::open(l.file("book.db")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_link BEFORE INSERT ON agent_link BEGIN SELECT RAISE(ABORT,'aborted'); END;").unwrap();
    let result = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!result.status.success());
    assert_eq!(l.0.json(&["recover"])["state"], "written");
    assert_eq!(
        db.query_row("SELECT count(*) FROM applied", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER reject_link").unwrap();
    let swap = |data: &mut Value| data["values"].as_array_mut().unwrap().swap(3, 4);
    l.edit("after", swap);
    assert_eq!(l.0.json(&["recover"])["state"], "diverged");
    assert!(!l.0.run(&["recover", "--apply"]).status.success());
    l.edit("after", swap);
    assert_eq!(l.0.json(&["recover", "--apply"])["state"], "written");
    assert_eq!(
        l.0.json(&["propose"])["months"][0]["reserved_rows"],
        json!([0])
    );
}

#[test]
fn a_displaced_post_cannot_be_recorded_as_verified() {
    let l = Ledger::new();
    let blank = json!([null, null, null, null, null, null, "=A1", "=A1"]);
    l.edit("before", |v| {
        v["values"].as_array_mut().unwrap().push(blank.clone())
    });
    l.edit("after", |v| {
        v["values"].as_array_mut().unwrap().insert(3, blank)
    });
    let result = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!result.status.success());
    assert_eq!(l.0.json(&["recover"])["state"], "diverged");
}

#[test]
fn unresolved_batch_is_recovered_without_another_sheet_write() {
    let l = Ledger::new();
    l.script("cat >batch", "echo sent >>requests; cat >batch; exit 9");
    let out = l.submit(json!([{"action":"post","entry":0}]), true);
    assert!(!out.status.success());
    assert!(l.file("batch").exists());
    assert!(!l.0.run(&["propose"]).status.success());
    let preview = l.0.json(&["recover"]);
    assert_eq!(preview["state"], "written");
    assert_eq!(preview["applied"], false);
    assert_eq!(l.0.json(&["recover", "--apply"])["applied"], true);
    let p = l.0.json(&["propose"]);
    assert_eq!(p["months"][0]["entries"], json!([]));
    assert_eq!(p["months"][0]["reserved_rows"], json!([0]));
    assert_eq!(l.0.json(&["recover"])["state"], "none");
    assert_eq!(fs::read_to_string(l.file("requests")).unwrap(), "sent\n");
}

#[test]
fn historical_conflicts_can_be_reopened_with_a_month_snapshot() {
    use chrono::{Datelike, Months};
    let l = Ledger::new();
    let month =
        l.1.with_day(1)
            .unwrap()
            .checked_sub_months(Months::new(2))
            .unwrap();
    let title = finance::sheets::tab_title(month);
    let this_month = finance::sheets::tab_title(l.1);
    l.script(&format!(r#""title":"{this_month}","sheetId":2"#),
        &format!(r#""title":"{this_month}","sheetId":2}}}},{{"properties":{{"title":"{title}","sheetId":3"#));
    let entry = json!({"id":"old","account":"private-account","pending":false,"date":month,"amount":-412,"description":"Lunch"});
    let link = json!({"entries":[entry],"row":{"date":month,"amount":-412,"currency":"EUR","estimated":false,"description":"Cafe"}});
    rusqlite::Connection::open(l.file("book.db"))
        .unwrap()
        .execute(
            "INSERT INTO agent_link(body) VALUES (?1)",
            [link.to_string()],
        )
        .unwrap();
    let date = month.to_string();
    let report = l.0.json(&["reconcile", "--dry-run", "--month", &date]);
    assert_eq!(report["review"][0]["reason"], "saved_source_conflict");
    let inspect = l.0.json(&["propose", "--month", &date]);
    assert_eq!(inspect["inspection_only"], true);
    assert!(!inspect.to_string().contains("private-"));
    assert_eq!(
        inspect["months"][0]["saved_conflicts"][0]["reason"],
        "saved_source_conflict"
    );
    let reopen = [
        "reopen-match",
        "--month",
        &date,
        "--conflict",
        "0",
        "--snapshot",
        inspect["snapshot"].as_str().unwrap(),
        "--apply",
    ];
    l.script(
        "*E11:F12) echo",
        r#"*E11:F12)
        if test -e opening; then echo '{"values":[[0,"BRL"],[305.12,"EUR"]]}'; exit 0; fi
        touch opening
        echo"#,
    );
    assert!(!l.0.run(&reopen).status.success());
    l.script("305.12", "304.12");
    assert_eq!(l.0.json(&reopen)["applied"], true);
    assert!(!l.0.run(&reopen).status.success());
    assert!(!l.file("batch").exists());
}

#[test]
fn waiting_for_decisions_does_not_lock_out_imports() {
    use std::io::Write;
    use std::process::Stdio;
    let l = Ledger::new();
    let mut child = {
        let _spawning = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        Command::new(env!("CARGO_BIN_EXE_finance"))
            .env("TZ", &CLOCK.1)
            .args([
                "--config",
                l.file("finance.toml").to_str().unwrap(),
                "execute",
                "--decisions",
                "-",
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    // exceed pipe capacity so the reader has started, but leave stdin open
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&vec![b' '; 768 * 1024])
        .unwrap();
    let result = l.0.run(&["sync"]);
    drop(child.stdin.take());
    assert!(!child.wait().unwrap().success());
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn wrong_or_unchanged_sheet_after_failure_does_not_assign_a_link() {
    let l = Ledger::new();
    l.script("cat >batch", "cat >batch; exit 9");
    let original = fs::read(l.file("before")).unwrap();
    assert!(
        !l.submit(json!([{"action":"post","entry":0}]), true)
            .status
            .success()
    );
    l.edit("after", |v| v["values"][3][7] = json!("=B1"));
    assert_eq!(l.0.json(&["recover"])["state"], "diverged");
    assert!(!l.0.run(&["recover", "--apply"]).status.success());
    fs::write(l.file("after"), original).unwrap();
    l.script("304.12", r##""#REF!""##);
    let unchanged = l.0.json(&["recover"]);
    assert_eq!(unchanged["state"], "unchanged");
    assert_eq!(unchanged["opening_changed"], Value::Null);
    assert!(!l.0.run(&["recover", "--apply"]).status.success());
    assert_eq!(
        l.0.json(&["recover", "--apply", "--confirm-finished"])["state"],
        "unchanged"
    );
    l.script(r##""#REF!""##, "304.12");
    assert_eq!(
        l.0.json(&["propose"])["months"][0]["entries"][0]["previously_applied"],
        false
    );
}

#[test]
fn an_edit_during_staging_is_never_overwritten() {
    let l = Ledger::new();
    l.script(
        "*E11:F12) echo",
        r#"*E11:F12)
        echo call >>reads
        if test "$(wc -l <reads)" -ge 4; then cp after before; fi
        echo"#,
    );
    assert!(
        !l.submit(json!([{"action":"post","entry":0}]), true)
            .status
            .success()
    );
    assert!(!l.file("batch").exists());
    assert_eq!(l.0.json(&["recover"])["state"], "none");
}

#[test]
fn a_changed_no_op_month_stops_the_whole_approval() {
    use chrono::{Datelike, Months};
    let l = Ledger::new();
    let next =
        l.1.with_day(1)
            .unwrap()
            .checked_add_months(Months::new(1))
            .unwrap();
    l.extra_month(next);
    fs::copy(l.file("extra"), l.file("changed")).unwrap();
    let mut row = l.row("Manual", -5.25, "Confirmed");
    row[0] = json!(row[0].as_i64().unwrap() + (next - l.1).num_days());
    l.rows("changed", vec![row]);
    l.script("cat extra; exit 0",r#"echo read >>checks; if test "$(wc -l <checks)" -ge 3; then cat changed; else cat extra; fi; exit 0"#);
    let p = l.0.json(&["propose"]);
    let path = l.file("decisions");
    fs::write(
        &path,
        json!({"snapshot":p["snapshot"],"action":"approve","months":[
            {"month":p["months"][0]["month"],"decisions":[{"action":"post","entry":0}]},
            {"month":next,"decisions":[]}
        ]})
        .to_string(),
    )
    .unwrap();
    let out =
        l.0.run(&["execute", "--apply", "--decisions", path.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("changed"));
    assert!(!l.file("batch").exists());
}

#[test]
fn an_interrupted_write_does_not_lock_unrelated_months() {
    use chrono::{Datelike, Months};
    let l = Ledger::new();
    l.script("cat >batch", "cat >batch; exit 9");
    assert!(
        !l.submit(json!([{"action":"post","entry":0}]), true)
            .status
            .success()
    );
    let older =
        l.1.with_day(1)
            .unwrap()
            .checked_sub_months(Months::new(3))
            .unwrap();
    l.extra_month(older);
    assert_eq!(
        l.0.json(&["reconcile", "--month", &older.to_string()])["review"],
        json!([])
    );
    assert_eq!(
        l.0.json(&["propose", "--month", &older.to_string()])["inspection_only"],
        true
    );
    assert!(!l.0.run(&["reconcile"]).status.success());
    l.edit("example.json", |v| v["entries"][0]["date"] = json!(older));
    l.0.json(&["sync", "--since", &older.to_string()]);
    assert!(
        !l.0.run(&["reconcile", "--month", &older.to_string()])
            .status
            .success()
    );
}

#[test]
fn agent_checks_both_ends_of_a_month_boundary_transfer() {
    use chrono::Datelike;
    for historical in [false, true] {
        let l = Ledger::new();
        let first = l.1.with_day(1).unwrap();
        let previous = first.pred_opt().unwrap();
        let month = previous.with_day(1).unwrap().to_string();
        l.extra_month(previous);
        l.script("304.12", "300");
        l.edit("example.json",|v|{
            v["accounts"].as_array_mut().unwrap().push(json!({"id":"private-other","name":"Savings","kind":"bank","currency":"EUR","balance":0}));
            v["entries"]=json!([
                {"id":"private-out","account":"private-account","pending":false,"date":previous,"amount":-412,"description":"Transfer to savings"},
                {"id":"private-in","account":"private-other","pending":false,"date":first,"amount":412,"description":"Transfer from checking"}
            ]);
        });
        l.0.json(&["sync"]);
        let mut propose = vec!["propose"];
        let path = l.file("reply");
        let mut execute = vec!["execute", "--decisions", path.to_str().unwrap(), "--apply"];
        if historical {
            propose.extend(["--review-month", &month]);
            execute.extend(["--review-month", &month]);
        }
        let p = l.0.json(&propose);
        assert!(!p.to_string().contains("private-"));
        let mut months = vec![];
        for m in p["months"].as_array().unwrap() {
            let e = &m["entries"][0];
            assert_eq!(
                e["adjacent_transfer"]["amount"],
                -e["amount"].as_i64().unwrap()
            );
            assert_ne!(e["source"], e["adjacent_transfer"]["source"]);
            months.push(
                json!({"month":m["month"],"decisions":[{"action":"adjacent_transfer","entry":0}]}),
            );
        }
        fs::write(
            &path,
            json!({"snapshot":p["snapshot"],"action":"approve","months":months}).to_string(),
        )
        .unwrap();
        assert_eq!(l.0.json(&execute)["applied"], true);
        assert!(!l.file("batch").exists());
        assert_eq!(l.0.json(&["propose"])["months"][0]["entries"], json!([]));
        assert_eq!(
            l.0.json(&["propose", "--review-month", &month])["months"][0]["entries"],
            json!([])
        );
        let db = rusqlite::Connection::open(l.file("book.db")).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM agent_link", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM applied", [], |r| r.get::<_, usize>(0))
                .unwrap(),
            2
        );
    }
}

#[test]
fn a_historical_review_writes_only_the_chosen_month_and_checks_later_balances() {
    use chrono::Datelike;
    let l = Ledger::new();
    let previous = l.1.with_day(1).unwrap().pred_opt().unwrap();
    let month = previous.with_day(1).unwrap().to_string();
    l.extra_month(previous);
    l.script(
        "cat extra; exit 0",
        "if test -e batch; then cat written; else cat extra; fi; exit 0",
    );
    l.script(
        "then cat after; else cat before; fi",
        "then cat before; else cat before; fi",
    );
    fs::copy(l.file("after"), l.file("written")).unwrap();
    l.edit("written", |v| {
        let date = &mut v["values"][3][0];
        *date = json!(date.as_i64().unwrap() - (l.1 - previous).num_days());
    });
    l.edit("example.json", |v| {
        v["entries"][0]["date"] = json!(previous)
    });
    l.0.json(&["sync"]);
    let packet = || l.0.json(&["propose", "--review-month", &month]);
    let proposal = packet();
    assert_eq!(proposal["months"].as_array().unwrap().len(), 1);
    assert_eq!(proposal["months"][0]["month"], month);
    assert_eq!(proposal["months"][0]["entries"][0]["amount"], -412);
    let path = l.file("review");
    fs::write(
        &path,
        json!({"snapshot":proposal["snapshot"],"action":"approve",
        "months":[{"month":month,"decisions":[{"action":"post","entry":0}]}]})
        .to_string(),
    )
    .unwrap();
    let execute = [
        "execute",
        "--apply",
        "--decisions",
        path.to_str().unwrap(),
        "--review-month",
        &month,
    ];
    assert!(!l.0.run(&execute[..4]).status.success());
    let original = fs::read(l.file("before")).unwrap();
    l.rows("before", vec![l.row("Later", -1.0, "Confirmed")]);
    assert_eq!(packet()["difference_before"]["EUR"], 312);
    assert!(!l.0.run(&execute).status.success());
    assert!(!l.file("batch").exists());
    fs::write(l.file("before"), original).unwrap();
    let result = l.0.json(&execute);
    assert_eq!(result["applied"], true);
    assert_eq!(result["forecasts"], json!([]));
    assert_eq!(result.get("month"), Some(&Value::Null));
    let batch: Value = serde_json::from_slice(&fs::read(l.file("batch")).unwrap()).unwrap();
    assert_eq!(batch[0]["updateCells"]["start"]["sheetId"], 3);
    assert_eq!(packet()["months"][0]["entries"], json!([]));
}

#[test]
fn future_payment_outside_the_window_cannot_settle_a_bill() {
    use chrono::{Datelike, Months};
    let l = Ledger::new();
    let next =
        l.1.with_day(1)
            .unwrap()
            .checked_add_months(Months::new(1))
            .unwrap();
    let due = next.pred_opt().unwrap();
    l.script("304.12", "300");
    l.config(&format!(
        r#"[budget.card_labels]
card="Card"
[[budget.reviewed]]
date="{next}"
currency="EUR"
amount=412
action.adjacent_debit.debit={{account="private-account",id="private-entry"}}
action.adjacent_debit.card="card"
action.adjacent_debit.due="{due}"
action.adjacent_debit.resolution.payment="Previous bill"
"#
    ));
    l.edit("example.json", |data| {
        data["accounts"].as_array_mut().unwrap().push(json!({
            "id":"card","kind":"card","name":"Example","currency":"EUR","balance":0
        }));
        data["entries"][0]["date"] = json!(next);
        data["bills"] = json!([{"account":"card","due":due,"amount":412,"closed":true}]);
    });
    l.0.json(&["sync"]);
    let p = l.0.json(&["propose"]);
    assert_eq!(p["months"][0]["bills"][0]["paid"], false);
    let out = l.submit(json!([]), true);
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["applied"], false);
    assert_eq!(report["forecasts"], json!([]));
    assert_eq!(report["review"][0]["reason"], "cross_month_payment");
}
