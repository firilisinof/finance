//! Items that block automatic writes until the operator resolves them.

use crate::{Account, Bill, Entry};
use chrono::NaiveDate;
use serde::Serialize;
use std::fmt;

/// Why reconciliation stopped for one transaction, bill, card or reviewed rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A booked movement of zero cannot be written to the ledger.
    ZeroAmount,
    /// The bank description and its alias are blank.
    MissingDescription,
    /// A bank movement carries the label reserved for sheet cash.
    CashLabel,
    /// A configured transfer description lacks exactly one opposite movement.
    UnpairedTransfer,
    /// The amount or date differs from the version applied earlier.
    ChangedAfterApply,
    /// The movement was applied earlier but its confirmed row is gone.
    AppliedRowMissing,
    /// Several confirmed rows match, or the matching row is already claimed.
    AmbiguousConfirmedRow,
    /// A confirmed row with the same date and label has a different amount.
    ConflictingConfirmedRow,
    /// The only estimate with this label differs in amount, date or sign.
    EstimateMismatch,
    /// Several estimates share the label, or a row with the same amount exists.
    AmbiguousEstimate,
    /// A pending card charge has no statement month.
    UnassignedCardCharges,
    /// The provider statement total could not be verified to the cent.
    UnverifiedStatement,
    /// No `card_labels` entry maps the card to a ledger label.
    UnmappedCard,
    /// A confirmed bill payment differs from the closed statement.
    PaidAmountDiffers,
    /// The bill label matches several rows, or the statement total is not a debit.
    AmbiguousBill,
    /// A `[[budget.reviewed]]` transfer no longer matches the bank records.
    ReviewedTransferMismatch,
    /// A `[[budget.reviewed]]` receipt rule no longer matches the bank or sheet.
    ReviewedReceiptsMismatch,
    /// A `[[budget.reviewed]]` financed bill no longer matches its evidence.
    FinancedBillMismatch,
}

impl Reason {
    /// Human-readable reason without the record's identifiers.
    pub fn describe(self) -> &'static str {
        match self {
            Self::ZeroAmount => "zero amount",
            Self::MissingDescription => "missing description",
            Self::CashLabel => "bank movement uses the cash label",
            Self::UnpairedTransfer => "transfer without exactly one counterpart",
            Self::ChangedAfterApply => "changed after it was applied",
            Self::AppliedRowMissing => "applied row no longer in the sheet",
            Self::AmbiguousConfirmedRow => "ambiguous confirmed row",
            Self::ConflictingConfirmedRow => "confirmed row with another amount",
            Self::EstimateMismatch => "estimate differs",
            Self::AmbiguousEstimate => "ambiguous estimate",
            Self::UnassignedCardCharges => "card has unassigned pending charges",
            Self::UnverifiedStatement => "statement total needs verification",
            Self::UnmappedCard => "unmapped card",
            Self::PaidAmountDiffers => "paid amount differs",
            Self::AmbiguousBill => "ambiguous or empty bill",
            Self::ReviewedTransferMismatch => "reviewed transfer no longer matches",
            Self::ReviewedReceiptsMismatch => "reviewed credits no longer match",
            Self::FinancedBillMismatch => "financed statement or payment needs verification",
        }
    }
}

/// One unresolved item. Items for distinct records compare unequal, so a set of
/// reviews keeps one item per record while collapsing repeats of the same check.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Review {
    pub reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Transaction ID, for use in a `[[budget.reviewed]]` reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    /// One-based position in the full list of `[[budget.reviewed]]` rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Signed minor units.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<i64>,
}

impl Review {
    fn new(reason: Reason) -> Self {
        Self {
            reason,
            date: None,
            account: None,
            entry: None,
            rule: None,
            currency: None,
            amount: None,
        }
    }

    pub(crate) fn entry(reason: Reason, entry: &Entry, currency: &str) -> Self {
        Self {
            date: Some(entry.date),
            account: Some(entry.account.clone()),
            entry: Some(entry.id.clone()),
            currency: Some(currency.to_owned()),
            amount: Some(entry.amount),
            ..Self::new(reason)
        }
    }

    pub(crate) fn bill(reason: Reason, bill: &Bill) -> Self {
        Self {
            date: Some(bill.due),
            account: Some(bill.account.clone()),
            ..Self::new(reason)
        }
    }

    pub(crate) fn card(reason: Reason, card: &Account) -> Self {
        Self {
            account: Some(card.id.clone()),
            ..Self::new(reason)
        }
    }

    pub(crate) fn rule(reason: Reason, date: NaiveDate, currency: &str, index: usize) -> Self {
        Self {
            date: Some(date),
            currency: Some(currency.to_owned()),
            rule: Some(index + 1),
            ..Self::new(reason)
        }
    }
}

impl fmt::Display for Review {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(date) = self.date {
            write!(f, "{date} ")?;
        }
        if let (Some(currency), Some(amount)) = (&self.currency, self.amount) {
            write!(f, "{currency} {amount} ")?;
        }
        f.write_str(self.reason.describe())
    }
}
