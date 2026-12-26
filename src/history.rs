//! Energy is retained independently of samples and tariffs, so later pricing preserves history.
use crate::model::Telemetry;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Timelike, Utc};
use chrono_tz::Tz;
pub use railwatch_core::{
    model::{EnergySummary, RecordedDevice},
    pricing::{Tariff, parse_price},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{collections::HashMap, path::Path};
const MAX_SUMMARY_BUCKETS: usize = 10_000;
const MAX_TARIFFS: i64 = 4096;

pub struct History {
    pub connection: Connection,
    previous: Option<Telemetry>,
}

impl History {
    /// Query connections never initialize schema or acquire a database write lock.
    pub fn reader(path: &Path) -> Result<Self> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(std::time::Duration::from_millis(200))?;
        Ok(Self {
            connection,
            previous: None,
        })
    }

    /// Lightweight read-write connection for an already-initialized database (no DDL).
    pub fn writer(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_millis(200))?;
        connection.execute_batch("PRAGMA synchronous=FULL;")?;
        Ok(Self {
            connection,
            previous: None,
        })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_millis(200))?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS samples(device TEXT NOT NULL,session TEXT NOT NULL,sequence INTEGER NOT NULL,at_ms INTEGER NOT NULL,json TEXT NOT NULL,PRIMARY KEY(device,session,sequence));
            CREATE INDEX IF NOT EXISTS samples_time ON samples(device,at_ms);
            CREATE INDEX IF NOT EXISTS samples_at ON samples(at_ms);
            CREATE TABLE IF NOT EXISTS energy(device TEXT NOT NULL,minute_ms INTEGER NOT NULL,output_uj INTEGER NOT NULL,input_uj INTEGER NOT NULL,observed_ms INTEGER NOT NULL,input_observed_ms INTEGER NOT NULL,PRIMARY KEY(device,minute_ms));
            CREATE TABLE IF NOT EXISTS tariffs(effective_ms INTEGER PRIMARY KEY,rate INTEGER NOT NULL,currency TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS incidents(id TEXT PRIMARY KEY,device TEXT NOT NULL,kind TEXT NOT NULL,start_ms INTEGER NOT NULL,end_ms INTEGER,ack_ms INTEGER,json TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS incidents_device_time ON incidents(device,start_ms);
            CREATE TABLE IF NOT EXISTS evidence(incident TEXT NOT NULL,at_ms INTEGER NOT NULL,json TEXT NOT NULL,PRIMARY KEY(incident,at_ms));")?;
        let version: Option<String> = c
            .query_row("SELECT value FROM meta WHERE key='schema'", [], |r| {
                r.get(0)
            })
            .optional()?;
        ensure!(
            version.as_deref().is_none_or(|s| s == "1"),
            "unsupported database schema"
        );
        c.execute("INSERT OR IGNORE INTO meta VALUES('schema','1')", [])?;
        // Adopt the existing billing unit once; keep it even after the last price is removed.
        c.execute("INSERT OR IGNORE INTO meta SELECT 'currency',currency FROM tariffs ORDER BY effective_ms LIMIT 1", [])?;
        Ok(Self {
            connection: c,
            previous: None,
        })
    }

    fn record_in(
        tx: &Transaction<'_>,
        previous: &Option<Telemetry>,
        sample: &Telemetry,
        max_gap_ms: u64,
    ) -> Result<bool> {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO samples VALUES(?1,?2,?3,?4,?5)",
            params![
                sample.device_id,
                sample.session_id,
                i64::try_from(sample.sequence)?,
                sample.captured_at_ms,
                serde_json::to_string(sample)?
            ],
        )?;
        if inserted == 0 {
            return Ok(false);
        }
        if let Some(p) = previous {
            let elapsed = sample.monotonic_ms.saturating_sub(p.monotonic_ms);
            let wall = sample.captured_at_ms - p.captured_at_ms;
            if p.session_id == sample.session_id
                && p.device_id == sample.device_id
                && sample.sequence > p.sequence
                && elapsed > 0
                && elapsed <= max_gap_ms
                && wall > 0
                && (wall - elapsed as i64).abs() <= 100
            {
                let mut at = p.captured_at_ms;
                while at < sample.captured_at_ms {
                    let minute = at.div_euclid(60_000) * 60_000;
                    let end = (minute + 60_000).min(sample.captured_at_ms);
                    let integrate = |left: i64, right: i64| -> i64 {
                        let a = (at - p.captured_at_ms) as f64 / wall as f64;
                        let b = (end - p.captured_at_ms) as f64 / wall as f64;
                        let left_at = left as f64 + (right - left) as f64 * a;
                        let right_at = left as f64 + (right - left) as f64 * b;
                        ((left_at + right_at) * 0.5 * (end - at) as f64 / 1000.0).round() as i64
                    };
                    let output = integrate(p.power_uw, sample.power_uw);
                    let input = p
                        .estimated_input_uw()
                        .zip(sample.estimated_input_uw())
                        .map(|(a, b)| integrate(a, b));
                    tx.execute("INSERT INTO energy VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(device,minute_ms) DO UPDATE SET output_uj=output_uj+excluded.output_uj,input_uj=input_uj+excluded.input_uj,observed_ms=observed_ms+excluded.observed_ms,input_observed_ms=input_observed_ms+excluded.input_observed_ms",params![sample.device_id,minute,output,input.unwrap_or(0),end-at,if input.is_some(){end-at}else{0}])?;
                    at = end;
                }
            }
        }
        Ok(true)
    }

    pub fn record(&mut self, sample: &Telemetry, max_gap_ms: u64) -> Result<()> {
        self.record_batch(sample, max_gap_ms, &[], &[], false)
    }

    /// Persist a telemetry sample, incident transitions, evidence, and optional pruning atomically.
    pub fn record_batch(
        &mut self,
        sample: &Telemetry,
        max_gap_ms: u64,
        events: &[crate::alerts::Incident],
        evidence: &[(String, Telemetry)],
        prune: bool,
    ) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = Self::record_in(&tx, &self.previous, sample, max_gap_ms)?;
        for event in events {
            Self::upsert_incident_in(&tx, event)?;
        }
        for (id, reading) in evidence {
            Self::record_evidence_in(&tx, id, reading)?;
        }
        if prune {
            Self::prune_in(&tx, sample.captured_at_ms)?;
        }
        tx.commit()?;
        if inserted {
            self.previous = Some(sample.clone());
        }
        Ok(())
    }

    fn currency_in(conn: &Connection) -> Result<Option<String>> {
        Ok(conn.query_row(
            "SELECT COALESCE((SELECT value FROM meta WHERE key='currency'), (SELECT currency FROM tariffs ORDER BY effective_ms LIMIT 1))",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn currency(&self) -> Result<Option<String>> {
        Self::currency_in(&self.connection)
    }

    /// One billing unit for the entire history. Amounts are relabeled, never exchange-converted.
    pub fn set_currency(&mut self, currency: &str, expected: Option<&str>) -> Result<()> {
        ensure!(
            railwatch_core::pricing::currencies().any(|(code, _)| code == currency),
            "Choose a currency from the ISO 4217 list."
        );
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            Self::currency_in(&tx)?.as_deref() == expected,
            "The currency changed. Refresh and try again."
        );
        tx.execute("INSERT INTO meta VALUES('currency',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [currency])?;
        // Retain the column for legacy readers; every row mirrors the global setting.
        tx.execute("UPDATE tariffs SET currency=?1", [currency])?;
        tx.commit()?;
        Ok(())
    }

    pub fn tariffs(&self) -> Result<Vec<Tariff>> {
        let tariffs = self
            .connection
            .prepare(
                "SELECT effective_ms,rate,currency FROM tariffs ORDER BY effective_ms LIMIT 4097",
            )?
            .query_map([], |r| {
                Ok(Tariff {
                    effective_at_ms: r.get(0)?,
                    microcurrency_per_kwh: r.get(1)?,
                    currency: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            tariffs.len() <= MAX_TARIFFS as usize,
            "stored tariff history exceeds the supported limit"
        );
        Ok(tariffs)
    }

    pub fn set_tariff(&mut self, tariff: &Tariff, replace: bool) -> Result<()> {
        self.write_tariff(
            tariff,
            replace,
            None,
            railwatch_core::calendar::timezone(None)?,
        )
    }

    /// A GUI price starts on a local calendar date. Existing accounting timestamps stay intact.
    pub fn save_daily_tariff(
        &mut self,
        date: chrono::NaiveDate,
        timezone: Tz,
        rate: i64,
        original: Option<&Tariff>,
    ) -> Result<Tariff> {
        let currency = self
            .currency()?
            .context("Choose the global currency before adding prices.")?;
        // The date-only editor must preserve a CLI price's time when editing its amount.
        let effective_at_ms = match original {
            Some(old)
                if DateTime::from_timestamp_millis(old.effective_at_ms)
                    .is_some_and(|t| t.with_timezone(&timezone).date_naive() == date) =>
            {
                old.effective_at_ms
            }
            _ => railwatch_core::calendar::start_of_day(date, timezone)?,
        };
        let tariff = Tariff {
            effective_at_ms,
            microcurrency_per_kwh: rate,
            currency,
        };
        self.write_tariff(&tariff, false, original, timezone)?;
        Ok(tariff)
    }

    fn write_tariff(
        &mut self,
        tariff: &Tariff,
        replace: bool,
        original: Option<&Tariff>,
        timezone: Tz,
    ) -> Result<()> {
        ensure!(
            tariff.effective_at_ms.rem_euclid(60_000) == 0,
            "tariff effective time must be at a minute boundary"
        );
        ensure!(
            (0..=1_000_000_000_000).contains(&tariff.microcurrency_per_kwh),
            "invalid electricity price"
        );
        ensure!(
            tariff.currency.len() == 3 && tariff.currency.bytes().all(|b| b.is_ascii_uppercase()),
            "use a three-letter currency such as BRL"
        );
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = Self::currency_in(&tx)?;
        match &current {
            Some(c) => ensure!(
                c == &tariff.currency,
                "Price history uses a global currency. Refresh it or change the global setting."
            ),
            None => ensure!(
                railwatch_core::pricing::currencies().any(|(code, _)| code == tariff.currency),
                "Choose a currency from the ISO 4217 list."
            ),
        }
        if let Some(old) = original {
            ensure!(
                tx.execute(
                    "DELETE FROM tariffs WHERE effective_ms=?1 AND rate=?2 AND currency=?3",
                    params![old.effective_at_ms, old.microcurrency_per_kwh, old.currency],
                )? == 1,
                "This price changed or was removed. Refresh the price history and try again."
            );
        }
        let date = DateTime::from_timestamp_millis(tariff.effective_at_ms)
            .ok_or_else(|| anyhow::anyhow!("invalid effective date"))?
            .with_timezone(&timezone)
            .date_naive();
        let mut times = tx.prepare("SELECT effective_ms FROM tariffs")?;
        for at in times.query_map([], |r| r.get::<_, i64>(0))? {
            let at = at?;
            if replace && at == tariff.effective_at_ms {
                continue;
            }
            let other = DateTime::from_timestamp_millis(at)
                .ok_or_else(|| anyhow::anyhow!("invalid stored effective date"))?
                .with_timezone(&timezone)
                .date_naive();
            ensure!(
                other != date,
                "A price already starts on {date}. Edit that price or choose another date."
            );
        }
        drop(times);
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM tariffs", [], |r| r.get(0))?;
        let existing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tariffs WHERE effective_ms=?1)",
            [tariff.effective_at_ms],
            |r| r.get(0),
        )?;
        ensure!(
            count < MAX_TARIFFS || (replace && existing),
            "tariff history is limited to {MAX_TARIFFS} dated rates"
        );
        tx.execute(
            "INSERT OR IGNORE INTO meta VALUES('currency',?1)",
            [&tariff.currency],
        )?;
        if replace {
            tx.execute("INSERT INTO tariffs VALUES(?1,?2,?3) ON CONFLICT(effective_ms) DO UPDATE SET rate=excluded.rate,currency=excluded.currency",params![tariff.effective_at_ms,tariff.microcurrency_per_kwh,tariff.currency])?;
        } else {
            tx.execute(
                "INSERT INTO tariffs VALUES(?1,?2,?3)",
                params![
                    tariff.effective_at_ms,
                    tariff.microcurrency_per_kwh,
                    tariff.currency
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Match the opened version, so a stale editor cannot delete a newer price.
    pub fn remove_tariff(&self, original: &Tariff) -> Result<()> {
        ensure!(
            self.connection.execute(
                "DELETE FROM tariffs WHERE effective_ms=?1 AND rate=?2 AND currency=?3",
                params![
                    original.effective_at_ms,
                    original.microcurrency_per_kwh,
                    original.currency
                ],
            )? == 1,
            "This price changed or was removed. Refresh the price history and try again."
        );
        Ok(())
    }

    pub fn summary(
        &self,
        device: &str,
        from: i64,
        to: i64,
        period: &str,
        timezone: &str,
    ) -> Result<Vec<EnergySummary>> {
        ensure!(
            from < to && from.rem_euclid(60_000) == 0 && to.rem_euclid(60_000) == 0,
            "range must be increasing and aligned to minutes"
        );
        ensure!(
            ["hour", "day", "week", "month", "year"].contains(&period),
            "invalid period"
        );
        let tz: Tz = timezone.parse()?;
        let tariffs = self.tariffs()?;
        // Group in local time, retaining the offset for repeated hours. Format once per bucket.
        #[derive(Hash, PartialEq, Eq)]
        enum Period {
            Hour(chrono::NaiveDate, u32, chrono::FixedOffset),
            Day(chrono::NaiveDate),
            Week(chrono::IsoWeek),
            Month(i32, u32),
            Year(i32),
        }
        let mut buckets = HashMap::new();
        let mut rates = tariffs.iter().peekable();
        let mut current_rate = None;
        let mut stmt = self.connection.prepare(
            "SELECT minute_ms,output_uj,input_uj,observed_ms,input_observed_ms
             FROM energy WHERE device=?1 AND minute_ms>=?2 AND minute_ms<?3 ORDER BY minute_ms",
        )?;
        let rows = stmt.query_map(params![device, from, to], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (at, output, input, observed, input_observed) = row?;
            let t = DateTime::<Utc>::from_timestamp_millis(at)
                .ok_or_else(|| anyhow::anyhow!("invalid stored timestamp"))?
                .with_timezone(&tz);
            let key = match period {
                "hour" => Period::Hour(t.date_naive(), t.hour(), chrono::Offset::fix(t.offset())),
                "day" => Period::Day(t.date_naive()),
                "week" => Period::Week(t.iso_week()),
                "month" => Period::Month(t.year(), t.month()),
                "year" => Period::Year(t.year()),
                _ => unreachable!(),
            };
            ensure!(
                buckets.len() < MAX_SUMMARY_BUCKETS || buckets.contains_key(&key),
                "energy query exceeds {MAX_SUMMARY_BUCKETS} periods; choose a shorter range or a larger period"
            );
            let (s, output_uj, input_uj, cost) = buckets.entry(key).or_insert_with_key(|key| {
                (
                    EnergySummary {
                        period: match key {
                            Period::Hour(date, hour, _) => {
                                format!("{date}T{hour:02}:00{}", t.format("%:z"))
                            }
                            Period::Day(date) => date.to_string(),
                            Period::Week(week) => format!("{}-W{:02}", week.year(), week.week()),
                            Period::Month(year, month) => format!("{year}-{month:02}"),
                            Period::Year(year) => year.to_string(),
                        },
                        ..Default::default()
                    },
                    0i128,
                    0i128,
                    0i128,
                )
            });
            *output_uj += i128::from(output);
            *input_uj += i128::from(input);
            s.output_observed_ms += observed;
            s.input_observed_ms += input_observed;
            // Both queries are chronological, so each tariff is visited only once.
            while rates.peek().is_some_and(|rate| rate.effective_at_ms <= at) {
                current_rate = rates.next();
            }
            if let Some(rate) = current_rate {
                *cost += i128::from(input) * i128::from(rate.microcurrency_per_kwh);
                if s.currency.as_ref() != Some(&rate.currency) {
                    s.currency = Some(rate.currency.clone());
                }
                s.priced_observed_ms += input_observed;
            }
        }
        let mut summaries: Vec<_> = buckets
            .into_values()
            .map(|(mut s, output_uj, input_uj, n)| {
                s.output_kwh = output_uj as f64 / 3_600_000_000_000.0;
                s.estimated_input_kwh = input_uj as f64 / 3_600_000_000_000.0;
                s.incomplete_pricing = s.priced_observed_ms < s.output_observed_ms;
                if s.priced_observed_ms > 0 {
                    let micro = (n + 1_800_000_000_000) / 3_600_000_000_000;
                    s.cost = Some(format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000));
                }
                s
            })
            .collect();
        summaries.sort_unstable_by(|a, b| a.period.cmp(&b.period));
        Ok(summaries)
    }

    pub fn samples(
        &self,
        device: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> Result<Vec<Telemetry>> {
        ensure!(
            from < to && (1..=10_000).contains(&limit),
            "invalid sample query"
        );
        let mut stmt=self.connection.prepare("SELECT json FROM samples WHERE device=?1 AND at_ms>=?2 AND at_ms<?3 ORDER BY at_ms LIMIT ?4")?;
        let rows = stmt.query_map(params![device, from, to, i64::try_from(limit)?], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }

    fn prune_in(conn: &Connection, now: i64) -> Result<usize> {
        Ok(conn.execute("DELETE FROM samples WHERE rowid IN (SELECT rowid FROM samples WHERE at_ms<?1 LIMIT 1000)",[now-48*3_600_000])?)
    }

    pub fn prune(&self, now: i64) -> Result<usize> {
        Self::prune_in(&self.connection, now)
    }
}

impl History {
    fn upsert_incident_in(conn: &Connection, i: &crate::alerts::Incident) -> Result<()> {
        conn.execute("INSERT INTO incidents VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET end_ms=excluded.end_ms,json=excluded.json",params![i.id,i.device_id,i.kind,i.started_at_ms,i.recovered_at_ms,i.acknowledged_at_ms,serde_json::to_string(i)?])?;
        Ok(())
    }
    pub fn incidents(&self, active: bool, limit: usize) -> Result<Vec<crate::alerts::Incident>> {
        ensure!(
            (1..=1000).contains(&limit),
            "incident limit must be 1..1000"
        );
        let mut s=self.connection.prepare("SELECT json,ack_ms FROM incidents WHERE (?1=0 OR end_ms IS NULL) ORDER BY start_ms DESC LIMIT ?2")?;
        let rows = s.query_map(params![active, limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?;
        rows.map(|r| {
            let (json, ack) = r?;
            let mut i: crate::alerts::Incident = serde_json::from_str(&json)?;
            i.acknowledged_at_ms = ack;
            Ok(i)
        })
        .collect()
    }
    pub fn acknowledge(&self, id: &str, at: i64) -> Result<i64> {
        let ack_ms: Option<i64> = self
            .connection
            .query_row(
                "UPDATE incidents SET ack_ms=COALESCE(ack_ms,?1) WHERE id=?2 RETURNING ack_ms",
                params![at, id],
                |r| r.get(0),
            )
            .optional()?;
        ack_ms.context("incident not found")
    }
    pub fn evidence(&self, id: &str) -> Result<Vec<Telemetry>> {
        let mut s = self
            .connection
            .prepare("SELECT json FROM evidence WHERE incident=?1 ORDER BY at_ms LIMIT 1000")?;
        let rows = s.query_map([id], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    fn record_evidence_in(conn: &Connection, id: &str, sample: &Telemetry) -> Result<()> {
        conn.execute(
            "INSERT OR IGNORE INTO evidence VALUES(?1,?2,?3)",
            params![id, sample.captured_at_ms, serde_json::to_string(sample)?],
        )?;
        Ok(())
    }
    pub fn policy(&self) -> Result<(u64, crate::alerts::Policy)> {
        let p: Option<String> = self
            .connection
            .query_row("SELECT value FROM meta WHERE key='policy'", [], |r| {
                r.get(0)
            })
            .optional()?;
        match p {
            Some(p) => Ok(serde_json::from_str(&p)?),
            None => Ok((0, crate::alerts::Policy::default())),
        }
    }
    pub fn set_policy(&mut self, revision: u64, policy: &crate::alerts::Policy) -> Result<u64> {
        policy.validate()?;
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key='policy'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let current = match old {
            Some(s) => serde_json::from_str::<(u64, crate::alerts::Policy)>(&s)?.0,
            None => 0,
        };
        ensure!(current == revision, "stale policy revision");
        let next = revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("revision overflow"))?;
        tx.execute("INSERT INTO meta VALUES('policy',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[serde_json::to_string(&(next,policy))?])?;
        tx.commit()?;
        Ok(next)
    }
}

impl History {
    pub fn devices(&self) -> Result<Vec<RecordedDevice>> {
        let mut s = self
            .connection
            .prepare("SELECT device,MIN(minute_ms),MAX(minute_ms) FROM energy GROUP BY device")?;
        Ok(s.query_map([], |r| {
            Ok(RecordedDevice {
                id: r.get(0)?,
                first_recorded_ms: r.get(1)?,
                last_recorded_ms: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Family, protocol};
    fn sample(at: i64, seq: u64) -> Telemetry {
        let mut t =
            protocol::decode_telemetry(&protocol::request(0x51, 0xe0, &[]).unwrap(), Family::Ts)
                .unwrap();
        t.device_id = "test".into();
        t.session_id = "session".into();
        t.sequence = seq;
        t.captured_at_ms = at;
        t.monotonic_ms = at as u64;
        t.power_uw = 500_000_000;
        t.efficiency_millipercent = 100_000;
        t
    }
    #[test]
    fn price_precision() {
        assert_eq!(parse_price("1.25").unwrap(), 1_250_000);
        assert_eq!(parse_price("0").unwrap(), 0);
        for s in ["-1", "NaN", "1e3", ".5", "0.0000001"] {
            assert!(parse_price(s).is_err());
        }
    }
    #[test]
    fn energy_survives_pruning_and_late_tariffs() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        h.record(&sample(0, 1), 3_600_000).unwrap();
        h.record(&sample(3_600_000, 2), 3_600_000).unwrap();
        let s = h.summary("test", 0, 3_600_000, "hour", "UTC").unwrap();
        assert_eq!(s[0].cost, None);
        assert!((s[0].output_kwh - 0.5).abs() < 1e-9);
        h.set_tariff(
            &Tariff {
                effective_at_ms: 0,
                microcurrency_per_kwh: 1_000_000,
                currency: "BRL".into(),
            },
            false,
        )
        .unwrap();
        h.prune(100 * 3_600_000).unwrap();
        for period in ["hour", "day", "week", "month", "year"] {
            let s = h.summary("test", 0, 3_600_000, period, "UTC").unwrap();
            assert_eq!(s[0].cost.as_deref(), Some("0.500000"));
        }
    }
    #[test]
    fn price_change_and_duplicate_sample() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        // An hour spanning the midnight price change, with a duplicate final sample.
        h.record(&sample(84_600_000, 1), 3_600_000).unwrap();
        h.record(&sample(88_200_000, 2), 3_600_000).unwrap();
        h.record(&sample(88_200_000, 2), 3_600_000).unwrap();
        for (at, rate) in [(0, 1_000_000), (86_400_000, 2_000_000)] {
            h.set_tariff(
                &Tariff {
                    effective_at_ms: at,
                    microcurrency_per_kwh: rate,
                    currency: "BRL".into(),
                },
                false,
            )
            .unwrap();
        }
        assert_eq!(
            h.summary("test", 84_600_000, 88_200_000, "month", "UTC")
                .unwrap()[0]
                .cost
                .as_deref(),
            Some("0.750000")
        );
    }
    #[test]
    fn editing_a_timed_price_preserves_its_start_on_the_same_local_date() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        let original = Tariff {
            effective_at_ms: 1_800_000,
            microcurrency_per_kwh: 1_000_000,
            currency: "BRL".into(),
        };
        h.set_tariff(&original, false).unwrap();
        h.record(&sample(0, 1), 3_600_000).unwrap();
        h.record(&sample(3_600_000, 2), 3_600_000).unwrap();

        let zone = "America/Sao_Paulo".parse().unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(1969, 12, 31).unwrap();
        let edited = h
            .save_daily_tariff(date, zone, 2_000_000, Some(&original))
            .unwrap();
        assert_eq!(edited.effective_at_ms, original.effective_at_ms);
        let rows = h.summary("test", 0, 3_600_000, "hour", "UTC").unwrap();
        assert_eq!(rows[0].priced_observed_ms, 1_800_000);
        assert_eq!(rows[0].cost.as_deref(), Some("0.500000"));
    }
    #[test]
    fn daily_prices_reject_collisions_and_stale_edits_without_losing_history() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        let zone: Tz = "America/Sao_Paulo".parse().unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 13).unwrap();
        h.set_currency("BRL", None).unwrap();
        let first = h.save_daily_tariff(date, zone, 1_165_000, None).unwrap();
        assert_eq!(
            DateTime::from_timestamp_millis(first.effective_at_ms)
                .unwrap()
                .to_rfc3339(),
            "2026-09-13T03:00:00+00:00"
        );
        assert!(
            h.save_daily_tariff(date, zone, 2_000_000, None)
                .unwrap_err()
                .to_string()
                .contains("already starts")
        );
        let next = h
            .save_daily_tariff(date.succ_opt().unwrap(), zone, 1_200_000, None)
            .unwrap();
        assert!(
            h.save_daily_tariff(date.succ_opt().unwrap(), zone, 1_300_000, Some(&first))
                .is_err()
        );
        assert_eq!(h.tariffs().unwrap(), vec![first.clone(), next.clone()]);
        let edited = h
            .save_daily_tariff(date, zone, 1_250_000, Some(&first))
            .unwrap();
        assert!(h.remove_tariff(&first).is_err());
        assert!(
            h.save_daily_tariff(date, zone, 1_400_000, Some(&first))
                .is_err()
        );
        let moved = h
            .save_daily_tariff(date.pred_opt().unwrap(), zone, 1_250_000, Some(&edited))
            .unwrap();
        assert_eq!(h.tariffs().unwrap(), vec![moved.clone(), next.clone()]);
        h.remove_tariff(&moved).unwrap();
        assert_eq!(h.tariffs().unwrap(), vec![next]);
        // A DST jump at midnight uses the first existing minute of the date.
        let dst = h
            .save_daily_tariff(
                chrono::NaiveDate::from_ymd_opt(2018, 11, 4).unwrap(),
                zone,
                1_000_000,
                None,
            )
            .unwrap();
        assert_eq!(
            DateTime::from_timestamp_millis(dst.effective_at_ms)
                .unwrap()
                .with_timezone(&zone)
                .hour(),
            1
        );
    }
    #[test]
    fn global_currency_preserves_amounts_and_survives_empty_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let mut h = History::open(&path).unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        assert!(
            h.save_daily_tariff(date, chrono_tz::UTC, 1_000_000, None)
                .is_err()
        );
        // Establishing a global currency via set_tariff still validates against ISO 4217.
        assert!(
            h.set_tariff(
                &Tariff {
                    effective_at_ms: 0,
                    microcurrency_per_kwh: 1_000_000,
                    currency: "ZZZ".into(),
                },
                false,
            )
            .is_err()
        );
        // An existing CLI price establishes the global currency for older databases too.
        h.set_tariff(
            &Tariff {
                effective_at_ms: 0,
                microcurrency_per_kwh: 1_000_000,
                currency: "BRL".into(),
            },
            false,
        )
        .unwrap();
        h.connection
            .execute("DELETE FROM meta WHERE key='currency'", [])
            .unwrap();
        drop(h);
        let mut h = History::open(&path).unwrap();
        assert_eq!(h.currency().unwrap().as_deref(), Some("BRL"));
        h.save_daily_tariff(date.succ_opt().unwrap(), chrono_tz::UTC, 2_000_000, None)
            .unwrap();
        h.record(&sample(0, 1), 3_600_000).unwrap();
        h.record(&sample(3_600_000, 2), 3_600_000).unwrap();
        let before = h.tariffs().unwrap();
        let summary = h.summary("test", 0, 3_600_000, "day", "UTC").unwrap();
        assert!(h.set_currency("ZZZ", Some("BRL")).is_err());
        assert!(h.set_currency("USD", Some("EUR")).is_err());
        h.set_currency("USD", Some("BRL")).unwrap();
        let after = h.tariffs().unwrap();
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.effective_at_ms, new.effective_at_ms);
            assert_eq!(old.microcurrency_per_kwh, new.microcurrency_per_kwh);
            assert_eq!(new.currency, "USD");
        }
        let repriced = h.summary("test", 0, 3_600_000, "day", "UTC").unwrap();
        assert_eq!(repriced[0].cost, summary[0].cost);
        assert_eq!(repriced[0].currency.as_deref(), Some("USD"));
        assert!(h.set_tariff(&before[0], true).is_err());
        assert!(h.remove_tariff(&before[0]).is_err());
        for price in after {
            h.remove_tariff(&price).unwrap();
        }
        drop(h);
        let mut h = History::open(&path).unwrap();
        assert!(h.tariffs().unwrap().is_empty());
        assert_eq!(h.currency().unwrap().as_deref(), Some("USD"));
        let new = h
            .save_daily_tariff(date, chrono_tz::UTC, 3_000_000, None)
            .unwrap();
        assert_eq!(new.currency, "USD");
    }

    #[test]
    fn no_integration_over_gap_restart_or_bad_efficiency() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        h.record(&sample(0, 1), 3000).unwrap();
        h.record(&sample(5000, 2), 3000).unwrap();
        assert!(
            h.summary("test", 0, 60_000, "hour", "UTC")
                .unwrap()
                .is_empty()
        );
        let mut next = sample(6000, 3);
        next.efficiency_millipercent = 0;
        h.record(&next, 3000).unwrap();
        let s = h.summary("test", 0, 60_000, "hour", "UTC").unwrap();
        assert_eq!(s[0].input_observed_ms, 0);
        assert_eq!(s[0].output_observed_ms, 1000);
    }

    #[test]
    fn tariff_and_currency_writes_wait_for_brief_concurrent_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.db");
        let _init = History::open(&path).unwrap();
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release_path = path.clone();
        let worker = std::thread::spawn(move || {
            let mut h = History::writer(&release_path).unwrap();
            h.set_currency("BRL", None).unwrap();
            h.save_daily_tariff(
                chrono::NaiveDate::from_ymd_opt(2026, 9, 13).unwrap(),
                chrono_tz::UTC,
                1_000_000,
                None,
            )
            .unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(60));
        holder.execute_batch("COMMIT").unwrap();
        worker.join().unwrap();
        let h = History::reader(&path).unwrap();
        assert_eq!(h.currency().unwrap().as_deref(), Some("BRL"));
        assert_eq!(h.tariffs().unwrap().len(), 1);
    }

    #[test]
    fn sample_pruning_uses_at_ms_index() {
        let h = History::open(Path::new(":memory:")).unwrap();
        let details: Vec<String> = h
            .connection
            .prepare("EXPLAIN QUERY PLAN DELETE FROM samples WHERE rowid IN (SELECT rowid FROM samples WHERE at_ms<?1 LIMIT 1000)")
            .unwrap()
            .query_map([0i64], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            details
                .iter()
                .any(|d| d.contains("SEARCH samples USING COVERING INDEX samples_at")),
            "expected index seek on samples_at, got {details:?}"
        );
    }
}
