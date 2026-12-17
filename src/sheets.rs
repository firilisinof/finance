//! Google Sheets transport for a manually curated monthly ledger.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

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

use chrono::{Datelike, Days};
fn epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()
}

fn decode(month: NaiveDate, row: &Value) -> Result<Row> {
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
        fraction.len() <= 2 && main.len() <= 12 && !main.starts_with('-'),
        "expected nonnegative amount up to two decimals"
    );
    let amount = main.parse::<i64>()? * 100 + format!("{fraction:0<2}").parse::<i64>()?;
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

use serde_json::json;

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
                !expr.is_empty()
                    && expr
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b" +-*/().,%".contains(&b)),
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
        rows.push(decode(month, &row).with_context(|| format!("invalid ledger row {}", i + 10))?);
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
