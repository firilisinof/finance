use anyhow::{Context, Result, ensure};
use chrono::{Local, NaiveDate};
use clap::{Parser, Subcommand};
use finance::{
    app::{self, JobLock},
    config::Settings,
    enable, notify,
    report::{self, Options},
    sheets::Row,
    store::Store,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::PathBuf, process::ExitCode};

/// The command finished and printed its result, but the notification failed.
const EXIT_UNDELIVERED: u8 = 3;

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

impl Action {
    /// Commands that refresh the history or may write to the sheet.
    fn exclusive(&self) -> bool {
        matches!(
            self,
            Self::Sync { .. }
                | Self::Reconcile { .. }
                | Self::Daily { .. }
                | Self::Forecast { .. }
                | Self::Estimate { .. }
        )
    }
}

/// A printable result and, for a completed daily run, a failed delivery.
struct Outcome {
    value: Value,
    undelivered: Option<anyhow::Error>,
}

impl Outcome {
    fn of(value: impl Serialize) -> Result<Self> {
        Ok(Self {
            value: serde_json::to_value(value)?,
            undelivered: None,
        })
    }
}

/// Open the history. Only a sync may create it.
fn open_store(conf: &Settings, create: bool) -> Result<Store> {
    ensure!(create || conf.database.is_file(), "run finance sync first");
    Store::open(&conf.database)
}

fn run(cli: &Cli) -> Result<Outcome> {
    let conf = Settings::load(&cli.config)?;
    let today = Local::now().date_naive();
    let _lock = cli
        .command
        .exclusive()
        .then(|| JobLock::acquire(&conf.database))
        .transpose()?;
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
            Outcome::of(json!({"session_saved":true}))
        }
        Action::Estimate {
            date,
            amount,
            currency,
            description,
            apply,
        } => {
            let item = Row {
                date: *date,
                amount: *amount,
                currency: currency.clone(),
                description: description.clone(),
                estimated: true,
            };
            Outcome::of(app::estimate(conf.sheets()?, item, *apply)?)
        }
        Action::Sync { since } => {
            let mut store = open_store(&conf, true)?;
            Outcome::of(app::sync(&conf, &mut store, today, *since)?)
        }
        Action::Daily { apply, notify } => {
            let telegram = match notify {
                true => Some(
                    conf.telegram_file
                        .as_deref()
                        .context("missing Telegram configuration")?,
                ),
                false => None,
            };
            let mut store = open_store(&conf, false)?;
            app::require_fresh(&store, today)?;
            let options = Options {
                apply: *apply,
                until: None,
            };
            let daily = report::daily(&conf, &mut store, today, options)?;
            let mut outcome = Outcome::of(&daily)?;
            if let Some(path) = telegram {
                outcome.undelivered = notify::send(path, &daily.summary).err();
            }
            Ok(outcome)
        }
        Action::Status => Outcome::of(app::freshness(&open_store(&conf, false)?, today)?),
        Action::Connections => {
            let dates = open_store(&conf, false)?.dates()?;
            Outcome::of(
                dates
                    .into_iter()
                    .map(|(source, date)| json!({"source":source,"refreshed":date}))
                    .collect::<Vec<_>>(),
            )
        }
        Action::Balances => Outcome::of(open_store(&conf, false)?.read()?.accounts),
        Action::Transactions { since } => {
            let mut entries = open_store(&conf, false)?.read()?.entries;
            entries.retain(|e| since.is_none_or(|d| e.date >= d));
            Outcome::of(entries)
        }
        Action::Bills { open } => {
            let mut bills = open_store(&conf, false)?.read()?.bills;
            bills.retain(|b| !open || !b.closed);
            Outcome::of(bills)
        }
        Action::Reconcile { month, apply, .. } => {
            let mut store = open_store(&conf, false)?;
            Outcome::of(app::reconcile(&conf, &mut store, today, *month, *apply)?)
        }
        Action::Forecast { until } => {
            let mut store = open_store(&conf, false)?;
            Outcome::of(app::forecast(&conf, &mut store, today, *until)?)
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

fn report_error(json: bool, error: &anyhow::Error) {
    if json {
        eprintln!("{}", json!({"error":error.to_string()}));
    } else {
        eprintln!("finance: {error}");
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(outcome) => {
            if cli.json {
                println!("{}", outcome.value);
            } else {
                display(&outcome.value);
            }
            match outcome.undelivered {
                None => ExitCode::SUCCESS,
                Some(error) => {
                    report_error(cli.json, &error);
                    ExitCode::from(EXIT_UNDELIVERED)
                }
            }
        }
        Err(error) => {
            report_error(cli.json, &error);
            ExitCode::FAILURE
        }
    }
}
