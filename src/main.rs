mod runner;

use anyhow::{Context, Result, ensure};
use chrono::{Local, NaiveDate};
use clap::{Parser, Subcommand};
use finance::{
    app::{self, JobLock},
    config::Settings,
    enable, notify,
    report::{self, Options, agent},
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
    /// Read the last saved report without starting a new review
    Review,
    /// Ask Codex to review the current proposal. Defaults to preview
    Agent {
        /// Private operator guidance to include with the proposal
        #[arg(long, env = "FINANCE_AGENT_CONTEXT", hide_env_values = true)]
        context: Option<PathBuf>,
        /// Review just one past month and check today's balances
        #[arg(long, conflicts_with = "notify")]
        review_month: Option<NaiveDate>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        notify: bool,
    },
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
    /// Emit private evidence and suggested changes for an agent to review
    Propose {
        /// Inspect conflicts for a single month outside the daily review window
        #[arg(long)]
        month: Option<NaiveDate>,
        /// Review just one past month and check its effect on today's balances
        #[arg(long, conflicts_with = "month")]
        review_month: Option<NaiveDate>,
    },
    /// Inspect or finish an interrupted sheet batch without resending it
    Recover {
        /// First day of the affected month, required for multiple pending batches
        #[arg(long)]
        month: Option<NaiveDate>,
        /// Attest that the remote request has finished before clearing an unchanged tab
        #[arg(long, requires = "apply")]
        confirm_finished: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Reopen a conflicting saved match for fresh review without editing the workbook
    ReopenMatch {
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        month: NaiveDate,
        /// Zero-based index in this month's saved_conflicts array
        #[arg(long)]
        conflict: usize,
        #[arg(long)]
        apply: bool,
    },
    /// Check agent input and preview it unless --apply is given
    Execute {
        /// JSON file, or - for standard input
        #[arg(long, required_unless_present = "cash")]
        decisions: Option<PathBuf>,
        /// Read one explicitly user-reported cash expense from standard input
        #[arg(long, conflicts_with_all = ["decisions", "review_month", "notify"])]
        cash: bool,
        /// Select the same historical scope as propose --review-month
        #[arg(long, conflicts_with = "notify")]
        review_month: Option<NaiveDate>,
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
                | Self::Agent { .. }
                | Self::Propose { .. }
                | Self::ReopenMatch { .. }
                | Self::Recover { .. }
                | Self::Execute { .. }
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

fn read_decisions(decisions: &std::path::Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let reader: Box<dyn Read> = if decisions.as_os_str() == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(std::fs::File::open(decisions).context("cannot open agent decisions")?)
    };
    const LIMIT: u64 = 1024 * 1024;
    let mut input = vec![];
    reader
        .take(LIMIT + 1)
        .read_to_end(&mut input)
        .context("cannot read agent decisions")?;
    ensure!(input.len() as u64 <= LIMIT, "agent response exceeds 1 MiB");
    Ok(input)
}

fn run(cli: &Cli) -> Result<Outcome> {
    // a slow or stalled producer must not hold up the scheduled import
    let input = match &cli.command {
        Action::Agent {
            context,
            review_month,
            notify,
            ..
        } => {
            let proposal = {
                let conf = Settings::load(&cli.config)?;
                ensure!(
                    !notify || conf.telegram_file.is_some(),
                    "missing Telegram configuration"
                );
                let _lock = JobLock::acquire(&conf.database)?;
                agent::propose(
                    &conf,
                    &open_store(&conf, false)?,
                    Local::now().date_naive(),
                    *review_month,
                )?
            };
            // Release the lock during inference. Reload the config and the evidence below.
            runner::review(&proposal, context.as_deref())?
        }
        Action::Execute { decisions, .. } => read_decisions(
            decisions
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("-")),
        )?,
        _ => vec![],
    };
    let conf = Settings::load(&cli.config)?;
    let _lock = cli
        .command
        .exclusive()
        .then(|| JobLock::acquire(&conf.database))
        .transpose()?;
    let today = Local::now().date_naive();
    match &cli.command {
        Action::Review => Outcome::of(runner::saved(&conf.database)?),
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
            ensure!(
                !*apply || !conf.require_agent,
                "direct writes disabled in agent mode"
            );
            if *apply && conf.database.is_file() {
                open_store(&conf, false)?.require_settled(*date)?;
            }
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
            let options = Options {
                apply: *apply,
                until: None,
            };
            let daily = report::daily(&conf, &mut store, today, options)?;
            let mut outcome = Outcome::of(&daily)?;
            if let Some(path) = telegram {
                outcome.undelivered = notify::send_markdown(path, &daily.telegram()).err();
            }
            Ok(outcome)
        }
        Action::Propose {
            month,
            review_month,
        } => {
            ensure!(
                cli.json,
                "use finance propose --json and protect its output"
            );
            let store = open_store(&conf, false)?;
            Outcome::of(match month {
                Some(date) => agent::inspect(&conf, &store, today, *date)?,
                None => agent::propose(&conf, &store, today, *review_month)?,
            })
        }
        Action::Recover {
            month,
            apply,
            confirm_finished,
        } => Outcome::of(app::recover(
            &conf,
            &mut open_store(&conf, false)?,
            *month,
            *apply,
            *confirm_finished,
        )?),
        Action::ReopenMatch {
            snapshot,
            month,
            conflict,
            apply,
        } => Outcome::of(agent::reopen(
            &conf,
            &mut open_store(&conf, false)?,
            today,
            snapshot,
            *month,
            *conflict,
            *apply,
        )?),
        Action::Execute {
            cash: true, apply, ..
        } => Outcome::of(app::cash_expense(
            &conf,
            &mut open_store(&conf, false)?,
            today,
            &input,
            *apply,
        )?),
        Action::Agent {
            apply,
            notify,
            review_month,
            ..
        }
        | Action::Execute {
            apply,
            notify,
            review_month,
            ..
        } => {
            let telegram = if *notify {
                Some(
                    conf.telegram_file
                        .as_deref()
                        .context("missing Telegram configuration")?,
                )
            } else {
                None
            };
            let result = agent::execute(
                &conf,
                &mut open_store(&conf, false)?,
                today,
                *review_month,
                &input,
                *apply,
            )?;
            match result {
                agent::Outcome::Reviewed {
                    report: daily,
                    changes,
                    difference,
                } => {
                    let mut outcome = Outcome::of(&daily)?;
                    outcome.value["changes"] = Value::Array(changes);
                    outcome.value["difference_after"] = serde_json::to_value(difference)?;
                    if let Some(path) = telegram {
                        outcome.undelivered = notify::send_markdown(path, &daily.telegram()).err();
                    }
                    Ok(outcome)
                }
                agent::Outcome::Deferred(question) => {
                    let summary = "Finance needs clarification. Check the private review. No changes were made.";
                    let mut outcome = Outcome::of(
                        json!({"date":today,"applied":false,"summary":summary,
                        "question":question,"review":[{"reason":"agent_deferred"}],"added":0,"updated":0,"forecasts":[],"month":null}),
                    )?;
                    if let Some(path) = telegram {
                        outcome.undelivered = notify::send(path, summary).err();
                    }
                    Ok(outcome)
                }
            }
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

fn display(command: &Action, value: &Value) {
    if matches!(command, Action::Review | Action::Agent { .. }) {
        return runner::display(value);
    }
    let daily_report = matches!(
        command,
        Action::Daily { .. } | Action::Execute { cash: false, .. }
    );
    match value {
        Value::Array(values) => {
            for row in values {
                display(command, row)
            }
        }
        Value::Object(pairs) => println!(
            "{}",
            pairs
                .iter()
                .filter(|(key, _)| !daily_report || *key != "month")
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
                display(&cli.command, &outcome.value);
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
