use anyhow::{Context, Result, bail, ensure};
use chrono::{NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use std::{ffi::CStr, sync::OnceLock};

#[derive(Clone)]
pub struct Locale {
    pub date_format: String,
    pub decimal: String,
    pub months: Vec<String>,
    pub weekdays: Vec<String>,
}

/// Process-wide cached system locale (avoids repeated `newlocale`/`freelocale` calls).
pub fn current() -> &'static Locale {
    static LOCALE: OnceLock<Locale> = OnceLock::new();
    LOCALE.get_or_init(Locale::system)
}

// A private locale reads LC_ALL / LC_TIME / LC_NUMERIC without changing process-global locale.
fn locale_item(category_mask: i32, item: libc::nl_item) -> String {
    unsafe {
        let locale = libc::newlocale(category_mask, c"".as_ptr(), std::ptr::null_mut());
        let locale = if locale.is_null() {
            libc::newlocale(category_mask, c"C".as_ptr(), std::ptr::null_mut())
        } else {
            locale
        };
        if locale.is_null() {
            return String::new();
        }
        let value = CStr::from_ptr(libc::nl_langinfo_l(item, locale))
            .to_string_lossy()
            .into_owned();
        libc::freelocale(locale);
        value
    }
}

impl Locale {
    pub fn system() -> Self {
        let format = locale_item(libc::LC_TIME_MASK, libc::D_FMT)
            .replace("%D", "%m/%d/%Y")
            .replace("%F", "%Y-%m-%d")
            .replace("%O", "%")
            .replace("%E", "%")
            .replace("%y", "%Y")
            .replace("%e", "%d");
        // Numeric day/month/year fields form an editable mask, including locale separators.
        let remainder = format.replace("%Y", "").replace("%m", "").replace("%d", "");
        let date_format =
            if ["%Y", "%m", "%d"].iter().all(|p| format.contains(p)) && !remainder.contains('%') {
                format
            } else {
                "%Y-%m-%d".into()
            };
        let decimal = locale_item(libc::LC_NUMERIC_MASK, libc::RADIXCHAR);
        Self {
            date_format,
            decimal: if decimal.is_empty() {
                ".".into()
            } else {
                decimal
            },
            months: (0..12)
                .map(|i| locale_item(libc::LC_TIME_MASK, libc::MON_1 + i))
                .collect(),
            weekdays: (0..7)
                .map(|i| locale_item(libc::LC_TIME_MASK, libc::ABDAY_1 + i))
                .collect(),
        }
    }

    pub fn mask(&self, with_time: bool) -> String {
        let date = self
            .date_format
            .replace("%Y", "YYYY")
            .replace("%m", "MM")
            .replace("%d", "DD");
        if with_time {
            format!("{date} HH:mm")
        } else {
            date
        }
    }

    pub fn date(&self, date: NaiveDate) -> String {
        date.format(&self.date_format).to_string()
    }

    pub fn instant(&self, at: i64, zone: Tz, with_time: bool) -> Result<String> {
        let date = zone
            .timestamp_millis_opt(at)
            .single()
            .context("Invalid date")?;
        Ok(if with_time {
            format!("{} {}", self.date(date.date_naive()), date.format("%H:%M"))
        } else {
            self.date(date.date_naive())
        })
    }

    pub fn parse_date(&self, value: &str) -> Result<NaiveDate> {
        NaiveDate::parse_from_str(value.trim(), &self.date_format)
            .with_context(|| format!("Enter a valid date as {}.", self.mask(false)))
    }

    pub fn parse_datetime(&self, value: &str, zone: Tz) -> Result<i64> {
        let local =
            NaiveDateTime::parse_from_str(value.trim(), &format!("{} %H:%M", self.date_format))
                .with_context(|| format!("Enter a valid date and time as {}.", self.mask(true)))?;
        match zone.from_local_datetime(&local) {
            chrono::LocalResult::Single(at) => Ok(at.timestamp_millis()),
            chrono::LocalResult::None => bail!(
                "This time does not exist in {zone} because the clocks change. Choose another time."
            ),
            chrono::LocalResult::Ambiguous(_, _) => bail!(
                "This time occurs twice in {zone} because the clocks change. Choose an unambiguous time."
            ),
        }
    }

    pub fn number(&self, value: f64, precision: usize) -> String {
        format!("{value:.precision$}").replace('.', &self.decimal)
    }

    pub fn price_input(&self, micros: i64) -> String {
        format!(
            "{}{}{:06}",
            micros / 1_000_000,
            self.decimal,
            micros % 1_000_000
        )
    }

    pub fn parse_price(&self, value: &str) -> Result<i64> {
        if self.decimal != "." {
            ensure!(
                !value.contains('.'),
                "Use {} as the decimal separator, without grouping.",
                self.decimal
            );
        }
        railwatch_core::pricing::parse_price(&value.trim().replace(&self.decimal, "."))
    }

    pub fn parse_amperes_ma(&self, value: &str) -> Result<u16> {
        if self.decimal != "." {
            ensure!(
                !value.contains('.'),
                "Use {} as the decimal separator, without grouping.",
                self.decimal
            );
        }
        railwatch_core::cooling::parse_amperes_ma(&value.trim().replace(&self.decimal, "."))
    }

    pub fn period(&self, raw: &str) -> String {
        if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
            return self.date(date);
        }
        if let Ok(date) = chrono::DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M%:z") {
            return format!(
                "{} {}",
                self.date(date.date_naive()),
                date.format("%H:%M %:z")
            );
        }
        if let Ok(date) = NaiveDate::parse_from_str(&format!("{raw}-1"), "%G-W%V-%u") {
            return format!("Week of {}", self.date(date));
        }
        if let Ok(date) = NaiveDate::parse_from_str(&format!("{raw}-01"), "%Y-%m-%d") {
            use chrono::Datelike;
            return format!("{} {}", self.months[date.month0() as usize], date.year());
        }
        raw.into()
    }

    /// Insert separators while keeping the caret beside the edited digits, including mid-field edits.
    pub fn mask_input(
        &self,
        input: &str,
        cursor: usize,
        previous: &str,
        with_time: bool,
    ) -> (String, usize) {
        let pattern = self.mask(with_time);
        let slots = pattern
            .chars()
            .filter(|c| matches!(c, 'Y' | 'M' | 'D' | 'H' | 'm'))
            .count();
        let mut digits: Vec<char> = input
            .chars()
            .filter(char::is_ascii_digit)
            .take(slots)
            .collect();
        let mut before = input
            .char_indices()
            .filter(|(i, c)| *i < cursor && c.is_ascii_digit())
            .count()
            .min(digits.len());
        let old_digits: Vec<char> = previous.chars().filter(char::is_ascii_digit).collect();
        if input.len() < previous.len() && digits == old_digits && before > 0 {
            digits.remove(before - 1);
            before -= 1;
        }
        let mut result = String::new();
        let mut used = 0;
        let mut caret = 0;
        for c in pattern.chars() {
            if used == digits.len() {
                break;
            }
            if matches!(c, 'Y' | 'M' | 'D' | 'H' | 'm') {
                result.push(digits[used]);
                used += 1;
                if used <= before {
                    caret = result.len();
                }
            } else {
                result.push(c);
            }
        }
        (result, caret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn locale() -> Locale {
        Locale {
            date_format: "%d/%m/%Y".into(),
            decimal: ",".into(),
            months: vec![],
            weekdays: vec![],
        }
    }
    #[test]
    fn localized_inputs_preserve_dates_prices_and_caret() {
        let l = locale();
        assert_eq!(
            l.parse_date("14/09/2026").unwrap().to_string(),
            "2026-09-14"
        );
        assert_eq!(
            l.period("2026-09-14T01:00-03:00"),
            "14/09/2026 01:00 -03:00"
        );
        assert_eq!(l.period("2026-W38"), "Week of 14/09/2026");
        assert!(l.parse_date("31/02/2026").is_err());
        assert!(l.parse_date("14/09/2026 12:00").is_err());
        assert_eq!(l.parse_price("1,165000").unwrap(), 1_165_000);
        assert_eq!(l.parse_price(&l.price_input(1_234_567)).unwrap(), 1_234_567);
        assert!(l.parse_price("1.165").is_err());
        assert_eq!(l.parse_amperes_ma("12,5").unwrap(), 12_500);
        assert_eq!(l.parse_amperes_ma("5,500").unwrap(), 5_500);
        let bad_amps = l.parse_amperes_ma("abc").unwrap_err().to_string();
        assert!(bad_amps.contains("Current") && !bad_amps.contains("price"));
        let huge_amps = l.parse_amperes_ma("99999").unwrap_err().to_string();
        assert!(huge_amps.contains("range"));
        assert_eq!(
            l.mask_input("140920261230", 12, "", true),
            ("14/09/2026 12:30".into(), 16)
        );
        assert_eq!(l.mask_input("14/109/2026", 4, "14/09/2026", false).1, 4);
        assert_eq!(l.mask_input("140", 3, "14/0", false), ("14".into(), 2));
        let zone: Tz = "America/New_York".parse().unwrap();
        assert!(l.parse_datetime("08/03/2026 02:30", zone).is_err());
        assert!(l.parse_datetime("01/11/2026 01:30", zone).is_err());
        let zone = "America/Sao_Paulo".parse().unwrap();
        let at = l.parse_datetime("14/09/2026 12:30", zone).unwrap();
        assert_eq!(l.instant(at, zone, true).unwrap(), "14/09/2026 12:30");
    }
}
