//! Enable Banking personal account access.
use anyhow::{Result, ensure};

fn minor(value: &str) -> Result<i64> {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    ensure!(
        digits(whole) && digits(fraction) && fraction.bytes().skip(2).all(|b| b == b'0'),
        "invalid Enable Banking amount"
    );
    let sign = if value.starts_with('-') { "-" } else { "" };
    let cents = &fraction[..fraction.len().min(2)];
    format!("{sign}{whole}{cents:0<2}")
        .parse()
        .map_err(|_| anyhow::anyhow!("Enable Banking amount out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_minor_units_without_rounding() {
        for (text, cents) in [
            ("0", 0),
            ("1.2", 120),
            ("-42.32", -4232),
            ("90071992547409.91", 9007199254740991),
            ("1.0200", 102),
        ] {
            assert_eq!(minor(text).unwrap(), cents);
        }
        for invalid in ["", "+2", "1.001", "0.", "1e2", ".1", "92233720368547758.08"] {
            assert!(minor(invalid).is_err());
        }
    }
}
