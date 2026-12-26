use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    Ts,
    T,
    P,
}

pub fn family(pid: u16) -> Option<Family> {
    match pid {
        0x808c | 0xaa6f => Some(Family::Ts),
        0xc9eb => Some(Family::T),
        0x56d4 | 0xe749 => Some(Family::P),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Rail {
    pub label: String,
    pub voltage_mv: i64,
    pub current_ma: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fan {
    pub rpm: i64,
    pub mode_raw: Option<u8>,
    pub requested_duty_percent: Option<u8>,
    pub actual_duty_percent: Option<u8>,
    pub calculated_duty_percent: Option<u8>,
    pub zero_fan: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FaultSnapshot {
    pub status_raw: u8,
    pub runtime_seconds: u32,
    pub lifetime_seconds: u32,
    pub currents_ma: [i64; 6],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Telemetry {
    pub device_id: String,
    pub session_id: String,
    pub sequence: u64,
    pub captured_at_ms: i64,
    pub monotonic_ms: u64,
    pub power_uw: i64,
    pub efficiency_millipercent: i64,
    pub temperature_mc: i64,
    pub rails: Vec<Rail>,
    pub connector_currents_ma: Vec<[i64; 6]>,
    pub fan: Fan,
    pub alerts_raw: Vec<u8>,
    pub alert_names: Vec<String>,
    pub safeguards: Vec<FaultSnapshot>,
    pub session_seconds: Option<u32>,
    pub lifetime_seconds: Option<u32>,
    pub input_voltage_mv: Option<i64>,
    pub group_errors: Vec<String>,
}

impl Telemetry {
    pub fn estimated_input_uw(&self) -> Option<i64> {
        (self.efficiency_millipercent > 0 && self.efficiency_millipercent <= 100_000)
            .then(|| self.power_uw * 100_000 / self.efficiency_millipercent)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub model: String,
    pub pid: u16,
    pub serial: Option<String>,
    pub revision: Option<String>,
    pub path: String,
    pub backend: String,
    pub simulated: bool,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub imbalance_enabled: bool,
    pub minimum_connector_ma: i64,
    pub deviation_percent: u32,
    pub clear_deviation_percent: u32,
    pub minimum_spread_ma: i64,
    pub trigger_ms: u64,
    pub recovery_ms: u64,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            imbalance_enabled: true,
            minimum_connector_ma: 6000,
            deviation_percent: 40,
            clear_deviation_percent: 20,
            minimum_spread_ma: 500,
            trigger_ms: 3000,
            recovery_ms: 5000,
        }
    }
}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1000..=100_000).contains(&self.minimum_connector_ma),
            "minimum connector load must be 1000..100000 mA"
        );
        ensure!(
            (1..=500).contains(&self.deviation_percent)
                && self.clear_deviation_percent < self.deviation_percent,
            "invalid deviation hysteresis"
        );
        ensure!(
            (1..=20_000).contains(&self.minimum_spread_ma),
            "invalid spread threshold"
        );
        ensure!(
            (500..=60_000).contains(&self.trigger_ms) && (500..=60_000).contains(&self.recovery_ms),
            "durations must be 500..60000 ms"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    pub id: String,
    pub device_id: String,
    pub kind: String,
    pub source: String,
    pub severity: String,
    pub message: String,
    pub started_at_ms: i64,
    pub recovered_at_ms: Option<i64>,
    pub acknowledged_at_ms: Option<i64>,
    pub policy: Option<Policy>,
    pub trigger_sample: Telemetry,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub device: Option<DeviceInfo>,
    pub telemetry: Option<Telemetry>,
    pub connected: bool,
    pub last_error: Option<String>,
    pub storage_error: Option<String>,
    pub dropped_samples: u64,
    pub dropped_incident_updates: u64,
    pub dropped_evidence_samples: u64,
    pub truncated_evidence_windows: u64,
    pub active_incidents: Vec<Incident>,
    pub policy_revision: u64,
    pub policy: Policy,
    pub last_persisted_at_ms: Option<i64>,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordedDevice {
    pub id: String,
    pub first_recorded_ms: i64,
    pub last_recorded_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnergySummary {
    pub period: String,
    pub output_kwh: f64,
    pub estimated_input_kwh: f64,
    pub output_observed_ms: i64,
    pub input_observed_ms: i64,
    pub priced_observed_ms: i64,
    pub cost: Option<String>,
    pub currency: Option<String>,
    pub incomplete_pricing: bool,
}
