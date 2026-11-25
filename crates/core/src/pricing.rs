use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tariff {
    pub effective_at_ms: i64,
    pub microcurrency_per_kwh: i64,
    pub currency: String,
}

/// ISO 4217 codes and display names from iso-codes. See docs/licenses/iso-codes.md.
pub fn currencies() -> impl Iterator<Item = (&'static str, &'static str)> {
    include_str!("currencies.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
}

/// Parse a nonnegative ASCII decimal scaled by `10^max_fraction`.
pub fn parse_scaled_decimal(
    value: &str,
    max_fraction: u32,
    max_whole: i64,
    label: &str,
) -> Result<i64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    ensure!(
        !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.len() <= max_fraction as usize
            && fraction.bytes().all(|b| b.is_ascii_digit()),
        "{label} must be a nonnegative decimal with at most {max_fraction} fractional digits"
    );
    let whole: i64 = whole.parse()?;
    ensure!(whole <= max_whole, "{label} exceeds supported range");
    let frac: i64 = if fraction.is_empty() {
        0
    } else {
        fraction.parse()?
    };
    let scale = 10_i64.pow(max_fraction);
    Ok(whole * scale + frac * 10_i64.pow(max_fraction - fraction.len() as u32))
}

pub fn parse_price(price: &str) -> Result<i64> {
    parse_scaled_decimal(price, 6, 1_000_000, "price")
}
