use super::{Daily, Note};
use crate::{
    budget::{Outlook, Review},
    notify::Markdown,
};

fn balances(message: &mut Markdown, values: &[Outlook], select: fn(&Outlook) -> i64) {
    for (i, balance) in values.iter().enumerate() {
        if i > 0 {
            message.text("  ·  ");
        }
        let cents = select(balance);
        let value = money(&balance.currency, cents);
        if cents < 0 {
            message.bold(&value);
        } else {
            message.text(&value);
        }
    }
}

fn note(value: &Note) -> String {
    match value {
        Note::Expected(name) => format!("{name} may include pending activity."),
        Note::Financed {
            currency,
            due,
            principal,
        } => format!(
            "{} financed on {}. Unlisted installments and fees are excluded.",
            money(currency, *principal),
            due.format("%-d %b %Y")
        ),
    }
}

fn blocker(issue: &Review) -> String {
    let reason = issue.reason.describe();
    let Some(date) = issue.date else {
        return reason.into();
    };
    let date = date.format("%-d %b %Y");
    if let (Some(currency), Some(amount)) = (&issue.currency, issue.amount) {
        format!("{date} · {}\n  {reason}", money(currency, amount))
    } else {
        format!("{date} · {reason}")
    }
}

fn bullets(message: &mut Markdown, items: impl ExactSizeIterator<Item = String>) {
    const LIMIT: usize = 6;
    let more = items.len().saturating_sub(LIMIT);
    for item in items.take(LIMIT) {
        message.text(&format!("\n• {item}"));
    }
    if more > 0 {
        message.text(&format!("\n… {more} more in finance daily --json."));
    }
}

impl Daily {
    pub fn telegram(&self) -> Markdown {
        let mut message = Markdown::default();
        message.bold(&format!("Finance · {}", self.date.format("%-d %b %Y")));
        if self.review.is_empty() {
            self.forecast_message(&mut message);
        } else {
            message.text("\nNo sheet changes or forecast.\n\n");
            message.bold("Check against your sheet");
            bullets(&mut message, self.review.iter().map(blocker));
        }
        message
    }

    fn forecast_message(&self, message: &mut Markdown) {
        let status = if self.applied { "Applied" } else { "Preview" };
        message.text(&format!(
            "\n{status} · {} new · {} updated",
            self.added, self.updated
        ));
        if let Some(first) = self.forecasts.first() {
            message.text("\n\n");
            message.bold("Current balance");
            message.text("\n");
            balances(message, &first.balances, |b| b.current);
            message.text("\n\n");
            message.bold("Spending room");
            for (i, forecast) in self.forecasts.iter().enumerate() {
                if i > 0 {
                    message.text("\n");
                }
                message.text(&format!(
                    "\n{} · {}\n",
                    forecast.label,
                    forecast.until.format("%-d %b %Y")
                ));
                message.text("Room  ");
                balances(message, &forecast.balances, |b| b.remaining);
                message.text("\nEnd  ");
                balances(message, &forecast.balances, |b| b.closing);
            }
        }
        if !self.notes.is_empty() {
            message.text("\n\n");
            message.bold("Notes");
            bullets(message, self.notes.iter().map(note));
        }
    }
}

fn money(currency: &str, cents: i64) -> String {
    let sign = if cents < 0 { "−" } else { "" };
    let value = cents.unsigned_abs();
    let mut whole = (value / 100).to_string();
    let mut i = whole.len();
    while i > 3 {
        i -= 3;
        whole.insert(i, ',');
    }
    let fraction = value % 100;
    match currency {
        "EUR" => format!("{sign}€{whole}.{fraction:02}"),
        "BRL" => format!("{sign}R${whole}.{fraction:02}"),
        code => format!("{sign}{code} {whole}.{fraction:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Reason;
    use crate::report::{Horizon, summary};

    #[test]
    fn formats_signed_minor_units_without_rounding() {
        assert_eq!(money("EUR", 123456), "€1,234.56");
        assert_eq!(money("BRL", -12000345), "−R$120,003.45");
        assert_eq!(money("EUR", -5), "−€0.05");
        assert_eq!(money("BRL", 0), "R$0.00");
        assert_eq!(money("USD", i64::MIN), "−USD 92,233,720,368,547,758.08");
    }

    fn sample() -> Daily {
        let date = "2026-03-22".parse().unwrap();
        let until = "2026-04-04".parse().unwrap();
        let balance = |currency: &str, current: i64, remaining: i64| Outlook {
            currency: currency.to_owned(),
            current,
            remaining,
            lowest: remaining,
            low_date: until,
            closing: current + 1000,
            expected_income: 0,
            expected_expenses: 0,
        };
        Daily {
            date,
            applied: false,
            added: 12,
            updated: 3,
            provisional: 0,
            summary: String::new(),
            review: Default::default(),
            forecasts: vec![Horizon {
                label: "Before stipend",
                until,
                balances: vec![balance("BRL", 340001, -1234), balance("EUR", 20100, 5010)],
            }],
            month: None,
            notes: vec![Note::Expected("Example Bank".into())],
        }
    }

    #[test]
    fn phone_preview_distinguishes_cash_from_room() {
        let mut daily = sample();
        let message = daily.telegram();
        assert_eq!(
            message.as_str(),
            r"*Finance · 22 Mar 2026*
Preview · 12 new · 3 updated

*Current balance*
R$3,400\.01  ·  €201\.00

*Spending room*
Before stipend · 4 Apr 2026
Room  *−R$12\.34*  ·  €50\.10
End  R$3,410\.01  ·  €211\.00

*Notes*
• Example Bank may include pending activity\."
        );
        daily.applied = true;
        daily.notes.clear();
        let message = daily.telegram();
        assert!(message.as_str().contains("\nApplied · 12 new · 3 updated"));
        assert!(!message.as_str().contains("Notes"));
    }

    fn conflict(reason: Reason, amount: Option<i64>) -> Review {
        Review {
            reason,
            date: Some("2026-03-22".parse().unwrap()),
            account: Some("private-account".into()),
            entry: amount.map(|_| "private-entry".into()),
            rule: None,
            currency: amount.map(|_| "EUR".into()),
            amount,
        }
    }

    #[test]
    fn explains_blockers_without_disclosing_references_or_provisional_matches() {
        let mut daily = sample();
        daily.provisional = 5;
        daily.review = [
            conflict(Reason::EstimateMismatch, Some(-305)),
            conflict(Reason::UnverifiedStatement, None),
            Review {
                date: None,
                ..conflict(Reason::UnassignedCardCharges, None)
            },
        ]
        .into();
        let message = daily.telegram();
        let text = message.as_str();
        assert!(text.contains("No sheet changes or forecast"));
        assert!(text.contains("22 Mar 2026 · −€3\\.05\n  estimate differs"));
        assert!(text.contains("22 Mar 2026 · statement total needs verification"));
        assert!(text.contains("unassigned pending charges"));
        for hidden in [
            "private-",
            "Current balance",
            "Spending room",
            "Preview",
            "updated",
            "bank reference",
        ] {
            assert!(!text.contains(hidden));
        }
        let json = serde_json::to_value(&daily).unwrap();
        assert!(
            json["review"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["entry"] == "private-entry"
                    && r["amount"] == -305
                    && r["reason"] == "estimate_mismatch")
        );
        assert_eq!(json["provisional"], 5);
        assert!(json.get("notes").is_none());
    }

    #[test]
    fn limits_long_lists_without_cutting_markdown_or_losing_cli_diagnostics() {
        let mut daily = sample();
        daily.review = (1..=300)
            .map(|amount| conflict(Reason::AmbiguousEstimate, Some(amount)))
            .collect();
        let message = daily.telegram();
        assert_eq!(message.as_str().matches("• ").count(), 6);
        assert!(message.as_str().contains("294 more"));
        assert!(message.as_str().chars().count() <= 4096);
        assert_eq!(daily.review.len(), 300);
    }

    #[test]
    fn shows_multiple_horizons_and_preserves_material_caveats() {
        let mut daily = sample();
        daily.forecasts.push(Horizon {
            label: "Budget end",
            until: "2026-07-31".parse().unwrap(),
            balances: vec![Outlook {
                currency: "EUR".into(),
                current: 20100,
                remaining: -205,
                lowest: -205,
                low_date: daily.date,
                closing: 35000,
                expected_income: 0,
                expected_expenses: 0,
            }],
        });
        daily.notes.push(Note::Financed {
            currency: "BRL".into(),
            due: daily.date,
            principal: 120045,
        });
        let message = daily.telegram();
        let text = message.as_str();
        assert_eq!(text.matches("Current balance").count(), 1);
        assert!(text.contains("Budget end · 31 Jul 2026\nRoom  *−€2\\.05*\nEnd  €350\\.00"));
        assert!(text.contains(r"R$1,200\.45 financed"));
        assert!(text.contains("installments and fees"));
    }

    #[test]
    fn provisional_references_stay_in_the_local_report() {
        let mut daily = sample();
        let ordinary = daily.telegram();
        daily.provisional = 5;
        daily.summary = summary(&daily);
        assert!(daily.summary.contains("without a bank reference (5)"));
        assert_eq!(ordinary.as_str(), daily.telegram().as_str());
        assert_eq!(serde_json::to_value(&daily).unwrap()["provisional"], 5);
    }
}
