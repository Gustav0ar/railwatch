//! Cooling settings are device state; desktop drafts never change hardware implicitly.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoolingMode {
    Firmware,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanSettings {
    pub mode_raw: u8,
    pub reserved: u8,
    pub duty_percent: u8,
    pub zero_fan: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoolingConfiguration {
    pub device_id: String,
    pub session_id: String,
    pub settings: FanSettings,
    pub mode: Option<CoolingMode>,
    pub writable: bool,
    pub reason: String,
    #[serde(default)]
    pub safeguard: Option<SafeguardConfiguration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeguardSettings {
    pub enabled: bool,
    pub overcurrent_ma: u16,
    pub imbalance_ma: u16,
    /// Sustained overcurrent duration before the alarm, in whole seconds.
    pub overcurrent_delay: u8,
    /// Sustained current imbalance duration before the alarm, in whole seconds.
    pub imbalance_delay: u8,
    /// Warning duration after the alarm triggers, in whole seconds.
    pub warning_time: u8,
}

impl SafeguardSettings {
    /// Shared by GUI review and device writes. Unchanged current words are preserved.
    pub fn validate_change(self, original: Self) -> Result<()> {
        for (name, value, min, max) in [
            ("Current limit", self.overcurrent_ma, 10_000, 14_000),
            ("Imbalance limit", self.imbalance_ma, 4_000, 8_000),
        ] {
            ensure!(
                (min..=max).contains(&value),
                "{name} must be between {} and {} A.",
                min / 1000,
                max / 1000
            );
        }
        for (name, value, min, max) in [
            ("Overcurrent delay", self.overcurrent_delay, 5, 30),
            ("Imbalance delay", self.imbalance_delay, 5, 30),
            ("Warning duration", self.warning_time, 30, 240),
        ] {
            ensure!(
                (min..=max).contains(&value),
                "{name} must be between {min} and {max} seconds."
            );
        }
        for (name, old, new) in [
            (
                "Current limit",
                original.overcurrent_ma,
                self.overcurrent_ma,
            ),
            ("Imbalance limit", original.imbalance_ma, self.imbalance_ma),
        ] {
            ensure!(
                old == new || u32::from(new) * 16 % 1000 == 0,
                "{name} cannot be represented exactly. Use increments of 0.125 A."
            );
        }
        Ok(())
    }
}

/// Parse an ASCII ampere value into integer milliamperes without rounding.
pub fn parse_amperes_ma(value: &str) -> Result<u16> {
    let ma = crate::pricing::parse_scaled_decimal(value, 3, 65, "Current")?;
    ensure!(
        ma <= i64::from(u16::MAX),
        "Current exceeds supported range."
    );
    Ok(ma as u16)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SafeguardConfiguration {
    pub raw: [u8; 8],
    pub settings: SafeguardSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceAction {
    Safeguard {
        expected: [u8; 8],
        settings: SafeguardSettings,
    },
    Buzzer,
    Save {
        expected_fan: FanSettings,
        expected_safeguard: [u8; 8],
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyDevice {
    pub device_id: String,
    pub session_id: String,
    pub action: DeviceAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyCooling {
    pub device_id: String,
    pub session_id: String,
    pub expected: FanSettings,
    pub mode: CoolingMode,
    pub duty_percent: u8,
    pub zero_fan: bool,
}
