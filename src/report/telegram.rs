use super::{Daily, Note};
use crate::{budget::Outlook, notify::Markdown};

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
            message.text(&format!(
                "\n{} items need review. No writes or forecast.",
                self.review.len()
            ));
        }
        if self.provisional > 0 {
            message.text(&format!(
                "\nReview transactions without a bank reference ({}).",
                self.provisional
            ));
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
                balances(message, &forecast.balances, |b| b.remaining);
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
    use crate::budget::Review;
    use crate::report::Horizon;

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
            closing: current,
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
*−R$12\.34*  ·  €50\.10

*Notes*
• Example Bank may include pending activity\."
        );
        daily.applied = true;
        daily.notes.clear();
        let message = daily.telegram();
        assert!(message.as_str().contains("\nApplied · 12 new · 3 updated"));
        assert!(!message.as_str().contains("Notes"));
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
        assert!(text.contains("Budget end · 31 Jul 2026\n*−€2\\.05*"));
        assert!(text.contains(r"R$1,200\.45 financed"));
        assert!(text.contains("installments and fees"));
        assert!(!text.contains("350"));
    }

    #[test]
    fn keeps_existing_review_counts_when_formatting_the_report() {
        let mut daily = sample();
        daily.provisional = 3;
        assert!(
            daily
                .telegram()
                .as_str()
                .contains(r"without a bank reference \(3\)")
        );
        daily.review.insert(Review {
            reason: crate::budget::Reason::UnmappedCard,
            date: Some(daily.date),
            account: None,
            entry: None,
            rule: None,
            currency: None,
            amount: None,
        });
        let message = daily.telegram();
        assert!(message.as_str().contains("need review"));
        assert!(!message.as_str().contains("Spending room"));
    }
}
