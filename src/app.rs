//! Use cases behind the CLI commands. Each takes the current date explicitly, so
//! callers and tests decide which day it is.

use crate::{
    budget::{self, Outlook},
    config::Settings,
    report::{self, Options},
    sheets::{self, Row, Workbook},
    store::Store,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Days, Months, NaiveDate};
use serde::Serialize;
use std::{collections::BTreeMap, fs::File, os::unix::fs::OpenOptionsExt, path::Path};

/// Default overlap with the previous import, long enough for late bookings.
pub const SYNC_OVERLAP_DAYS: u64 = 45;

/// Exclusive advisory lock that serializes refreshes and sheet writes across the
/// read-check-apply sequence. Released when dropped.
pub struct JobLock {
    _file: File,
}

impl JobLock {
    pub fn acquire(database: &Path) -> Result<Self> {
        let mut path = database.as_os_str().to_owned();
        path.push(".lock");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o660)
            .open(path)
            .context("cannot open the Finance lock")?;
        file.try_lock()
            .context("another finance job is already running")?;
        Ok(Self { _file: file })
    }
}

/// Whether the cached bank data can drive reconciliation today.
#[derive(Debug, Serialize)]
pub struct Freshness {
    /// The last sync completed and every source refreshed today.
    pub ready: bool,
    pub refreshed: BTreeMap<String, String>,
}

pub fn freshness(store: &Store, today: NaiveDate) -> Result<Freshness> {
    let refreshed = store.dates()?;
    let today = today.to_string();
    Ok(Freshness {
        ready: store.ready()? && !refreshed.is_empty() && refreshed.values().all(|d| *d == today),
        refreshed,
    })
}

pub fn require_fresh(store: &Store, today: NaiveDate) -> Result<()> {
    ensure!(
        freshness(store, today)?.ready,
        "data stale or last sync failed, refresh before continuing"
    );
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Synced {
    pub date: NaiveDate,
    pub sources: usize,
    pub accounts: usize,
    pub entries: usize,
    pub bills: usize,
}

/// Refresh every provider. A failure leaves the cached history but marks it not ready.
pub fn sync(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    since: Option<NaiveDate>,
) -> Result<Synced> {
    let since = since.unwrap_or(today - Days::new(SYNC_OVERLAP_DAYS));
    ensure!(since <= today, "sync date is in the future");
    store.begin_sync()?;
    let sources = conf.fetch(since)?;
    store.save_all(today, since, &sources)?;
    let s = store.read()?;
    Ok(Synced {
        date: today,
        sources: sources.len(),
        accounts: s.accounts.len(),
        entries: s.entries.len(),
        bills: s.bills.len(),
    })
}

#[derive(Debug, Serialize)]
pub struct Reconciliation {
    pub month: NaiveDate,
    pub applied: bool,
    pub edits: usize,
    pub added: usize,
    pub updated: usize,
    pub review: Vec<budget::Review>,
    /// Rows that differ from the sheet.
    pub proposed: Vec<Row>,
}

/// Compare one month with the bank history. Writing requires an empty review.
pub fn reconcile(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    month: Option<NaiveDate>,
    apply: bool,
) -> Result<Reconciliation> {
    ensure!(
        !apply || !conf.require_agent,
        "agent decisions required, use finance execute"
    );
    require_fresh(store, today)?;
    let start = month
        .unwrap_or(today)
        .with_day(1)
        .context("invalid month")?;
    let end = start
        .checked_add_months(Months::new(1))
        .and_then(|d| d.pred_opt())
        .context("month out of range")?;
    let book = Workbook::open(conf.sheets()?)?;
    let before = book.read(start)?;
    let plan = budget::plan(
        &store.read()?,
        &before.rows,
        &conf.budget,
        start,
        end,
        &store.history()?,
    )?;
    let edits = sheets::validate(&before, &plan.rows)?;
    if apply {
        ensure!(
            plan.review.is_empty(),
            "review outstanding conflicts with reconcile --dry-run before applying"
        );
        book.apply(&before, &plan.rows)?;
        store.record(&plan)?;
    }
    Ok(Reconciliation {
        month: start,
        applied: apply,
        edits,
        added: plan.added,
        updated: plan.updated,
        proposed: plan
            .rows
            .iter()
            .filter(|r| !before.rows.contains(r))
            .cloned()
            .collect(),
        review: plan.review,
    })
}

#[derive(Debug, Serialize)]
pub struct Estimated {
    pub edits: usize,
    pub applied: bool,
}

/// Add one planned row. An identical row is a no-op, and a row with the same
/// date, currency and description must be reviewed by hand.
pub fn estimate(sheet: &sheets::Config, item: Row, apply: bool) -> Result<Estimated> {
    ensure!(
        item.estimated
            && item.amount != 0
            && matches!(item.currency.as_str(), "EUR" | "BRL")
            && !item.description.trim().is_empty(),
        "invalid estimate"
    );
    let book = Workbook::open(sheet)?;
    let before = book.read(item.date)?;
    if before.rows.contains(&item) {
        return Ok(Estimated {
            edits: 0,
            applied: false,
        });
    }
    if before.rows.iter().any(|r| {
        r.date == item.date && r.currency == item.currency && r.description == item.description
    }) {
        bail!("similar row exists, review it first");
    }
    let mut rows = before.rows.clone();
    rows.push(item);
    let edits = sheets::validate(&before, &rows)?;
    if apply {
        book.apply(&before, &rows)?;
    }
    Ok(Estimated {
        edits,
        applied: apply,
    })
}

/// Balances at `until`, withheld while any item needs review.
pub fn forecast(
    conf: &Settings,
    store: &mut Store,
    today: NaiveDate,
    until: NaiveDate,
) -> Result<Vec<Outlook>> {
    let preview = report::daily(
        conf,
        store,
        today,
        Options {
            apply: false,
            until: Some(until),
        },
    )?;
    ensure!(
        preview.review.is_empty(),
        "forecast withheld, inspect finance daily --json for conflicts"
    );
    let horizon = preview
        .forecasts
        .into_iter()
        .last()
        .context("no forecast available")?;
    Ok(horizon.balances)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Account, Kind, Snapshot};

    #[test]
    fn freshness_requires_a_completed_sync_today_for_every_source() -> Result<()> {
        let mut store = Store::open(":memory:".as_ref())?;
        let today: NaiveDate = "2026-03-02".parse()?;
        assert!(!freshness(&store, today)?.ready);
        let snapshot = Snapshot {
            accounts: vec![Account {
                id: "a".into(),
                name: "Bank".into(),
                currency: "EUR".into(),
                kind: Kind::Bank,
                balance: 0,
                expected_balance: false,
            }],
            ..Snapshot::default()
        };
        store.save_all(today, today, &[("fixture", snapshot)])?;
        assert!(freshness(&store, today)?.ready);
        assert!(!freshness(&store, today.succ_opt().unwrap())?.ready);
        store.begin_sync()?;
        assert!(require_fresh(&store, today).is_err());
        Ok(())
    }

    #[test]
    fn a_second_job_cannot_take_the_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("book.sqlite");
        let first = JobLock::acquire(&database)?;
        assert!(JobLock::acquire(&database).is_err());
        drop(first);
        JobLock::acquire(&database)?;
        Ok(())
    }

    #[test]
    fn invalid_estimates_fail_before_reading_the_sheet() {
        let sheet = sheets::Config {
            account: "a@example.org".into(),
            url_file: "/nonexistent/url".into(),
            gog: "/nonexistent/gog".into(),
        };
        let row = Row {
            date: "2026-03-01".parse().unwrap(),
            description: "Hotel".into(),
            amount: -100,
            currency: "USD".into(),
            estimated: true,
        };
        let error = estimate(&sheet, row, false).unwrap_err();
        assert_eq!(error.to_string(), "invalid estimate");
    }
}
