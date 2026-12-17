use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Days, Local, Months, NaiveDate};
use clap::{Parser, Subcommand};
use finance::{
    Snapshot,
    budget::{self, Budget},
    enable, pluggy, sheets,
    store::Store,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(
        long,
        env = "FINANCE_CONFIG",
        default_value = "finance.toml",
        global = true
    )]
    config: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Interactively authorize a personal Enable Banking session
    Authorize {
        #[arg(long)]
        bank: String,
        #[arg(long)]
        country: String,
        #[arg(long)]
        redirect: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Add a single planned amount in signed minor units. Defaults to preview
    Estimate {
        #[arg(long)]
        date: NaiveDate,
        #[arg(long, allow_hyphen_values = true)]
        amount: i64,
        #[arg(long)]
        currency: String,
        #[arg(long)]
        description: String,
        #[arg(long)]
        apply: bool,
    },
    /// Check current and upcoming tabs, report spending room, optionally write or send
    Daily {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        notify: bool,
    },
    /// Last refresh per source
    Connections,
    /// Refresh the local bank history without writing to Sheets
    Sync {
        #[arg(long)]
        since: Option<NaiveDate>,
    },
    /// Cached balances in minor units
    Balances,
    /// Cached entries including pending transactions
    Transactions {
        #[arg(long)]
        since: Option<NaiveDate>,
    },
    /// Card statement amounts; open selects provisional bills
    Bills {
        #[arg(long)]
        open: bool,
    },
    /// Health of the latest refresh
    Status,
    /// Compare a month with the ledger. Defaults to preview
    Reconcile {
        #[arg(long)]
        month: Option<NaiveDate>,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Project daily balances from the current bank snapshot
    Forecast {
        #[arg(long)]
        until: NaiveDate,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    database: PathBuf,
    fixture_file: Option<PathBuf>,
    enable: Option<enable::Config>,
    pluggy: Option<pluggy::Config>,
    sheets: Option<sheets::Config>,
    telegram_file: Option<PathBuf>,
    stipend_label: Option<String>,
    planning_end: Option<NaiveDate>,
    #[serde(default)]
    budget: Budget,
}
fn resolve(path: &mut PathBuf, base: &Path) {
    if path.is_relative() {
        *path = base.join(&*path);
    }
}
impl Settings {
    fn load(path: &Path) -> Result<Self> {
        let mut settings: Self =
            toml::from_str(&fs::read_to_string(path).context("cannot read Finance config")?)
                .map_err(|_| anyhow::anyhow!("invalid Finance TOML, check keys and types"))?;
        let base = path.parent().context("missing config directory")?;
        resolve(&mut settings.database, base);
        if let Some(ref mut f) = settings.fixture_file {
            resolve(f, base);
        }
        if let Some(ref mut s) = settings.sheets {
            resolve(&mut s.url_file, base);
        }
        ensure!(
            settings.fixture_file.is_none()
                || (settings.enable.is_none() && settings.pluggy.is_none()),
            "fixtures cannot be combined with online providers"
        );
        if let Some(e) = &mut settings.enable {
            resolve(&mut e.key_file, base);
        }
        if let Some(p) = &mut settings.pluggy {
            resolve(&mut p.credentials_file, base);
        }
        if let Some(t) = &mut settings.telegram_file {
            resolve(t, base);
        }
        Ok(settings)
    }
    fn fetch(&self, since: NaiveDate) -> Result<Vec<(&'static str, Snapshot)>> {
        let mut sources = Vec::new();
        if let Some(path) = &self.fixture_file {
            let fixture = serde_json::from_slice(&fs::read(path)?).context("invalid fixture")?;
            sources.push(("fixture", fixture));
        }
        if let Some(e) = &self.enable {
            sources.push(("enable", enable::fetch(e, since)?));
        }
        if let Some(p) = &self.pluggy {
            sources.push(("pluggy", pluggy::fetch(p, since)?));
        }
        ensure!(!sources.is_empty(), "no providers configured");
        Ok(sources)
    }
}
fn run(cli: &Cli) -> Result<Value> {
    let conf = Settings::load(&cli.config)?;
    let today = Local::now().date_naive();
    // serialize refreshes and sheet writes across the read-check-apply sequence
    let _guard = if matches!(
        cli.command,
        Action::Sync { .. }
            | Action::Reconcile { .. }
            | Action::Daily { .. }
            | Action::Forecast { .. }
            | Action::Estimate { .. }
    ) {
        use std::os::unix::fs::OpenOptionsExt;
        let mut path = conf.database.as_os_str().to_owned();
        path.push(".lock");
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o660)
            .open(path)
            .context("cannot open the Finance lock")?;
        file.try_lock()
            .context("another finance job is already running")?;
        Some(file)
    } else {
        None
    };
    match &cli.command {
        Action::Authorize {
            bank,
            country,
            redirect,
            output,
        } => {
            let cfg = conf
                .enable
                .as_ref()
                .context("missing [enable] configuration")?;
            enable::onboard(cfg, bank, country, redirect, output)?;
            return Ok(json!({"session_saved":true}));
        }
        Action::Estimate {
            date,
            amount,
            currency,
            description,
            apply,
        } => {
            ensure!(
                *amount != 0
                    && matches!(currency.as_str(), "EUR" | "BRL")
                    && !description.trim().is_empty(),
                "invalid estimate"
            );
            let sheet = conf
                .sheets
                .as_ref()
                .context("missing [sheets] configuration")?;
            let before = sheets::read(sheet, *date)?;
            let mut rows = before.rows.clone();
            let item = sheets::Row {
                date: *date,
                amount: *amount,
                currency: currency.clone(),
                description: description.clone(),
                estimated: true,
            };
            if rows.contains(&item) {
                return Ok(json!({"edits":0,"applied":false}));
            }
            ensure!(
                !rows.iter().any(|r| r.date == item.date
                    && r.currency == item.currency
                    && r.description == item.description),
                "similar row exists, review it first"
            );
            rows.push(item);
            let edits = sheets::validate(&before, &rows)?;
            if *apply {
                sheets::apply(sheet, &before, &rows)?;
            }
            return Ok(json!({"edits":edits,"applied":apply}));
        }
        Action::Daily { notify: true, .. } => ensure!(
            conf.telegram_file.is_some(),
            "missing Telegram configuration"
        ),
        _ => {}
    }
    if !matches!(cli.command, Action::Sync { .. }) {
        ensure!(conf.database.is_file(), "run finance sync first");
    }
    let mut store = Store::open(&conf.database)?;
    let dates = store.dates()?;
    let ready =
        store.ready()? && !dates.is_empty() && dates.values().all(|d| *d == today.to_string());
    match cli.command {
        Action::Sync { since } => {
            store.begin_sync()?;
            let since = since.unwrap_or(today - Days::new(45));
            ensure!(since <= today, "sync date is in the future");
            let sources = conf.fetch(since)?;
            store.save_all(today, since, &sources)?;
            let s = store.read()?;
            Ok(
                json!({"date":today,"sources":sources.len(),"accounts":s.accounts.len(),"entries":s.entries.len(),"bills":s.bills.len()}),
            )
        }
        Action::Daily { apply, notify } => {
            let value = if ready {
                report::daily(&conf, &mut store, today, apply)
            } else {
                bail!("data stale or last sync failed, refresh before continuing")
            }?;
            if notify {
                finance::notify::send(
                    conf.telegram_file.as_ref().unwrap(),
                    value["summary"].as_str().context("missing summary")?,
                )?;
            }
            Ok(value)
        }
        Action::Status => Ok(json!({"ready":ready,"refreshed":dates})),
        Action::Connections => Ok(Value::Array(
            dates
                .into_iter()
                .map(|(source, date)| json!({"source":source,"refreshed":date}))
                .collect(),
        )),
        Action::Balances => Ok(json!(store.read()?.accounts)),
        Action::Transactions { since } => Ok(json!(
            store
                .read()?
                .entries
                .into_iter()
                .filter(|e| since.is_none_or(|d| e.date >= d))
                .collect::<Vec<_>>()
        )),
        Action::Bills { open } => Ok(json!(
            store
                .read()?
                .bills
                .into_iter()
                .filter(|b| !open || !b.closed)
                .collect::<Vec<_>>()
        )),
        _ => {
            ensure!(
                ready,
                "data stale or last sync failed, refresh before continuing"
            );
            let sheet = conf
                .sheets
                .as_ref()
                .context("missing [sheets] configuration")?;
            let s = store.read()?;
            match cli.command {
                Action::Reconcile { month, apply, .. } => {
                    let start = month
                        .unwrap_or(today)
                        .with_day(1)
                        .context("invalid month")?;
                    let end = start
                        .checked_add_months(Months::new(1))
                        .and_then(|d| d.pred_opt())
                        .context("month out of range")?;
                    let before = sheets::read(sheet, start)?;
                    let plan = budget::plan(
                        &s,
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
                        sheets::apply(sheet, &before, &plan.rows)?;
                        store.record(&plan.matched)?;
                    }
                    Ok(
                        json!({"month":start,"applied":apply,"edits":edits,"added":plan.added,"updated":plan.updated,"review":plan.review,
                        "proposed":plan.rows.iter().filter(|r|!before.rows.contains(r)).collect::<Vec<_>>()}),
                    )
                }
                Action::Forecast { until } => {
                    let mut scenario = conf;
                    scenario.planning_end = Some(until);
                    let mut preview = report::daily(&scenario, &mut store, today, false)?;
                    ensure!(
                        preview["review"] == json!([]),
                        "forecast withheld, inspect finance daily --json for conflicts"
                    );
                    let horizon = preview["forecasts"]
                        .as_array_mut()
                        .and_then(|v| v.last_mut())
                        .context("no forecast available")?;
                    Ok(horizon["balances"].take())
                }
                _ => bail!("unexpected action"),
            }
        }
    }
}

fn display(value: &Value) {
    match value {
        Value::Array(values) => {
            for row in values {
                display(row)
            }
        }
        Value::Object(pairs) => println!(
            "{}",
            pairs
                .iter()
                .map(|(k, v)| format!(
                    "{k}={}",
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                ))
                .collect::<Vec<_>>()
                .join("  ")
        ),
        _ => println!("{value}"),
    }
}
fn main() {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(value) if cli.json => println!("{value}"),
        Ok(value) => display(&value),
        Err(e) => {
            if cli.json {
                eprintln!("{}", json!({"error":e.to_string()}));
            } else {
                eprintln!("finance: {e}");
            }
            std::process::exit(1);
        }
    }
}

mod report;
