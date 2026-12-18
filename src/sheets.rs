//! Google Sheets transport for a manually curated monthly ledger.

use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Days, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// One-based sheet row of the ledger header. Every grid read starts here.
const HEADER_ROW: usize = 10;
/// Grid index of the first entry, after the header and the BRL and EUR carry rows.
const FIRST_ENTRY: usize = 3;
const HEADER: [&str; 8] = [
    "Data",
    "Descrição",
    "Tipo",
    "Situação",
    "Valor",
    "Moeda",
    "BRL",
    "EUR",
];
// grid columns
const KIND: usize = 2;
const AMOUNT: usize = 4;
const CURRENCY: usize = 5;
const BRL_HELPER: usize = 6;
const EUR_HELPER: usize = 7;

/// One-based sheet row for a grid index, as shown in messages.
fn sheet_row(index: usize) -> usize {
    HEADER_ROW + index
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct Tab {
    id: u32,
    title: String,
}

const MONTH_NAMES: [&str; 12] = [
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

/// The tab title for a month, such as `Março 2026`.
pub fn tab_title(month: NaiveDate) -> String {
    format!("{} {}", MONTH_NAMES[month.month0() as usize], month.year())
}

fn tabs(metadata: &Value) -> Result<BTreeMap<NaiveDate, Tab>> {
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
        let Some(month) = MONTH_NAMES.iter().position(|&s| s == name) else {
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

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Month {
    pub rows: Vec<Row>,
    pub(crate) month: NaiveDate,
    book: String,
    tab: Tab,
    // start at the header (row 10), retaining manual formulas for replay
    grid: Value,
    positions: Vec<usize>,
}

impl Month {
    pub(crate) fn formula_rows(&self) -> Vec<usize> {
        self.positions
            .iter()
            .enumerate()
            .filter_map(|(i, &pos)| self.grid[pos][AMOUNT].is_string().then_some(i))
            .collect()
    }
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
        source.len() > FIRST_ENTRY && grid[0] == json!(HEADER),
        "unexpected monthly ledger header or capacity"
    );
    ensure!(
        grid[1][CURRENCY] == "BRL" && grid[2][CURRENCY] == "EUR",
        "unexpected carry-over rows"
    );
    let mut rows = vec![];
    let mut positions = vec![];
    for (i, cells) in source.iter().enumerate().skip(FIRST_ENTRY) {
        ensure!(
            [BRL_HELPER, EUR_HELPER]
                .iter()
                .all(|&n| cells[n].as_str().is_some_and(|s| s.starts_with('='))),
            "missing currency helper at row {}",
            sheet_row(i)
        );
        if (0..=CURRENCY).all(|n| blank(&cells[n])) {
            continue;
        }
        let mut row = cells.clone();
        if let Some(expr) = row[AMOUNT].as_str().and_then(|s| s.strip_prefix('=')) {
            // moving relative references would change their meaning
            ensure!(
                movable_formula(expr),
                "unsupported amount formula at row {}",
                sheet_row(i)
            );
            let calc = &evaluated.context("missing calculated amounts")?[i - FIRST_ENTRY];
            ensure!(
                (0..=CURRENCY)
                    .filter(|&n| n != AMOUNT)
                    .all(|n| calc[n] == row[n]),
                "row {} changed during read",
                sheet_row(i)
            );
            row[AMOUNT] = calc[AMOUNT].clone();
        }
        rows.push(
            decode(month, &row, cells[AMOUNT].is_string())
                .with_context(|| format!("invalid ledger row {}", sheet_row(i)))?,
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

/// A Sheets API `ExtendedValue`. Text is always a literal string, never a formula.
#[derive(Debug, Clone, PartialEq, Serialize)]
enum Cell {
    #[serde(rename = "numberValue")]
    Number(serde_json::Number),
    #[serde(rename = "stringValue")]
    Text(String),
    #[serde(rename = "formulaValue")]
    Formula(String),
}

/// A rewrite of columns A to F at one grid index.
#[derive(Debug)]
struct Edit {
    index: usize,
    cells: Vec<Cell>,
}

impl Edit {
    fn formula(&self) -> Option<&str> {
        match &self.cells[AMOUNT] {
            Cell::Formula(f) => Some(f),
            _ => None,
        }
    }

    fn request(&self, sheet_id: u32) -> Value {
        let values: Vec<_> = self
            .cells
            .iter()
            .map(|value| json!({"userEnteredValue":value}))
            .collect();
        json!({"updateCells":{
            "start":{"sheetId":sheet_id,"rowIndex":sheet_row(self.index) - 1,"columnIndex":0},
            "rows":[{"values":values}],"fields":"userEnteredValue"
        }})
    }
}

/// Cells for a row. A moved row keeps its original type text and amount formula.
fn cells(row: &Row, original: Option<&Value>) -> Result<Vec<Cell>> {
    let magnitude = row.amount.unsigned_abs();
    let mut entry = vec![
        Cell::Number((row.date - epoch()).num_days().into()),
        Cell::Text(row.description.clone()),
        Cell::Text((if row.amount < 0 { "Despesa" } else { "Receita" }).into()),
        Cell::Text(
            (if row.estimated {
                "Estimado"
            } else {
                "Confirmado"
            })
            .into(),
        ),
        Cell::Number(format!("{}.{:02}", magnitude / 100, magnitude % 100).parse()?),
        Cell::Text(row.currency.clone()),
    ];
    if let Some(old) = original {
        let kind = old[KIND].as_str().context("missing original row type")?;
        entry[KIND] = Cell::Text(kind.into());
        if let Some(formula) = old[AMOUNT].as_str() {
            entry[AMOUNT] = Cell::Formula(formula.into());
        }
    }
    Ok(entry)
}

fn sorted(rows: &[Row]) -> Vec<Row> {
    let mut result = rows.to_vec();
    result.sort_by_key(|r| std::cmp::Reverse(r.date));
    result
}

// use the planner's one-to-one mapping for confirmed estimates, including
// estimates with identical labels, without weakening formula protection
fn planned_origins(month: &Month, desired: &[Row], order: &[usize]) -> Result<Vec<Option<usize>>> {
    ensure!(
        desired.len() == order.len() && desired.len() >= month.rows.len(),
        "incomplete planned row mapping"
    );
    let mut seen = vec![false; order.len()];
    let mut originals = Vec::with_capacity(order.len());
    for (&index, target) in order.iter().zip(desired) {
        ensure!(
            index < seen.len() && !seen[index],
            "invalid planned row mapping"
        );
        seen[index] = true;
        let Some(old) = month.rows.get(index) else {
            originals.push(None);
            continue;
        };
        let pos = month.positions[index];
        if old != target {
            ensure!(
                old.estimated && month.grid[pos][AMOUNT].is_number(),
                "confirmed or formula row {} was modified",
                sheet_row(pos)
            );
            ensure!(
                old.currency == target.currency
                    && old.description == target.description
                    && old.amount.signum() == target.amount.signum()
                    && (target.estimated || old.amount == target.amount),
                "invalid change at row {}",
                sheet_row(pos)
            );
        }
        originals.push(Some(pos));
    }
    Ok(originals)
}

fn infer_origins(month: &Month, desired: &[Row]) -> Result<Vec<Option<usize>>> {
    let mut originals = vec![None; desired.len()];
    let mut changed = Vec::new();
    for (i, old) in month.rows.iter().enumerate() {
        let pos = month.positions[i];
        if let Some(j) = (0..desired.len()).find(|&j| originals[j].is_none() && desired[j] == *old)
        {
            originals[j] = Some(pos);
        } else {
            ensure!(
                old.estimated && month.grid[pos][AMOUNT].is_number(),
                "confirmed or formula row {} was modified",
                sheet_row(pos)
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
            bail!("missing estimate at row {}", sheet_row(pos))
        };
        ensure!(
            candidates.next().is_none(),
            "ambiguous estimate at row {}",
            sheet_row(pos)
        );
        originals[j] = Some(pos);
    }

    Ok(originals)
}

fn changes(month: &Month, after: &[Row]) -> Result<Vec<Edit>> {
    mapped_changes(month, after, &[])
}

fn mapped_changes(month: &Month, after: &[Row], order: &[usize]) -> Result<Vec<Edit>> {
    ensure!(
        month.rows.len() == month.positions.len(),
        "source snapshot was modified, re-read the month"
    );
    let capacity = month.grid.as_array().context("missing ledger rows")?.len() - FIRST_ENTRY;
    ensure!(after.len() <= capacity, "monthly helper range is full");
    if after == month.rows {
        return Ok(vec![]);
    }
    let desired = sorted(after);
    let originals = if order.is_empty() {
        infer_origins(month, &desired)?
    } else {
        ensure!(after == desired, "planned row order changed");
        planned_origins(month, &desired, order)?
    };

    // keep the same occupied rows plus as many free slots as we need
    let mut slots = month.positions.clone();
    slots.extend(
        (FIRST_ENTRY..capacity + FIRST_ENTRY)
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
            sheet_row(pos)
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
        result.push(Edit {
            index: pos,
            cells: cells(&row, original.map(|i| &month.grid[i]))?,
        });
    }
    Ok(result)
}

/// Parse the JSON decimal directly. Calculated carry-ins must be strictly
/// within 0.00001 of a cent and below the sheet's 12-digit magnitude limit.
fn carry_in(value: &Value) -> Option<i64> {
    let raw = value.as_number()?.to_string();
    let unsigned = raw.trim_start_matches('-');
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    let places = i64::try_from(significant.len()).ok()? - i64::try_from(fraction.len()).ok()?
        + i64::from(exponent)
        + 2;
    if places <= -5 {
        return Some(0);
    }
    if places == 0
        && significant.starts_with("99999")
        && significant.trim_end_matches('0').len() > 5
    {
        return Some(if raw.starts_with('-') { -1 } else { 1 });
    }
    if !(1..=14).contains(&places) {
        return None;
    }
    let count = usize::try_from(places).ok()?;
    let (units, tail) = significant.split_at(count.min(significant.len()));
    let mut cents = format!("{units:0<count$}").parse::<i64>().ok()?;
    let tail = tail.trim_end_matches('0');
    if tail.starts_with("99999") && tail.len() > 5 {
        cents += 1;
    } else if !tail.is_empty() && !tail.starts_with("00000") {
        return None;
    }
    (cents < 100_000_000_000_000).then_some(if raw.starts_with('-') { -cents } else { cents })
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

/// Bind a recovery record to the workbook, sheet, occupied grid positions,
/// typed rows, protected cells and formula locations without storing the grid.
impl Month {
    fn state(&self, rows: &[Row], edits: &[Edit]) -> Result<String> {
        use sha2::{Digest, Sha256};
        let grid = self.grid.as_array().context("missing ledger rows")?;
        let mut positions = self.positions.clone();
        let mut kinds: Vec<_> = grid
            .iter()
            .map(|r| r[KIND].as_str().filter(|s| !s.is_empty()))
            .collect();
        let mut formulas: Vec<_> = grid
            .iter()
            .map(|r| r[AMOUNT].as_str().filter(|s| !s.is_empty()))
            .collect();
        for edit in edits {
            formulas[edit.index] = edit.formula();
            let Cell::Text(kind) = &edit.cells[KIND] else {
                bail!("missing transaction type")
            };
            kinds[edit.index] = Some(kind.as_str());
            positions.push(edit.index);
        }
        positions.sort_unstable();
        positions.dedup();
        let helpers = grid
            .iter()
            .skip(FIRST_ENTRY)
            .map(|r| (&r[BRL_HELPER], &r[EUR_HELPER]))
            .collect::<Vec<_>>();
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                "finance-sheet-v2",
                &self.book,
                &self.tab,
                self.month,
                &grid[..FIRST_ENTRY],
                positions,
                rows,
                kinds,
                formulas,
                helpers,
            ),
        )?;
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(crate) fn fingerprint(&self) -> Result<String> {
        self.state(&self.rows, &[])
    }
}

/// The exact edits validated during preflight, including the selected source rows.
pub(crate) struct Batch<'a> {
    pub before: &'a Month,
    pub plan: &'a crate::budget::Plan,
    edits: Vec<Edit>,
}

impl<'a> Batch<'a> {
    pub(crate) fn new(before: &'a Month, plan: &'a crate::budget::Plan) -> Result<Self> {
        let edits = mapped_changes(before, &plan.rows, &plan.origins)?;
        Ok(Self {
            before,
            plan,
            edits,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.edits.len()
    }

    pub(crate) fn expected(&self) -> Result<String> {
        self.before.state(&sorted(&self.plan.rows), &self.edits)
    }

    pub(crate) fn submit(&self, book: &Workbook<'_>) -> Result<()> {
        book.submit(self.before, &self.plan.rows, &self.edits)
    }
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct Opening {
    month: NaiveDate,
    tab: u32,
    pub balances: BTreeMap<String, i64>,
}

/// A multi-month preview shares one metadata request. Writes recheck the target.
pub struct Workbook<'a> {
    config: &'a Config,
    book: String,
    tabs: BTreeMap<NaiveDate, Tab>,
}

impl<'a> Workbook<'a> {
    pub fn open(config: &'a Config) -> Result<Self> {
        let book = config.book()?;
        let tabs = config.tabs(&book)?;
        Ok(Self { config, book, tabs })
    }

    /// The first day of each available ledger month, oldest first.
    pub fn months(&self) -> Vec<NaiveDate> {
        self.tabs.keys().copied().collect()
    }

    /// Calculated balances can change even if the formula text stays the same.
    pub(crate) fn opening(&self, month: NaiveDate) -> Result<Opening> {
        let tab = self.tabs.get(&month).context("missing opening tab")?;
        let range = format!("'{}'!E11:F12", tab.title);
        let result = self.config.query(
            "get",
            &self.book,
            &[&range, "--render", "UNFORMATTED_VALUE"],
        )?;
        let mut opening = BTreeMap::new();
        for (index, currency) in ["BRL", "EUR"].iter().enumerate() {
            let row = &result["values"][index];
            ensure!(
                row[1].as_str() == Some(currency),
                "unexpected carry-in currency for {currency}"
            );
            let amount = carry_in(&row[0])
                .with_context(|| format!("invalid carry-in amount for {currency}"))?;
            opening.insert(currency.to_string(), amount);
        }
        Ok(Opening {
            month,
            tab: tab.id,
            balances: opening,
        })
    }

    pub(crate) fn opening_matches(&self, expected: Option<&Opening>) -> Result<bool> {
        match expected {
            Some(value) => Ok(self.opening(value.month)? == *value),
            None => Ok(true),
        }
    }

    pub(crate) fn verify_opening(&self, expected: Option<&Opening>) -> Result<()> {
        ensure!(
            self.opening_matches(expected)?,
            "calculated carry-in changed, request a fresh proposal"
        );
        Ok(())
    }

    /// Read a single monthly tab and retain the original cells for conflict detection.
    pub fn read(&self, month: NaiveDate) -> Result<Month> {
        let month = month.with_day(1).context("invalid calendar month")?;
        let tab = self
            .tabs
            .get(&month)
            .cloned()
            .with_context(|| format!("missing tab for {month}"))?;
        let get = |range: String, render: &str| -> Result<Value> {
            let mut result = self.config.query(
                "get",
                &self.book,
                &[&format!("'{}'!{range}", tab.title), "--render", render],
            )?;
            result
                .get_mut("values")
                .map(Value::take)
                .context("missing values in gog response")
        };
        let grid = get(format!("A{HEADER_ROW}:H"), "FORMULA")?;
        let has_formula = grid.as_array().is_some_and(|rows| {
            rows.iter()
                .skip(FIRST_ENTRY)
                .any(|r| r[AMOUNT].as_str().is_some_and(|s| s.starts_with('=')))
        });
        let calculated = if has_formula {
            let first = sheet_row(FIRST_ENTRY);
            Some(get(format!("A{first}:F"), "UNFORMATTED_VALUE")?)
        } else {
            None
        };
        parse(self.book.clone(), tab, month, grid, calculated.as_ref())
    }

    // a replacement tab can reuse the same title and contain identical cells
    fn recheck(&self, before: &Month) -> Result<Month> {
        ensure!(
            self.config.book()? == self.book
                && self.config.tabs(&self.book)?.get(&before.month) == Some(&before.tab),
            "workbook or monthly tab changed since reconciliation"
        );
        self.read(before.month)
    }

    pub(crate) fn verify_unchanged(&self, before: &Month) -> Result<()> {
        ensure!(
            self.recheck(before)? == *before,
            "monthly tab changed since reconciliation, re-read before applying"
        );
        Ok(())
    }

    /// Recheck all inputs to the approved balance with a single metadata read.
    pub(crate) fn verify_months<'m>(&self, months: impl Iterator<Item = &'m Month>) -> Result<()> {
        ensure!(
            self.config.book()? == self.book,
            "workbook changed, request a fresh proposal"
        );
        let tabs = self.config.tabs(&self.book)?;
        for before in months {
            ensure!(
                tabs.get(&before.month) == Some(&before.tab) && self.read(before.month)? == *before,
                "monthly tab changed, request a fresh proposal"
            );
        }
        Ok(())
    }

    /// Apply a checked month in one batch. The spreadsheet has no compare-and-swap
    /// operation, so re-read immediately before the batch and verify the outcome.
    pub fn apply(&self, before: &Month, after: &[Row]) -> Result<()> {
        ensure!(before.book == self.book, "month read from another workbook");
        let edits = changes(before, after)?;
        if edits.is_empty() {
            return Ok(());
        }
        self.verify_unchanged(before)?;
        self.submit(before, after, &edits)
    }

    fn submit(&self, before: &Month, after: &[Row], edits: &[Edit]) -> Result<()> {
        let batch: Vec<_> = edits.iter().map(|e| e.request(before.tab.id)).collect();
        let mut child = self
            .config
            .command(
                "batch-request",
                &self.book,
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
        let verified = self
            .recheck(before)
            .context("could not verify batch, re-read before retry")?;
        ensure!(
            verified.fingerprint()? == before.state(&sorted(after), edits)?,
            "sheet values differ after batch, inspect the month before retrying"
        );
        Ok(())
    }
}

/// Check a proposed month without writing and return the number of row edits.
pub fn validate(before: &Month, after: &[Row]) -> Result<usize> {
    Ok(changes(before, after)?.len())
}
