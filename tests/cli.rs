use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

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
        Command::new(env!("CARGO_BIN_EXE_finance"))
            .env_clear()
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
