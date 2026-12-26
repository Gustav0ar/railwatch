//! Bounded Varlink client and wire contract. No hardware or database dependency.
use anyhow::{Context, Result, ensure};
use railwatch_core::{
    cooling::CoolingConfiguration,
    model::{DeviceInfo, EnergySummary, Incident, RecordedDevice, Snapshot, Telemetry},
    pricing::Tariff,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, BufWriter, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};
pub const INTERFACE: &str = "io.github.railwatch.Monitor1";
pub const MAX_REQUEST: u64 = 64 * 1024;
const MAX_REPLY: u64 = 32 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub method: String,
    #[serde(default)]
    pub parameters: Value,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub oneway: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotReply {
    pub snapshot: Snapshot,
    pub age_ms: Option<u64>,
    pub stale: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DevicesReply {
    pub current: Option<DeviceInfo>,
    pub recorded: Vec<RecordedDevice>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnergyReply {
    pub from_ms: i64,
    pub to_ms: i64,
    pub timezone: String,
    pub basis: String,
    pub buckets: Vec<EnergySummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncidentsReply<T = Incident> {
    pub incidents: Vec<T>,
}

/// Desktop lists and notifications don't need the trigger sample or policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IncidentSummary {
    pub id: String,
    pub message: String,
    pub source: String,
    pub severity: String,
    pub started_at_ms: i64,
    pub recovered_at_ms: Option<i64>,
    pub acknowledged_at_ms: Option<i64>,
}

impl From<&Incident> for IncidentSummary {
    fn from(i: &Incident) -> Self {
        Self {
            id: i.id.clone(),
            message: i.message.clone(),
            source: i.source.clone(),
            severity: i.severity.clone(),
            started_at_ms: i.started_at_ms,
            recovered_at_ms: i.recovered_at_ms,
            acknowledged_at_ms: i.acknowledged_at_ms,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SamplesReply {
    pub samples: Vec<Telemetry>,
}
pub type EvidenceReply = SamplesReply;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TariffsReply {
    pub tariffs: Vec<Tariff>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CoolingReply {
    pub configuration: CoolingConfiguration,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CurrencyReply {
    pub currency: String,
}

pub fn read_frame(reader: &mut impl BufRead, max: u64) -> Result<Option<Vec<u8>>> {
    let mut bytes = vec![];
    let n = reader.take(max + 1).read_until(0, &mut bytes)?;
    if n == 0 {
        return Ok(None);
    }
    ensure!(n as u64 <= max, "message exceeds size limit");
    ensure!(bytes.pop() == Some(0), "unterminated message");
    Ok(Some(bytes))
}
pub fn send(stream: &mut UnixStream, value: &Value) -> Result<()> {
    // Batch serde's small writes without allocating a second copy of large history replies.
    let mut writer = BufWriter::new(stream);
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(&[0])?;
    let result = writer.flush();
    // A failed final flush must not retry a control request from BufWriter::drop.
    let _ = writer.into_parts();
    Ok(result?)
}

fn connect(socket: &Path) -> Result<(UnixStream, BufReader<UnixStream>)> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let reader = BufReader::new(stream.try_clone()?);
    Ok((stream, reader))
}

enum ExchangeError {
    Transport(anyhow::Error),
    Reply(anyhow::Error),
}

impl From<ExchangeError> for anyhow::Error {
    fn from(value: ExchangeError) -> Self {
        match value {
            ExchangeError::Transport(err) | ExchangeError::Reply(err) => err,
        }
    }
}

fn exchange(
    stream: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    method: &str,
    parameters: &Value,
) -> std::result::Result<Value, ExchangeError> {
    send(
        stream,
        &json!({"method":format!("{INTERFACE}.{method}"),"parameters":parameters}),
    )
    .map_err(ExchangeError::Transport)?;
    let bytes = read_frame(reader, MAX_REPLY)
        .map_err(ExchangeError::Transport)?
        .context("daemon closed connection")
        .map_err(ExchangeError::Transport)?;
    let mut reply: Value = serde_json::from_slice(&bytes)
        .map_err(anyhow::Error::from)
        .map_err(ExchangeError::Reply)?;
    if let Some(e) = reply.get("error") {
        if let Some(message) = reply["parameters"]["message"].as_str() {
            return Err(ExchangeError::Reply(anyhow::anyhow!("{message}")));
        }
        return Err(ExchangeError::Reply(anyhow::anyhow!(
            "{}",
            e.as_str().unwrap_or("Daemon request failed")
        )));
    }
    reply
        .get_mut("parameters")
        .map(Value::take)
        .context("missing reply parameters")
        .map_err(ExchangeError::Reply)
}

pub fn call(socket: &Path, method: &str, parameters: Value) -> Result<Value> {
    let (mut stream, mut reader) = connect(socket)?;
    Ok(exchange(&mut stream, &mut reader, method, &parameters)?)
}

pub fn call_typed<T: DeserializeOwned>(
    socket: &Path,
    method: &str,
    parameters: Value,
) -> Result<T> {
    Ok(serde_json::from_value(call(socket, method, parameters)?)?)
}

fn is_read_only_method(method: &str) -> bool {
    matches!(
        method,
        "Snapshot"
            | "Devices"
            | "Incidents"
            | "ActiveIncidents"
            | "Evidence"
            | "Samples"
            | "Energy"
            | "Tariffs"
            | "Policy"
    )
}

/// Persistent Unix socket connection for read-only daemon queries.
/// Reconnects once if a cached socket closed (idle timeout, request limit, or daemon restart).
/// Mutating or device-transaction methods are rejected here so they can never be replayed.
pub struct Connection {
    socket: PathBuf,
    channel: Option<(UnixStream, BufReader<UnixStream>)>,
}

impl Connection {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            channel: None,
        }
    }

    pub fn call_value(&mut self, method: &str, parameters: Value) -> Result<Value> {
        ensure!(
            is_read_only_method(method),
            "persistent Connection only allows read-only methods; use call() for {method}"
        );
        let reused = self.channel.is_some();
        if self.channel.is_none() {
            self.channel = Some(connect(&self.socket)?);
        }
        let (stream, reader) = self.channel.as_mut().unwrap();
        match exchange(stream, reader, method, &parameters) {
            Ok(value) => Ok(value),
            Err(ExchangeError::Reply(err)) => Err(err),
            Err(ExchangeError::Transport(first)) if reused => {
                self.channel = None;
                let (mut stream, mut reader) = connect(&self.socket).map_err(|_| first)?;
                let value = exchange(&mut stream, &mut reader, method, &parameters)?;
                self.channel = Some((stream, reader));
                Ok(value)
            }
            Err(ExchangeError::Transport(err)) => {
                self.channel = None;
                Err(err)
            }
        }
    }

    pub fn call_typed<T: DeserializeOwned>(
        &mut self,
        method: &str,
        parameters: Value,
    ) -> Result<T> {
        Ok(serde_json::from_value(
            self.call_value(method, parameters)?,
        )?)
    }
}

pub const SCHEMA: &str = include_str!("../interfaces/io.github.railwatch.Monitor1.varlink");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_connection_rejects_mutating_methods() {
        let mut conn = Connection::new(PathBuf::from("/nonexistent/control.sock"));
        for method in [
            "ApplyDevice",
            "ApplyCooling",
            "CoolingConfiguration",
            "Acknowledge",
            "SetCurrency",
            "SaveDailyTariff",
            "RemoveTariff",
            "SetPolicy",
        ] {
            let err = conn.call_value(method, json!({})).unwrap_err();
            assert!(err.to_string().contains("read-only"), "{method}: {err}");
        }
    }
}
