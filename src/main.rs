use anyhow::{Context, Result, bail, ensure};
use chrono::{Days, Local, NaiveDate};
use clap::{Parser, Subcommand};
use finance::{Snapshot, budget::Budget, sheets, store::Store};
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
    sheets: Option<sheets::Config>,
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
        Ok(settings)
    }
    fn fetch(&self, _since: NaiveDate) -> Result<Vec<(&'static str, Snapshot)>> {
        let mut sources = Vec::new();
        if let Some(path) = &self.fixture_file {
            let fixture = serde_json::from_slice(&fs::read(path)?).context("invalid fixture")?;
            sources.push(("fixture", fixture));
        }
        ensure!(!sources.is_empty(), "no providers configured");
        Ok(sources)
    }
}
fn run(cli: &Cli) -> Result<Value> {
    let conf = Settings::load(&cli.config)?;
    let today = Local::now().date_naive();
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
            let _ = &conf.budget;
            bail!("no ledger configured")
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
