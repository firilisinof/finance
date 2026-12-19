use super::*;
use serde_json::json;

#[test]
fn selects_only_monthly_tabs_and_sorts_by_date() {
    let metadata = json!({"sheets":[
        {"properties":{"title":"March 2027","sheetId":12}},
        {"properties":{"title":"Overview","sheetId":0}},
        {"properties":{"title":"December 2026","sheetId":25}}
    ]});
    let months = tabs(&metadata).unwrap();
    assert_eq!(months.len(), 2);
    assert_eq!(
        months.first_key_value().unwrap().0.to_string(),
        "2026-12-01"
    );
    assert_eq!(months.last_key_value().unwrap().1.id, 12);
}

#[test]
fn rejects_a_workbook_without_english_month_tabs() {
    let source = json!({"sheets":[
        {"properties":{"title":"Overview","sheetId":0}},
        {"properties":{"title":"03 2027","sheetId":1}}
    ]});
    assert_eq!(
        tabs(&source).unwrap_err().to_string(),
        "no English monthly budget tabs"
    );
}

#[test]
fn tab_titles_round_trip() {
    let titles: Vec<_> = (1..=12)
        .map(|m| json!({"properties":{"title":tab_title(NaiveDate::from_ymd_opt(2026, m, 1).unwrap()),"sheetId":m}}))
        .collect();
    let parsed = tabs(&json!({ "sheets": titles })).unwrap();
    assert_eq!(parsed.len(), 12);
    assert_eq!(parsed[&"2026-03-01".parse().unwrap()].title, "March 2026");
}

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

#[test]
fn decodes_typed_expense_and_income_without_rounding_or_guessing() {
    let mut input = json!([46357, "Grocery", "Expense", "Confirmed", 3.13, "EUR"]);
    let expense = decode(date(), &input, false).unwrap();
    assert_eq!(
        expense,
        Row {
            date: date(),
            description: "Grocery".into(),
            amount: -313,
            currency: "EUR".into(),
            estimated: false
        }
    );
    input[2] = json!("Income");
    input[3] = json!("Estimated");
    input[5] = json!("BRL");
    let income = decode(date(), &input, false).unwrap();
    assert!(income.estimated);
    assert_eq!(income.amount, 313);
    assert_eq!(income.currency, "BRL");
    for (column, bad) in [
        (0, json!(46356)),
        (0, json!(46357.5)),
        (1, json!("")),
        (2, json!("refund")),
        (3, json!("pending")),
        (4, json!(0.505)),
        (4, json!("3.13")),
        (4, json!(-1)),
        (5, json!("USD")),
    ] {
        let mut row = input.clone();
        row[column] = bad;
        assert!(decode(date(), &row, false).is_err());
    }
}

fn grid() -> Value {
    json!([
        [
            "Date",
            "Description",
            "Type",
            "Status",
            "Amount",
            "Currency",
            "BRL",
            "EUR"
        ],
        [null, "carry A", null, null, "=A1", "BRL"],
        [null, "carry B", null, null, "=B1", "EUR"],
        [
            46357,
            "Food",
            "Expense",
            "Estimated",
            "=5-1.10",
            "EUR",
            "=A1",
            "=A1"
        ],
        ["", "", "", "", "", "", "=A1", "=A1"]
    ])
}
fn sample(values: Value) -> Result<Month> {
    parse(
        "synthetic".into(),
        Tab {
            id: 25,
            title: "December 2026".into(),
        },
        date(),
        values,
        Some(&json!([[
            46357,
            "Food",
            "Expense",
            "Estimated",
            3.9,
            "EUR"
        ]])),
    )
}

#[test]
fn ledger_labels_round_trip_without_changing_proper_names() -> Result<()> {
    for (amount, kind) in [(-175, "Expense"), (175, "Income")] {
        for (estimated, status) in [(true, "Estimated"), (false, "Confirmed")] {
            let item = Row {
                date: date(),
                description: "Café Central".into(),
                amount,
                currency: "EUR".into(),
                estimated,
            };
            let encoded = cells(&item, None)?;
            let raw = Value::Array(
                encoded
                    .iter()
                    .map(|value| {
                        let v = json!(value);
                        v.as_object().unwrap().values().next().unwrap().clone()
                    })
                    .collect(),
            );
            assert_eq!(raw[2], kind);
            assert_eq!(raw[3], status);
            assert_eq!(decode(date(), &raw, false)?, item);
        }
    }
    Ok(())
}

#[test]
fn accepts_bounded_grid_and_retains_manual_formula() {
    let month = sample(grid()).unwrap();
    assert_eq!(month.rows.len(), 1);
    assert_eq!(month.rows[0].amount, -390);
    assert_eq!(month.grid[3][4], "=5-1.10");
    for (r, c, bad) in [
        (0, 1, json!("NO")),
        (4, 7, json!("")),
        (3, 4, json!("=A1")),
        (4, 1, json!("orphan")),
        (3, 1, json!("other")),
    ] {
        let mut raw = grid();
        raw[r][c] = bad;
        assert!(sample(raw).is_err());
    }
}

/// The batch requests that `apply` would send for these rows.
fn requests(month: &Month, rows: &[Row]) -> Result<Value> {
    Ok(changes(month, rows)?
        .iter()
        .map(|edit| edit.request(month.tab.id))
        .collect())
}

fn extra() -> Row {
    Row {
        date: date().succ_opt().unwrap(),
        description: "=HYPERLINK(1)".into(),
        amount: -902,
        currency: "BRL".into(),
        estimated: false,
    }
}

#[test]
fn narrow_writes_make_text_literal_and_preserve_existing_expressions() {
    let month = sample(grid()).unwrap();
    assert!(changes(&month, &month.rows).unwrap().is_empty());
    let mut rows = month.rows.clone();
    rows.push(extra());
    let batch = requests(&month, &rows).unwrap();
    assert_eq!(batch.as_array().unwrap().len(), 2);
    let insert = &batch[0]["updateCells"];
    assert_eq!(
        insert["start"],
        json!({"sheetId":25,"rowIndex":12,"columnIndex":0})
    );
    assert_eq!(insert["fields"], "userEnteredValue");
    let cells = &insert["rows"][0]["values"];
    assert_eq!(cells.as_array().unwrap().len(), 6);
    assert_eq!(
        cells[1]["userEnteredValue"],
        json!({"stringValue":"=HYPERLINK(1)"})
    );
    assert_eq!(cells[4]["userEnteredValue"]["numberValue"], json!(9.02));
    assert_eq!(
        batch[1]["updateCells"]["rows"][0]["values"][4]["userEnteredValue"]["formulaValue"],
        "=5-1.10"
    );
    rows.push(extra());
    assert!(changes(&month, &rows).is_err());
    rows.truncate(1);
    rows[0].amount -= 20;
    assert!(changes(&month, &rows).is_err());
    assert!(changes(&month, &[]).is_err());
}

#[test]
fn recovery_fingerprint_preserves_the_type_of_zero_amounts() -> Result<()> {
    let mut raw = grid();
    raw[3][4] = json!(0);
    raw[3][2] = json!("Expense");
    let before = sample(raw.clone())?;
    raw[3][2] = json!("Income");
    let changed = sample(raw)?;
    assert_eq!(before.rows, changed.rows);
    assert_ne!(before.fingerprint()?, changed.fingerprint()?);
    Ok(())
}

#[test]
fn planned_mappings_protect_formulas_amounts_and_confirmations() {
    let month = sample(grid()).unwrap();
    let mut rows = month.rows.clone();
    rows[0].estimated = false;
    assert!(mapped_changes(&month, &rows, &[0]).is_err());
    let mut source = grid();
    source[3][4] = json!(3.9);
    let numeric = sample(source.clone()).unwrap();
    assert_eq!(mapped_changes(&numeric, &rows, &[0]).unwrap().len(), 1);
    rows[0].amount -= 1;
    assert!(mapped_changes(&numeric, &rows, &[0]).is_err());
    source[3][3] = json!("Confirmed");
    assert!(mapped_changes(&sample(source).unwrap(), &rows, &[0]).is_err());
    let sorted = vec![extra(), numeric.rows[0].clone()];
    assert!(mapped_changes(&numeric, &sorted, &[1, 1]).is_err());
    assert!(mapped_changes(&numeric, &sorted, &[2, 0]).is_err());
}

#[test]
fn does_not_overwrite_manual_confirmations_or_rename_estimates() {
    let mut source = grid();
    source[3][4] = json!(2);
    let m = sample(source.clone()).unwrap();
    let mut rows = m.rows.clone();
    rows[0].estimated = false;
    rows[0].amount = -301;
    assert_eq!(changes(&m, &rows).unwrap().len(), 1);
    rows[0].description = "Different".into();
    assert!(changes(&m, &rows).is_err());
    source[3][3] = json!("Confirmed");
    assert!(changes(&sample(source).unwrap(), &rows).is_err());
}

#[test]
fn url_file_accepts_only_sheet_links() {
    assert_eq!(
        spreadsheet_id("https://docs.google.com/spreadsheets/d/book_01-A/edit#gid=11\n").unwrap(),
        "book_01-A"
    );
    for invalid in [
        "",
        "http://docs.google.com/spreadsheets/d/a",
        "https://evil/d/a",
        "https://docs.google.com/spreadsheets/d/-flag",
        "https://docs.google.com/spreadsheets/d/",
    ] {
        assert!(spreadsheet_id(invalid).is_err());
    }
}

/// Writers of the fake executable exclude every test that may spawn it. On Linux
/// a child forked by another thread can briefly inherit the open write handle,
/// and executing the script then fails with ETXTBSY ("Text file busy").
#[cfg(unix)]
static SCRIPTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(unix)]
struct FakeGog {
    root: tempfile::TempDir,
    config: Config,
    // held while the test spawns processes
    _spawning: std::sync::RwLockReadGuard<'static, ()>,
}

#[cfg(unix)]
impl FakeGog {
    fn new() -> Self {
        use std::{fs, os::unix::fs::PermissionsExt};
        let writing = SCRIPTS.write().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            gog: root.path().join("gog"),
            account: "person@example.invalid".into(),
            url_file: root.path().join("url"),
        };
        fs::write(
            &config.url_file,
            "https://docs.google.com/spreadsheets/d/synthetic/edit",
        )
        .unwrap();
        fs::write(
            &config.gog,
            r#"#!/bin/sh
set -eu
cd "${0%/*}"
test "$1" = sheets
test "$3" = synthetic
case "$*" in *"--account person@example.invalid"*"--no-input"*"--json"*) ;; *) exit 20;; esac
case "$2" in
metadata)
    echo metadata >> calls
    id=25
    if [ -f replaced ]; then id=26; fi
    printf '{"sheets":[{"properties":{"title":"December 2026","sheetId":%s}}]}\n' "$id" ;;
get)
    if [ -f fail ]; then echo 'private detail' >&2; exit 1; fi
    case "$4" in
    "'December 2026'!A10:H") cat grid ;;
    "'December 2026'!A13:F") cat values ;;
    *) exit 3 ;;
    esac ;;
batch-request)
    case "$*" in *"--requests-json=@-"*"--force"*) ;; *) exit 22;; esac
    cat > batch
    if [ -f after ]; then cp after grid; fi
    if [ -f replace-on-write ]; then touch replaced; fi
    echo '{}' ;;
*) exit 7;;
esac"#,
        )
        .unwrap();
        fs::set_permissions(&config.gog, fs::Permissions::from_mode(0o700)).unwrap();
        drop(writing);
        let fake = Self {
            root,
            config,
            _spawning: SCRIPTS.read().unwrap_or_else(|e| e.into_inner()),
        };
        fake.write("grid", grid());
        fake.write(
            "values",
            json!([[46357, "Food", "Expense", "Estimated", 3.9, "EUR"]]),
        );
        fake
    }
    fn workbook(&self) -> Workbook<'_> {
        Workbook::open(&self.config).unwrap()
    }
    fn write(&self, file: &str, values: Value) {
        std::fs::write(
            self.root.path().join(file),
            json!({"values":values}).to_string(),
        )
        .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn reads_a_single_month_from_gog_and_redacts_errors() {
    let fake = FakeGog::new();
    let book = fake.workbook();
    assert_eq!(book.months(), [date()]);
    let rows = book.read(date().succ_opt().unwrap()).unwrap().rows;
    assert_eq!(rows[0].amount, -390);
    assert!(book.read(date().pred_opt().unwrap()).is_err());
    fake.write("fail", json!(false));
    let err = book.read(date()).err().unwrap();
    assert!(!format!("{err:#}").contains("private detail"));
    let calls = std::fs::read_to_string(fake.root.path().join("calls")).unwrap();
    assert_eq!(
        calls.lines().count(),
        1,
        "metadata is read once per workbook"
    );
}

#[cfg(unix)]
#[test]
fn rechecks_before_apply_skips_retries_and_verifies_batch() {
    let fake = FakeGog::new();
    let mut raw = grid();
    raw[3][4] = json!(2);
    fake.write("grid", raw.clone());
    let book = fake.workbook();
    let original = book.read(date()).unwrap();
    let mut after = original.rows.clone();
    after[0].estimated = false;
    after[0].amount = -425;
    let batch = fake.root.path().join("batch");

    book.apply(&original, &original.rows).unwrap();
    assert!(!batch.exists());

    raw[3][1] = json!("my manual edit");
    fake.write("grid", raw.clone());
    assert!(book.apply(&original, &after).is_err());
    assert!(!batch.exists());

    raw[3][1] = json!("Food");
    fake.write("grid", raw.clone());
    raw[3][3] = json!("Confirmed");
    raw[3][4] = json!(4.25);
    fake.write("after", raw);
    book.apply(&original, &after).unwrap();
    let sent: Value = serde_json::from_slice(&std::fs::read(batch).unwrap()).unwrap();
    assert_eq!(sent[0]["updateCells"]["start"]["rowIndex"], 12);
}

#[cfg(unix)]
#[test]
fn refuses_to_write_if_the_configured_workbook_changed() {
    let fake = FakeGog::new();
    let book = fake.workbook();
    let original = book.read(date()).unwrap();
    let mut after = original.rows.clone();
    after.push(extra());
    std::fs::write(
        &fake.config.url_file,
        "https://docs.google.com/spreadsheets/d/replacement/edit",
    )
    .unwrap();
    assert!(book.apply(&original, &after).is_err());
    assert!(!fake.root.path().join("batch").exists());
}

#[cfg(unix)]
#[test]
fn detects_a_replaced_tab_before_and_after_a_batch_even_if_the_values_match() {
    for (marker, written) in [("replaced", false), ("replace-on-write", true)] {
        let fake = FakeGog::new();
        let mut raw = grid();
        raw[3][4] = json!(2);
        fake.write("grid", raw.clone());
        let book = fake.workbook();
        let original = book.read(date()).unwrap();
        let mut after = original.rows.clone();
        after[0].amount = -425;
        raw[3][4] = json!(4.25);
        fake.write("after", raw);
        fake.write(marker, json!(true));
        assert!(book.apply(&original, &after).is_err(), "{marker}");
        assert_eq!(fake.root.path().join("batch").exists(), written);
    }
}

#[cfg(unix)]
#[test]
fn fails_if_gog_reports_success_without_updating_values() {
    let fake = FakeGog::new();
    let book = fake.workbook();
    let original = book.read(date()).unwrap();
    let mut after = original.rows.clone();
    after.push(extra());
    assert!(book.apply(&original, &after).is_err());
    assert!(fake.root.path().join("batch").exists());
}

#[cfg(unix)]
#[test]
fn catches_lost_formula_or_helper_despite_matching_amounts() {
    for cell in [4, 6] {
        let fake = FakeGog::new();
        let book = fake.workbook();
        let original = book.read(date()).unwrap();
        let mut after = original.rows.clone();
        let mut added = extra();
        added.date = date();
        after.push(added);
        let mut updated = grid();
        updated[4] = json!([
            46357,
            "=HYPERLINK(1)",
            "Expense",
            "Confirmed",
            9.02,
            "BRL",
            "=A1",
            "=A1"
        ]);
        updated[3][cell] = if cell == 4 { json!(3.9) } else { json!("=2") };
        fake.write("after", updated);
        assert!(book.apply(&original, &after).is_err());
    }
}

#[cfg(unix)]
#[test]
fn rejects_malformed_payload() {
    let fake = FakeGog::new();
    std::fs::write(fake.root.path().join("grid"), "[]").unwrap();
    assert!(fake.workbook().read(date()).is_err());
}

#[test]
fn rejects_mutated_source_snapshot_without_panicking() {
    let mut m = sample(grid()).unwrap();
    m.rows.push(extra());
    assert!(validate(&m, &m.rows[..1]).is_err());
}

#[test]
fn moves_workday_estimates_only_with_fixed_date_arguments() {
    for formula in [
        "=NETWORKDAYS(DATE(2026,12,1),DATE(2026,12,5))*0.975",
        r"=ARRAY_CONSTRAIN(ARRAYFORMULA(NETWORKDAYS(DATE(2026,12,1),DATE(2026,12,7),{46358,46362})*0.975), 1, 1)",
        "=NETWORKDAYS(DATE(2026,12,1),DATE(2026,12,7),DATE(2026,12,2))*0.975",
    ] {
        let mut raw = grid();
        raw[3][4] = json!(formula);
        let before = sample(raw).unwrap();
        assert_eq!(before.rows[0].amount, -390);
        let mut after = before.rows.clone();
        after.push(extra());
        let edits = requests(&before, &after).unwrap();
        assert_eq!(
            edits[1]["updateCells"]["rows"][0]["values"][4]["userEnteredValue"]["formulaValue"],
            formula
        );
    }
    for formula in [
        "=NETWORKDAYS(A13,DATE(2026,12,31))*2",
        "=NETWORKDAYS(DATE(2026,12,1),DATE(2026,12,5),F1:F2)",
        "=DATE1+3",
        "=TODAY()",
    ] {
        let mut raw = grid();
        raw[3][4] = json!(formula);
        assert!(sample(raw).is_err());
    }
}

#[test]
fn accepts_only_tiny_decimal_noise_from_evaluated_formulas() {
    for (number, valid) in [
        (3.9000000000000004, true),
        (3.8999999999999995, true),
        (3.9001, false),
        (3.895, false),
    ] {
        let calc = json!([[46357, "Food", "Expense", "Estimated", number, "EUR"]]);
        let result = parse(
            "synthetic".into(),
            Tab {
                id: 25,
                title: "December 2026".into(),
            },
            date(),
            grid(),
            Some(&calc),
        );
        if valid {
            assert_eq!(result.unwrap().rows[0].amount, -390);
        } else {
            assert!(result.is_err());
        }
        let mut literal = grid();
        literal[3][4] = json!(number);
        assert!(sample(literal).is_err());
    }
}

#[test]
fn exact_signed_carry_in_respects_the_subcent_tolerance_and_range() {
    let parse = |text: &str| carry_in(&serde_json::from_str::<Value>(text).unwrap());
    for (number, cents) in [
        ("1073741824.09", 107374182409_i64),
        ("-1073741824.09", -107374182409),
        ("1.019999999", 102),
        ("1.020000001", 102),
        ("-0.01", -1),
        ("999999999999.99", 99999999999999),
        ("-7.12e2", -71200),
        ("1e-8", 0),
        ("-999999999999.990000001", -99999999999999),
    ] {
        assert_eq!(parse(number), Some(cents), "{number}");
    }
    for number in [
        "0.001",
        "-1.0000001",
        "1.9999999",
        "1e-7",
        "1e12",
        "-1e12",
        "1e9999",
        "null",
        r#""1.00""#,
    ] {
        assert_eq!(parse(number), None, "{number}");
    }
}
