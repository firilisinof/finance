//! Google Sheets transport for a manually curated monthly ledger.

use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Days, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub date: NaiveDate,
    pub description: String,
    /// Signed minor units. Expenses are negative.
    pub amount: i64,
    pub currency: String,
    pub estimated: bool,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub account: String,
    pub url_file: PathBuf,
    #[serde(default = "default_gog")]
    pub gog: PathBuf,
}

fn default_gog() -> PathBuf {
    "gog".into()
}

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Tab {
    id: u32,
    title: String,
}

fn tabs(metadata: &Value) -> Result<BTreeMap<NaiveDate, Tab>> {
    const NAMES: [&str; 12] = [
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
    let mut result = BTreeMap::new();
    for sheet in metadata["sheets"]
        .as_array()
        .context("missing sheet list")?
    {
        let props = &sheet["properties"];
        let title = props["title"].as_str().context("missing tab title")?;
        let Some((name, year)) = title.split_once(' ') else {
            continue;
        };
        let Some(month) = NAMES.iter().position(|&s| s == name) else {
            continue;
        };
        if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let date =
            NaiveDate::from_ymd_opt(year.parse()?, month as u32 + 1, 1).context("invalid month")?;
        let tab = Tab {
            id: props["sheetId"]
                .as_u64()
                .context("invalid tab ID")?
                .try_into()?,
            title: title.into(),
        };
        ensure!(result.insert(date, tab).is_none(), "duplicate month tab");
    }
    ensure!(!result.is_empty(), "no Portuguese monthly budget tabs");
    Ok(result)
}

fn epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()
}

// only fixed arithmetic or dates can be moved without rebasing cell references
fn movable_formula(expr: &str) -> bool {
    let compact = expr.replace(' ', "");
    let scalar = compact
        .strip_prefix("ARRAY_CONSTRAIN(ARRAYFORMULA(")
        .and_then(|v| v.strip_suffix(");1;1)"))
        .unwrap_or(&compact);
    if let Some(args) = scalar.strip_prefix("NETWORKDAYS(") {
        return args
            .replace("DATE(", "(")
            .bytes()
            .all(|b| b.is_ascii_digit() || br"+-*/().,%;{}\".contains(&b));
    }
    !scalar.is_empty()
        && scalar
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-*/().,%".contains(&b))
}

fn decode(month: NaiveDate, row: &Value, calculated: bool) -> Result<Row> {
    let date = epoch()
        .checked_add_days(Days::new(row[0].as_u64().context("expected date serial")?))
        .context("invalid date serial")?;
    ensure!(date.with_day(1) == Some(month), "date outside tab month");
    let description = row[1]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("missing description")?
        .into();
    let positive = match row[2].as_str() {
        Some("Receita") => true,
        Some("Despesa") => false,
        _ => bail!("expected Receita or Despesa"),
    };
    let estimated = match row[3].as_str() {
        Some("Estimado") => true,
        Some("Confirmado") => false,
        _ => bail!("expected Estimado or Confirmado"),
    };
    let number = row[4]
        .as_number()
        .context("expected numeric amount")?
        .to_string();
    let (main, fraction) = number.split_once('.').unwrap_or((&number, ""));
    let fraction = fraction.trim_end_matches('0');
    ensure!(
        main.len() <= 12 && !main.starts_with('-') && fraction.bytes().all(|b| b.is_ascii_digit()),
        "expected nonnegative amount up to two decimals"
    );
    // Sheets can return a computed cent just above or below the exact decimal
    let (cents, tail) = fraction.split_at(fraction.len().min(2));
    let increment = match tail {
        "" => 0,
        t if calculated && t.starts_with("0000000") => 0,
        t if calculated && t.starts_with("9999999") => 1,
        _ => bail!("sub-cent ledger amount"),
    };
    let amount = main.parse::<i64>()? * 100 + format!("{cents:0<2}").parse::<i64>()? + increment;
    let currency = row[5]
        .as_str()
        .filter(|c| matches!(*c, "EUR" | "BRL"))
        .context("expected EUR or BRL")?
        .into();
    Ok(Row {
        date,
        description,
        amount: if positive { amount } else { -amount },
        currency,
        estimated,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub struct Month {
    pub rows: Vec<Row>,
    month: NaiveDate,
    book: String,
    tab: Tab,
    // start at the header (row 10), retaining manual formulas for replay
    grid: Value,
    positions: Vec<usize>,
}

fn blank(v: &Value) -> bool {
    v.is_null() || v.as_str() == Some("")
}

fn parse(
    book: String,
    tab: Tab,
    month: NaiveDate,
    grid: Value,
    evaluated: Option<&Value>,
) -> Result<Month> {
    let source = grid.as_array().context("missing ledger rows")?;
    ensure!(
        source.len() >= 4
            && grid[0]
                == json!([
                    "Data",
                    "Descrição",
                    "Tipo",
                    "Situação",
                    "Valor",
                    "Moeda",
                    "BRL",
                    "EUR"
                ]),
        "unexpected monthly ledger header or capacity"
    );
    ensure!(
        grid[1][5] == "BRL" && grid[2][5] == "EUR",
        "unexpected carry-over rows"
    );
    let mut rows = vec![];
    let mut positions = vec![];
    for (i, cells) in source.iter().enumerate().skip(3) {
        ensure!(
            (6..8).all(|n| cells[n].as_str().is_some_and(|s| s.starts_with('='))),
            "missing currency helper at row {}",
            i + 10
        );
        if (0..6).all(|n| blank(&cells[n])) {
            continue;
        }
        let mut row = cells.clone();
        if let Some(expr) = row[4].as_str().and_then(|s| s.strip_prefix('=')) {
            // moving relative references would change their meaning
            ensure!(
                movable_formula(expr),
                "unsupported amount formula at row {}",
                i + 10
            );
            let calc = &evaluated.context("missing calculated amounts")?[i - 3];
            ensure!(
                [0, 1, 2, 3, 5].iter().all(|&n| calc[n] == row[n]),
                "row {} changed during read",
                i + 10
            );
            row[4] = calc[4].clone();
        }
        rows.push(
            decode(month, &row, cells[4].is_string())
                .with_context(|| format!("invalid ledger row {}", i + 10))?,
        );
        positions.push(i);
    }
    Ok(Month {
        rows,
        month,
        book,
        tab,
        grid,
        positions,
    })
}

fn cells(row: &Row, original: Option<&Value>) -> Result<Value> {
    let magnitude = row.amount.unsigned_abs();
    let mut entry = json!([
        {"numberValue":(row.date - epoch()).num_days()},
        {"stringValue":row.description},
        {"stringValue":if row.amount < 0 {"Despesa"} else {"Receita"}},
        {"stringValue":if row.estimated {"Estimado"} else {"Confirmado"}},
        {"numberValue":format!("{}.{:02}",magnitude/100, magnitude%100).parse::<serde_json::Number>()?},
        {"stringValue":row.currency}
    ]);
    if let Some(old) = original {
        entry[2] = json!({"stringValue": old[2]});
        if let Some(formula) = old[4].as_str() {
            entry[4] = json!({"formulaValue":formula});
        }
    }
    Ok(Value::Array(
        entry
            .as_array()
            .unwrap()
            .iter()
            .map(|value| json!({"userEnteredValue":value}))
            .collect(),
    ))
}

fn sorted(rows: &[Row]) -> Vec<Row> {
    let mut result = rows.to_vec();
    result.sort_by_key(|r| std::cmp::Reverse(r.date));
    result
}

fn changes(month: &Month, after: &[Row]) -> Result<Vec<Value>> {
    ensure!(
        month.rows.len() == month.positions.len(),
        "source snapshot was modified, re-read the month"
    );
    let capacity = month.grid.as_array().unwrap().len() - 3;
    ensure!(after.len() <= capacity, "monthly helper range is full");
    if after == month.rows {
        return Ok(vec![]);
    }
    let desired = sorted(after);
    let mut originals = vec![None; desired.len()];
    let mut changed = Vec::new();
    for (i, old) in month.rows.iter().enumerate() {
        let pos = month.positions[i];
        if let Some(j) = (0..desired.len()).find(|&j| originals[j].is_none() && desired[j] == *old)
        {
            originals[j] = Some(pos);
        } else {
            ensure!(
                old.estimated && month.grid[pos][4].is_number(),
                "confirmed or formula row {} was modified",
                pos + 10
            );
            changed.push((pos, old));
        }
    }
    for (pos, old) in changed {
        let mut candidates = (0..desired.len()).filter(|&j| {
            let r = &desired[j];
            originals[j].is_none()
                && r.currency == old.currency
                && r.description == old.description
                && r.amount.signum() == old.amount.signum()
        });
        let Some(j) = candidates.next() else {
            bail!("missing estimate at row {}", pos + 10)
        };
        ensure!(
            candidates.next().is_none(),
            "ambiguous estimate at row {}",
            pos + 10
        );
        originals[j] = Some(pos);
    }

    // keep the same occupied rows plus as many free slots as we need
    let mut slots = month.positions.clone();
    slots.extend(
        (3..capacity + 3)
            .filter(|i| !month.positions.contains(i))
            .take(desired.len() - slots.len()),
    );
    slots.sort_unstable();
    let mut result = vec![];
    for ((pos, original), row) in slots.into_iter().zip(originals).zip(desired) {
        ensure!(
            row.date.with_day(1) == Some(month.month)
                && !row.description.trim().is_empty()
                && matches!(row.currency.as_str(), "BRL" | "EUR")
                && row.amount.unsigned_abs() < 100_000_000_000_000
                && (row.amount != 0 || original.is_some()),
            "invalid target row {}",
            pos + 10
        );
        if month
            .positions
            .iter()
            .position(|&i| i == pos)
            .is_some_and(|i| month.rows[i] == row)
            && original == Some(pos)
        {
            continue;
        }
        let values = cells(&row, original.map(|i| &month.grid[i]))?;
        result.push(json!({"updateCells":{
            "start":{"sheetId":month.tab.id,"rowIndex":pos+9,"columnIndex":0},
            "rows":[{"values":values}],"fields":"userEnteredValue"
        }}));
    }
    Ok(result)
}

fn spreadsheet_id(url: &str) -> Result<&str> {
    url.trim()
        .strip_prefix("https://docs.google.com/spreadsheets/d/")
        .and_then(|path| path.split(['/', '?', '#']).next())
        .filter(|id| {
            !id.is_empty()
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        .context("invalid Google Sheets URL in configured file")
}

impl Config {
    fn book(&self) -> Result<String> {
        let url = std::fs::read_to_string(&self.url_file)
            .context("could not load spreadsheet URL file")?;
        Ok(spreadsheet_id(&url)?.into())
    }

    fn command(&self, action: &str, book: &str, options: &[&str]) -> Result<Command> {
        ensure!(
            !self.account.trim().is_empty() && !self.account.starts_with('-'),
            "missing or invalid Google account"
        );
        let mut cmd = Command::new(&self.gog);
        cmd.args(["sheets", action, book])
            .args(options)
            .args(["--account", &self.account, "--no-input", "--json"])
            .stderr(Stdio::null());
        Ok(cmd)
    }

    fn query(&self, action: &str, book: &str, options: &[&str]) -> Result<Value> {
        let output = self
            .command(action, book, options)?
            .arg("--readonly")
            .output()
            .context("could not start gog")?;
        ensure!(
            output.status.success(),
            "gog sheets {action} failed ({})",
            output.status
        );
        serde_json::from_slice(&output.stdout).context("invalid JSON from gog")
    }

    fn tabs(&self, book: &str) -> Result<BTreeMap<NaiveDate, Tab>> {
        tabs(&self.query("metadata", book, &[])?)
    }
}

/// Return the first day of each available ledger month, oldest first.
pub fn list_months(config: &Config) -> Result<Vec<NaiveDate>> {
    Ok(config.tabs(&config.book()?)?.into_keys().collect())
}

/// Read a single monthly tab and retain the original cells for conflict detection.
pub fn read(config: &Config, month: NaiveDate) -> Result<Month> {
    let month = month.with_day(1).context("invalid calendar month")?;
    let book = config.book()?;
    let tab = config
        .tabs(&book)?
        .remove(&month)
        .with_context(|| format!("missing tab for {month}"))?;
    let get = |range: &str, render: &str| -> Result<Value> {
        let mut result = config.query(
            "get",
            &book,
            &[&format!("'{}'!{range}", tab.title), "--render", render],
        )?;
        result
            .get_mut("values")
            .map(Value::take)
            .context("missing values in gog response")
    };
    let grid = get("A10:H", "FORMULA")?;
    let calculated = if grid.as_array().is_some_and(|rows| {
        rows.iter()
            .skip(3)
            .any(|r| r[4].as_str().is_some_and(|s| s.starts_with('=')))
    }) {
        Some(get("A13:F", "UNFORMATTED_VALUE")?)
    } else {
        None
    };
    parse(book, tab, month, grid, calculated.as_ref())
}

/// Check a proposed month without writing and return the number of row edits.
pub fn validate(before: &Month, after: &[Row]) -> Result<usize> {
    Ok(changes(before, after)?.len())
}

fn protected_cells_match(before: &Month, after: &Month, batch: &[Value]) -> bool {
    let source = before.grid.as_array().unwrap();
    let actual = after.grid.as_array().unwrap();
    if source.len() != actual.len() || source[..3] != actual[..3] {
        return false;
    }
    // replay only the formula fields of the typed batch to verify the new positions
    let mut formulas: Vec<_> = source.iter().map(|r| r[4].as_str()).collect();
    for req in batch {
        let update = &req["updateCells"];
        let pos = update["start"]["rowIndex"].as_u64().unwrap() as usize - 9;
        formulas[pos] = update["rows"][0]["values"][4]["userEnteredValue"]["formulaValue"].as_str();
    }
    (3..source.len()).all(|i| {
        actual[i][4].as_str().filter(|s| !s.is_empty()) == formulas[i].filter(|s| !s.is_empty())
            && source[i][6] == actual[i][6]
            && source[i][7] == actual[i][7]
    })
}

/// Apply a checked month in one batch. The spreadsheet has no compare-and-swap
/// operation, so re-read immediately before the batch and verify the outcome.
pub fn apply(config: &Config, before: &Month, after: &[Row]) -> Result<()> {
    let batch = changes(before, after)?;
    if batch.is_empty() {
        return Ok(());
    }
    ensure!(
        read(config, before.month)? == *before,
        "monthly tab changed since reconciliation, re-read before applying"
    );
    let mut child = config
        .command(
            "batch-request",
            &before.book,
            &["--requests-json=@-", "--force"],
        )?
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("could not start gog")?;
    let input = child.stdin.take().context("missing batch input pipe")?;
    let sent = serde_json::to_writer(input, &batch);
    let status = child
        .wait()
        .context("unknown sheet write outcome, re-read before retry")?;
    sent.context("could not submit batch, re-read before retry")?;
    ensure!(
        status.success(),
        "gog batch failed ({status}), re-read before retry"
    );
    let verified =
        read(config, before.month).context("could not verify batch, re-read before retry")?;
    ensure!(
        verified.book == before.book
            && verified.tab == before.tab
            && verified.rows == sorted(after)
            && protected_cells_match(before, &verified, &batch),
        "sheet values differ after batch, inspect the month before retrying"
    );
    Ok(())
}
