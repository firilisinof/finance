//! Bank imports and monthly budget reconciliation.
//!
//! Providers ([`enable`], [`pluggy`]) produce a [`Snapshot`] that [`store`] keeps
//! in SQLite. [`budget`] plans ledger rows from that history, [`sheets`] reads and
//! writes the Google Sheets ledger, and [`report`] and [`app`] combine them into
//! the use cases that the CLI exposes.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

pub mod app;
pub mod budget;
pub mod config;
pub mod enable;
mod http;
pub mod notify;
pub mod pluggy;
pub mod report;
pub mod sheets;
pub mod store;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Bank,
    Card,
}

/// Stable, namespaced account ID. All amounts are signed minor units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub currency: String,
    pub kind: Kind,
    pub balance: i64,
    #[serde(default)]
    pub expected_balance: bool,
}

/// Positive for inflows, negative for spending. IDs are unique per account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub account: String,
    pub date: NaiveDate,
    pub description: String,
    pub amount: i64,
    pub pending: bool,
    /// Expected card invoice month in YYYY-MM, if available.
    pub bill_month: Option<String>,
}

impl Entry {
    /// Prefix of IDs derived from booking details when the bank omits its reference.
    /// Banks may assign the reference later, so these IDs are not stable.
    pub const PROVISIONAL: &'static str = "provisional:";

    pub fn is_provisional(&self) -> bool {
        self.id.starts_with(Self::PROVISIONAL)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bill {
    pub account: String,
    pub due: NaiveDate,
    pub amount: i64,
    pub closed: bool,
    #[serde(default)]
    pub needs_review: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub accounts: Vec<Account>,
    pub entries: Vec<Entry>,
    pub bills: Vec<Bill>,
}
