//! Versioned Varlink framing over private Unix sockets. Requests never poll USB.
use crate::{
    alerts::Policy,
    history::{History, Tariff},
    runtime::{DeviceCommand, Shared},
};
use anyhow::{Context, Result, bail, ensure};
pub use railwatch_client::{INTERFACE, MAX_REQUEST, Request, call, read_frame, send};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::BufReader,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc::{self, SyncSender},
    time::Duration,
};
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    device_id: String,
    from_ms: i64,
    to_ms: i64,
    #[serde(default = "period_default")]
    period: String,
    #[serde(default = "zone_default")]
    timezone: String,
    #[serde(default = "limit_default")]
    limit: usize,
}
fn period_default() -> String {
    "day".into()
}
fn zone_default() -> String {
    "UTC".into()
}
fn limit_default() -> usize {
    1000
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IncidentQuery {
    #[serde(default)]
    active: bool,
    #[serde(default = "limit_default")]
    limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rate {
    tariff: Tariff,
    #[serde(default)]
    replace: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DailyRate {
    date: chrono::NaiveDate,
    timezone: String,
    microcurrency_per_kwh: i64,
    original: Option<Tariff>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveRate {
    original: Tariff,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrencyUpdate {
    currency: String,
    expected: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyUpdate {
    expected_revision: u64,
    policy: Policy,
}
fn params<T: DeserializeOwned>(v: Value) -> Result<T> {
    Ok(serde_json::from_value(if v.is_null() {
        json!({})
    } else {
        v
    })?)
}
#[derive(Clone)]
pub struct Service {
    pub shared: Shared,
    pub database: PathBuf,
    pub commands: SyncSender<DeviceCommand>,
}
impl Service {
    pub fn dispatch(&self, request: Request, admin: bool) -> Result<Value> {
        ensure!(
            !request.more && !request.oneway,
            "this method requires a regular request; Watch supports streaming"
        );
        let p = request.parameters;
        if request.method == "org.varlink.service.GetInfo" {
            let _: Empty = params(p)?;
            return Ok(
                json!({"vendor":"Railwatch community project","product":"railwatchd","version":env!("CARGO_PKG_VERSION"),"url":"https://github.com/Gustav0ar/railwatch","interfaces":[INTERFACE]}),
            );
        }
        if request.method == "org.varlink.service.GetInterfaceDescription" {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Name {
                interface: String,
            }
            let n: Name = params(p)?;
            ensure!(n.interface == INTERFACE, "unknown interface");
            return Ok(json!({"description":railwatch_client::SCHEMA}));
        }
        let method = request
            .method
            .strip_prefix(&format!("{INTERFACE}."))
            .context("unknown interface")?;
        match method {
            "Snapshot" => {
                let _: Empty = params(p)?;
                let s = self.shared.lock().unwrap().clone();
                let age = s
                    .telemetry
                    .as_ref()
                    .map(|t| crate::runtime::monotonic_ms().saturating_sub(t.monotonic_ms));
                Ok(
                    json!({"snapshot":s,"age_ms":age,"stale":!s.connected||age.is_none_or(|a|a>3500)}),
                )
            }
            "Devices" => {
                let _: Empty = params(p)?;
                let h = History::reader(&self.database)?;
                Ok(json!({"current":self.shared.lock().unwrap().device,"recorded":h.devices()?}))
            }
            "Incidents" => {
                let q: IncidentQuery = params(p)?;
                Ok(
                    json!({"incidents":History::reader(&self.database)?.incidents(q.active,q.limit)?}),
                )
            }
            "Evidence" => {
                let q: Id = params(p)?;
                Ok(json!({"samples":History::reader(&self.database)?.evidence(&q.id)?}))
            }
            "Samples" => {
                let q: Range = params(p)?;
                Ok(
                    json!({"samples":History::reader(&self.database)?.samples(&q.device_id,q.from_ms,q.to_ms,q.limit)?}),
                )
            }
            "Energy" => {
                let q: Range = params(p)?;
                Ok(
                    json!({"from_ms":q.from_ms,"to_ms":q.to_ms,"timezone":q.timezone,"basis":"estimated AC input from DC output / reported efficiency","buckets":History::reader(&self.database)?.summary(&q.device_id,q.from_ms,q.to_ms,&q.period,&q.timezone)?}),
                )
            }
            "Tariffs" => {
                let _: Empty = params(p)?;
                let history = History::reader(&self.database)?;
                let tx = history.connection.unchecked_transaction()?;
                let value = json!({"tariffs":history.tariffs()?, "currency":history.currency()?});
                tx.commit()?;
                Ok(value)
            }
            "Policy" => {
                let _: Empty = params(p)?;
                let (revision, policy) = History::reader(&self.database)?.policy()?;
                Ok(json!({"revision":revision,"policy":policy}))
            }
            "Acknowledge" => {
                ensure!(admin, "control socket required");
                let q: Id = params(p)?;
                let at = History::writer(&self.database)?
                    .acknowledge(&q.id, chrono::Utc::now().timestamp_millis())?;
                let mut shared = self.shared.lock().unwrap();
                for i in &mut shared.active_incidents {
                    if i.id == q.id {
                        i.acknowledged_at_ms = Some(at);
                    }
                }
                Ok(json!({"acknowledged":q.id}))
            }
            "SetTariff" => {
                ensure!(admin, "control socket required");
                let q: Rate = params(p)?;
                History::writer(&self.database)?.set_tariff(&q.tariff, q.replace)?;
                Ok(json!({"tariff":q.tariff}))
            }
            "SetCurrency" => {
                ensure!(admin, "control socket required");
                let q: CurrencyUpdate = params(p)?;
                History::writer(&self.database)?
                    .set_currency(&q.currency, q.expected.as_deref())?;
                Ok(json!({"currency":q.currency}))
            }
            "SaveDailyTariff" => {
                ensure!(admin, "control socket required");
                let q: DailyRate = params(p)?;
                let tariff = History::writer(&self.database)?.save_daily_tariff(
                    q.date,
                    q.timezone.parse()?,
                    q.microcurrency_per_kwh,
                    q.original.as_ref(),
                )?;
                Ok(json!({"tariff":tariff}))
            }
            "RemoveTariff" => {
                ensure!(admin, "control socket required");
                let q: RemoveRate = params(p)?;
                History::writer(&self.database)?.remove_tariff(&q.original)?;
                Ok(json!({"removed":q.original.effective_at_ms}))
            }
            "SetPolicy" => {
                ensure!(admin, "control socket required");
                let q: PolicyUpdate = params(p)?;
                let revision =
                    History::writer(&self.database)?.set_policy(q.expected_revision, &q.policy)?;
                let mut s = self.shared.lock().unwrap();
                if revision > s.policy_revision {
                    s.policy = q.policy;
                    s.policy_revision = revision;
                }
                Ok(json!({"revision":revision}))
            }
            "ApplyDevice" => {
                ensure!(admin, "control socket required for device configuration");
                let change = params::<railwatch_core::cooling::ApplyDevice>(p)?;
                let (tx, rx) = mpsc::channel();
                self.commands
                    .try_send(DeviceCommand::Device {
                        change,
                        expires: std::time::Instant::now() + Duration::from_secs(3),
                        reply: tx,
                    })
                    .context("device configuration queue busy")?;
                rx.recv_timeout(Duration::from_secs(5)).context("Device request timed out; outcome may be unknown. Read settings before retrying.")?
            }
            "CoolingConfiguration" | "ApplyCooling" => {
                ensure!(admin, "control socket required for device configuration");
                let change = if method == "ApplyCooling" {
                    Some(params::<railwatch_core::cooling::ApplyCooling>(p)?)
                } else {
                    let _: Empty = params(p)?;
                    None
                };
                let (tx, rx) = mpsc::channel();
                self.commands
                    .try_send(DeviceCommand::Cooling {
                        change,
                        expires: std::time::Instant::now() + Duration::from_secs(3),
                        reply: tx,
                    })
                    .context("device configuration queue busy")?;
                rx.recv_timeout(Duration::from_secs(5))
                    .context("Cooling request timed out; outcome may be unknown. Read settings before retrying.")?
            }
            "Inspect" => {
                let _: Empty = params(p)?;
                ensure!(
                    admin,
                    "control socket required for device diagnostic transactions"
                );
                let (tx, rx) = mpsc::channel();
                self.commands
                    .try_send(DeviceCommand::Inspect(tx))
                    .context("device diagnostic queue busy")?;
                rx.recv_timeout(Duration::from_secs(6))
                    .context("device diagnostic deadline exceeded")?
            }
            _ => bail!("unknown method: {method}"),
        }
    }
}
pub fn serve_client(mut stream: UnixStream, service: &Service, admin: bool) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    for _ in 0..256 {
        let Some(bytes) = read_frame(&mut reader, MAX_REQUEST)? else {
            return Ok(());
        };
        let parsed = serde_json::from_slice::<Request>(&bytes);
        if let Ok(ref r) = parsed {
            if r.method == format!("{INTERFACE}.Watch") && r.more && !r.oneway {
                match params::<Empty>(r.parameters.clone()) {
                    Ok(_) => {
                        while !crate::runtime::STOP.load(std::sync::atomic::Ordering::Relaxed) {
                            let state = service.dispatch(
                                Request {
                                    method: format!("{INTERFACE}.Snapshot"),
                                    parameters: json!({}),
                                    more: false,
                                    oneway: false,
                                },
                                false,
                            )?;
                            send(&mut stream, &json!({"parameters":state,"continues":true}))?;
                            let until = std::time::Instant::now() + Duration::from_secs(1);
                            while std::time::Instant::now() < until
                                && !crate::runtime::STOP.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        send(
                            &mut stream,
                            &json!({"error":format!("{INTERFACE}.Failed"),"parameters":{"message":format!("{e:#}")}}),
                        )?;
                        continue;
                    }
                }
            }
        }
        let response = match parsed
            .map_err(anyhow::Error::from)
            .and_then(|r| service.dispatch(r, admin))
        {
            Ok(v) => json!({"parameters":v}),
            Err(e) => {
                json!({"error":format!("{INTERFACE}.Failed"),"parameters":{"message":format!("{e:#}")}})
            }
        };
        send(&mut stream, &response)?;
    }
    Ok(())
}
