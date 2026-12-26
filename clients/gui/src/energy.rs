use crate::{Action, App, EnergyRow, MaskedText, TariffRow, localization, queue_action, strings};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate, TimeZone, Timelike};
use chrono_tz::Tz;
use railwatch_client::{Connection, EnergyReply, TariffsReply};
use railwatch_core::{
    model::Snapshot,
    pricing::{Tariff, currencies},
};
use serde_json::json;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::sync::mpsc;

pub use localization::current as locale;

/// Keep only the request and its freshness, never a second copy of the result rows.
struct SelectedRange {
    from: i64,
    to: i64,
    zone: String,
    period: &'static str,
    dirty: bool,
}

impl SelectedRange {
    fn load(&mut self, monitor: &mut Connection, device: &str) -> Result<EnergyReply> {
        let reply = monitor.call_typed(
            "Energy",
            json!({
                "device_id": device, "from_ms": self.from, "to_ms": self.to,
                "timezone": self.zone, "period": self.period,
            }),
        )?;
        self.dirty = false;
        Ok(reply)
    }
}

#[derive(Default)]
pub struct History {
    pub device: String,
    selection: Option<SelectedRange>,
    started_at: i64,
    persisted: Option<i64>,
    prices: Option<TariffsReply>,
}

impl History {
    pub fn select(
        &mut self,
        monitor: &mut Connection,
        from: i64,
        to: i64,
        zone: String,
        period: i32,
    ) -> Result<EnergyReply> {
        ensure!(
            !self.device.is_empty(),
            "No recorded device available for energy history."
        );
        ensure!(from < to, "Until must be later than From.");
        let period = ["hour", "day", "week", "month", "year"]
            .get(period as usize)
            .context("Invalid period")?;
        let mut range = SelectedRange {
            from,
            to,
            zone,
            period,
            dirty: true,
        };
        let reply = range.load(monitor, &self.device)?;
        self.selection = Some(range);
        Ok(reply)
    }

    pub fn observe(&mut self, snapshot: &Snapshot) {
        let changed = snapshot
            .device
            .as_ref()
            .is_some_and(|d| d.id != self.device);
        if let Some(range) = &mut self.selection {
            // Follow committed data through the final minute, including delayed storage writes.
            let within = |at: i64| at.clamp(range.from, range.to);
            range.dirty |= changed
                || self.started_at != snapshot.started_at_ms
                || self.persisted.map(within) != snapshot.last_persisted_at_ms.map(within);
        }
        if let Some(device) = &snapshot.device {
            self.device.clone_from(&device.id);
        }
        self.started_at = snapshot.started_at_ms;
        self.persisted = snapshot.last_persisted_at_ms;
    }

    pub fn update_prices(&mut self, prices: &TariffsReply) -> bool {
        if self.prices.as_ref() == Some(prices) {
            return false;
        }
        self.prices = Some(prices.clone());
        if let Some(range) = &mut self.selection {
            range.dirty = true;
        }
        true
    }

    pub fn refresh(&mut self, monitor: &mut Connection) -> Result<Option<EnergyReply>> {
        self.selection
            .as_mut()
            .filter(|range| range.dirty)
            .map(|range| range.load(monitor, &self.device))
            .transpose()
    }
}

pub fn currency_label(code: &str) -> String {
    currencies()
        .find(|(key, _)| *key == code)
        .map(|(code, name)| format!("{code} · {name}"))
        .unwrap_or_else(|| code.into())
}

pub fn initialize(ui: &App, zone: Tz) -> Result<(String, String)> {
    let l = locale();
    let (from, to) = railwatch_core::calendar::today(chrono::Utc::now(), zone)?;
    let from_text = l.instant(from, zone, true)?;
    let to_text = l.instant(to, zone, true)?;
    ui.set_timezone(zone.name().into());
    ui.set_from(from_text.clone().into());
    ui.set_to(to_text.clone().into());
    ui.set_tariff_effective(l.instant(from, zone, false)?.into());
    ui.set_tariff_price(l.price_input(1_000_000).into());
    ui.set_currency_display("Choose currency".into());
    ui.set_date_mask(l.mask(false).into());
    ui.set_datetime_mask(l.mask(true).into());
    ui.set_calendar_weekdays(strings(l.weekdays.clone()));
    Ok((from_text, to_text))
}

/// Update From/Until on local midnight rollover only when the user has not edited them.
pub fn sync_default_range(ui: &App, previous: &(String, String), next: &(String, String)) {
    if !ui.get_custom_range()
        && ui.get_from().as_str() == previous.0
        && ui.get_to().as_str() == previous.1
    {
        ui.set_from(next.0.clone().into());
        ui.set_to(next.1.clone().into());
    }
}

fn format_cost(
    cost: Option<&str>,
    currency: Option<&str>,
    partial: bool,
    unpriced: &str,
) -> String {
    let l = locale();
    cost.and_then(|v| v.parse::<f64>().ok())
        .map(|amount| {
            let prefix = currency.filter(|c| !c.is_empty());
            let suffix = if partial { " (partial)" } else { "" };
            match prefix {
                Some(code) => format!("{code} {}{suffix}", l.number(amount, 2)),
                None => format!("{}{suffix}", l.number(amount, 2)),
            }
        })
        .unwrap_or_else(|| unpriced.into())
}

pub fn rows(reply: &EnergyReply) -> ModelRc<EnergyRow> {
    let l = locale();
    ModelRc::new(VecModel::from(
        reply
            .buckets
            .iter()
            .map(|r| EnergyRow {
                period: l.period(&r.period).into(),
                wall: format!("{} kWh", l.number(r.estimated_input_kwh, 4)).into(),
                output: format!("{} kWh", l.number(r.output_kwh, 4)).into(),
                cost: format_cost(
                    r.cost.as_deref(),
                    r.currency.as_deref(),
                    r.incomplete_pricing,
                    "Unpriced",
                )
                .into(),
                observed: format!("{} min", l.number(r.output_observed_ms as f64 / 60000., 1))
                    .into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Update Overview's "Today's energy" summary, resetting cleanly when a new day has no buckets yet.
pub fn apply_today(ui: &App, reply: &EnergyReply, elapsed_ms: Option<f64>) {
    let l = locale();
    if let Some(r) = reply.buckets.last() {
        ui.set_energy(format!("{} kWh estimated wall", l.number(r.estimated_input_kwh, 4)).into());
        ui.set_cost(
            format_cost(
                r.cost.as_deref(),
                r.currency.as_deref(),
                false,
                "Add a price per kWh",
            )
            .into(),
        );
        let minutes = r.output_observed_ms as f64 / 60000.;
        let coverage = match elapsed_ms {
            Some(elapsed) => format!(
                "{} min observed · {}% of today{}",
                l.number(minutes, 1),
                l.number(100. * r.output_observed_ms as f64 / elapsed.max(1.), 1),
                if r.incomplete_pricing {
                    " · partial pricing"
                } else {
                    ""
                }
            ),
            None => format!("{} minutes observed", l.number(minutes, 1)),
        };
        ui.set_coverage(coverage.into());
    } else {
        ui.set_energy("No recorded energy".into());
        ui.set_cost("Add a price per kWh".into());
        ui.set_coverage("".into());
    }
}

fn tariff_row(t: &Tariff, zone: Tz) -> Result<TariffRow> {
    Ok(TariffRow {
        key: t.effective_at_ms.to_string().into(),
        date: locale().instant(t.effective_at_ms, zone, false)?.into(),
        price: locale()
            .price_input(t.microcurrency_per_kwh)
            .trim_end_matches('0')
            .trim_end_matches(&locale().decimal)
            .into(),
        raw_price: t.microcurrency_per_kwh.to_string().into(),
        currency: t.currency.clone().into(),
    })
}

fn original(row: &TariffRow) -> Result<Tariff> {
    Ok(Tariff {
        effective_at_ms: row.key.parse().context("Invalid price date")?,
        microcurrency_per_kwh: row.raw_price.parse().context("Invalid price")?,
        currency: row.currency.to_string(),
    })
}

pub fn apply_tariffs(ui: &App, reply: &TariffsReply) -> Result<()> {
    let zone = ui.get_timezone().parse::<Tz>()?;
    ui.set_tariff_rows(ModelRc::new(VecModel::from(
        reply
            .tariffs
            .iter()
            .rev()
            .map(|t| tariff_row(t, zone))
            .collect::<Result<Vec<_>>>()?,
    )));
    let currency = reply
        .currency
        .as_deref()
        .or_else(|| reply.tariffs.first().map(|t| t.currency.as_str()))
        .unwrap_or("");
    ui.set_billing_currency(currency.into());
    ui.set_currency_display(if currency.is_empty() {
        "Choose currency".into()
    } else {
        currency_label(currency).into()
    });
    Ok(())
}

fn selected(ui: &App, index: i32) -> Result<TariffRow> {
    ui.get_tariff_rows()
        .row_data(usize::try_from(index)?)
        .context("This price is no longer available. Refresh the list.")
}

fn fill_calendar(ui: &App, date: NaiveDate) {
    ui.set_calendar_year(date.year());
    ui.set_calendar_month(date.month() as i32);
    ui.set_calendar_day(date.day() as i32);
    ui.set_calendar_title(
        format!(
            "{} {}",
            locale().months[date.month0() as usize],
            date.year()
        )
        .into(),
    );
    let first = date.with_day(1).unwrap();
    let offset = first.weekday().num_days_from_sunday() as usize;
    let days = (0usize..42)
        .map(|i| {
            i.checked_sub(offset)
                .and_then(|i| first.checked_add_days(chrono::Days::new(i as u64)))
                .filter(|day| day.month() == date.month())
                .map(|day| day.day() as i32)
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();
    ui.set_calendar_days(ModelRc::new(VecModel::from(days)));
}

pub fn bind(ui: &App, tx: mpsc::SyncSender<Action>) {
    ui.on_mask_input(|value, cursor, previous, time| {
        let (text, cursor) = locale().mask_input(&value, cursor.max(0) as usize, &previous, time);
        MaskedText {
            text: text.into(),
            cursor: cursor as i32,
        }
    });
    ui.on_search_zones(|query| {
        let query = query.to_lowercase();
        strings(
            chrono_tz::TZ_VARIANTS
                .iter()
                .copied()
                .map(Tz::name)
                .filter(|zone| zone.to_lowercase().contains(&query))
                .map(str::to_owned)
                .collect(),
        )
    });
    ui.on_search_currencies(|query| {
        let query = query.to_lowercase();
        strings(
            currencies()
                .map(|(code, name)| format!("{code} · {name}"))
                .filter(|label| label.to_lowercase().contains(&query))
                .collect(),
        )
    });
    let weak = ui.as_weak();
    let sender = tx.clone();
    ui.on_choose_currency(move |label| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_price_busy() {
            return;
        }
        if let Some((code, _)) = currencies().find(|(code, _)| label.starts_with(code)) {
            let current = ui.get_billing_currency();
            if code == current.as_str() {
                return;
            }
            let action = Action::Currency {
                currency: code.into(),
                expected: (!current.is_empty()).then(|| current.to_string()),
            };
            if queue_action(&sender, &weak, action) {
                ui.set_price_error("".into());
                ui.set_price_busy(true);
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_choose_zone(move |name| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let result = (|| -> Result<()> {
            let old = ui.get_timezone().parse::<Tz>()?;
            let zone = name.parse::<Tz>()?;
            for (value, from) in [(ui.get_from(), true), (ui.get_to(), false)] {
                if let Ok(at) = locale().parse_datetime(&value, old) {
                    let value = locale().instant(at, zone, true)?.into();
                    if from {
                        ui.set_from(value);
                    } else {
                        ui.set_to(value);
                    }
                }
            }
            let rows = ui
                .get_tariff_rows()
                .iter()
                .map(|row| tariff_row(&original(&row)?, zone))
                .collect::<Result<Vec<_>>>()?;
            ui.set_timezone(name);
            ui.set_tariff_rows(ModelRc::new(VecModel::from(rows)));
            if !ui.get_editing_tariff().key.is_empty() {
                ui.set_tariff_effective(
                    locale()
                        .instant(
                            original(&ui.get_editing_tariff())?.effective_at_ms,
                            zone,
                            false,
                        )?
                        .into(),
                );
            }
            ui.set_custom_range(true);
            ui.set_range_error("Timezone changed. Apply the range to update usage.".into());
            Ok(())
        })();
        if let Err(e) = result {
            ui.set_range_error(format!("{e:#}").into());
        }
    });
    let weak = ui.as_weak();
    let sender = tx.clone();
    ui.on_query_energy(move |from, to, zone, period| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let result = (|| -> Result<()> {
            let timezone = zone.parse::<Tz>()?;
            let from = locale().parse_datetime(&from, timezone)?;
            let to = locale().parse_datetime(&to, timezone)?;
            ensure!(from < to, "Until must be later than From.");
            ui.set_custom_range(true);
            ui.set_range_error("".into());
            queue_action(
                &sender,
                &weak,
                Action::Energy(from, to, zone.to_string(), period),
            );
            Ok(())
        })();
        if let Err(e) = result {
            ui.set_range_error(format!("{e:#}").into());
        }
    });
    let weak = ui.as_weak();
    ui.on_prepare_calendar(move |field| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
        ui.set_calendar_field(field);
        let fallback = chrono::Utc::now().with_timezone(&zone);
        let (date, hour, minute) = if field == 2 {
            (
                locale()
                    .parse_date(&ui.get_tariff_effective())
                    .unwrap_or(fallback.date_naive()),
                0,
                0,
            )
        } else {
            let text = if field == 0 {
                ui.get_from()
            } else {
                ui.get_to()
            };
            let at = locale()
                .parse_datetime(&text, zone)
                .ok()
                .and_then(|ms| zone.timestamp_millis_opt(ms).single())
                .unwrap_or(fallback);
            (at.date_naive(), at.hour() as i32, at.minute() as i32)
        };
        ui.set_calendar_hour(hour);
        ui.set_calendar_minute(minute);
        fill_calendar(&ui, date);
    });
    let weak = ui.as_weak();
    ui.on_shift_calendar(move |offset| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let date =
            NaiveDate::from_ymd_opt(ui.get_calendar_year(), ui.get_calendar_month() as u32, 1)
                .unwrap();
        let next = if offset < 0 {
            date.checked_sub_months(chrono::Months::new(1))
        } else {
            date.checked_add_months(chrono::Months::new(1))
        };
        if let Some(next) = next {
            fill_calendar(&ui, next);
        }
    });
    let weak = ui.as_weak();
    ui.on_accept_calendar(move || {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        let Some(date) = NaiveDate::from_ymd_opt(
            ui.get_calendar_year(),
            ui.get_calendar_month() as u32,
            ui.get_calendar_day() as u32,
        ) else {
            return false;
        };
        let text = locale().date(date);
        if ui.get_calendar_field() == 2 {
            ui.set_tariff_effective(text.into());
            return true;
        }
        let text = format!(
            "{text} {:02}:{:02}",
            ui.get_calendar_hour(),
            ui.get_calendar_minute()
        );
        let parsed = ui
            .get_timezone()
            .parse::<Tz>()
            .map_err(anyhow::Error::from)
            .and_then(|zone| locale().parse_datetime(&text, zone));
        if let Err(e) = parsed {
            ui.set_range_error(format!("{e:#}").into());
            return false;
        }
        if ui.get_calendar_field() == 0 {
            ui.set_from(text.into());
        } else {
            ui.set_to(text.into());
        }
        ui.set_range_error("".into());
        true
    });
    let weak = ui.as_weak();
    ui.on_edit_price(move |index| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let result = (|| -> Result<()> {
            let row = selected(&ui, index)?;
            let tariff = original(&row)?;
            ui.set_tariff_effective(row.date.clone());
            ui.set_tariff_price(locale().price_input(tariff.microcurrency_per_kwh).into());
            ui.set_editing_tariff(row);
            ui.set_removing_tariff(TariffRow::default());
            ui.set_editor_visible(true);
            ui.set_price_error("".into());
            Ok(())
        })();
        if let Err(e) = result {
            ui.set_price_error(format!("{e:#}").into());
        }
    });
    let weak = ui.as_weak();
    ui.on_add_price(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
        ui.set_tariff_effective(
            locale()
                .date(chrono::Utc::now().with_timezone(&zone).date_naive())
                .into(),
        );
        ui.set_tariff_price(locale().price_input(1_000_000).into());
        ui.set_editing_tariff(TariffRow::default());
        ui.set_removing_tariff(TariffRow::default());
        ui.set_editor_visible(true);
        ui.set_price_error("".into());
    });
    let weak = ui.as_weak();
    ui.on_request_remove_price(move |index| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        match selected(&ui, index) {
            Ok(row) => {
                let previous = (index as usize + 1) < ui.get_tariff_rows().row_count();
                ui.set_remove_message(
                    format!(
                        "Remove the price from {}? {}",
                        row.date,
                        if previous {
                            "The previous price will apply until the next price."
                        } else {
                            "Energy before the next price will have no cost estimate."
                        }
                    )
                    .into(),
                );
                ui.set_removing_tariff(row);
                ui.set_editor_visible(false);
                ui.set_price_error("".into());
            }
            Err(e) => ui.set_price_error(format!("{e:#}").into()),
        }
    });
    let weak = ui.as_weak();
    let sender = tx.clone();
    ui.on_remove_price(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_price_busy() {
            return;
        }
        match original(&ui.get_removing_tariff()) {
            Ok(old) => {
                if queue_action(&sender, &weak, Action::RemoveTariff(old)) {
                    ui.set_price_busy(true);
                }
            }
            Err(e) => ui.set_price_error(format!("{e:#}").into()),
        }
    });
    let weak = ui.as_weak();
    ui.on_save_tariff(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_price_busy() {
            return;
        }
        let result = (|| -> Result<Action> {
            let date = locale().parse_date(&ui.get_tariff_effective())?;
            let timezone = ui.get_timezone().parse::<Tz>()?;
            let rate = locale().parse_price(&ui.get_tariff_price())?;
            ensure!(
                !ui.get_billing_currency().is_empty(),
                "Choose the global currency before adding prices."
            );
            let row = ui.get_editing_tariff();
            for existing in ui.get_tariff_rows().iter() {
                let t = original(&existing)?;
                ensure!(
                    existing.key == row.key
                        || timezone
                            .timestamp_millis_opt(t.effective_at_ms)
                            .single()
                            .context("Invalid saved date")?
                            .date_naive()
                            != date,
                    "A price already starts on {}. Edit that price or choose another date.",
                    locale().date(date)
                );
            }
            Ok(Action::Tariff {
                date,
                timezone: timezone.name().into(),
                rate,
                original: if row.key.is_empty() {
                    None
                } else {
                    Some(original(&row)?)
                },
            })
        })();
        match result {
            Ok(action) => {
                ui.set_price_error("".into());
                if queue_action(&tx, &weak, action) {
                    ui.set_price_busy(true);
                }
            }
            Err(e) => ui.set_price_error(format!("{e:#}").into()),
        }
    });
}
