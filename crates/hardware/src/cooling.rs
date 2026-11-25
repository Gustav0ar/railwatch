//! Device control values follow MSI's PSU API; see docs/psu-controls.md.
use crate::{HidDevice, WriteNotAccepted};
use anyhow::{Context, Result, ensure};
use railwatch_core::cooling::{
    ApplyCooling, ApplyDevice, CoolingConfiguration, CoolingMode, DeviceAction, FanSettings,
    SafeguardConfiguration, SafeguardSettings,
};
use railwatch_protocol::{READ, response};

#[derive(Clone, Copy)]
struct FanProfile {
    firmware: u8,
    custom: u8,
}

fn fan_profile(pid: u16) -> Option<FanProfile> {
    match pid {
        0x808c | 0xaa6f => Some(FanProfile {
            firmware: 1,
            custom: 3,
        }),
        _ => None,
    }
}
impl FanProfile {
    fn mode(self, raw: u8) -> Option<CoolingMode> {
        if raw == self.firmware {
            Some(CoolingMode::Firmware)
        } else if raw == self.custom {
            Some(CoolingMode::Custom)
        } else {
            None
        }
    }
}

trait CoolingTransport {
    fn read_settings(&mut self) -> Result<FanSettings>;
    fn write_fan(&mut self, value: [u8; 3]) -> Result<()>;
    fn write_zero_fan(&mut self, value: bool) -> Result<()>;
    fn read_safeguard(&mut self) -> Result<[u8; 8]>;
    fn write_safeguard(&mut self, value: [u8; 8]) -> Result<()>;
    fn device_action(&mut self, command: u8) -> Result<()>;
}

fn write_result(result: Result<()>, name: &str) -> Result<()> {
    result.map_err(|error| {
        if error.is::<WriteNotAccepted>() {
            anyhow::anyhow!("The PSU did not accept the {name} command. It was not resent.")
        } else {
            error.context(format!("{name} command outcome is unknown. It was not retried; read settings before trying again."))
        }
    })
}

fn apply(
    transport: &mut impl CoolingTransport,
    profile: Option<FanProfile>,
    change: &ApplyCooling,
) -> Result<FanSettings> {
    let profile = profile.context("Fan writes are unavailable: this model's mode mapping and write behavior are not verified.")?;
    ensure!(
        change.duty_percent <= 100,
        "Fan duty must be between 0 and 100 percent."
    );
    let current = transport.read_settings()?;
    ensure!(
        current == change.expected,
        "Device settings changed. Read settings again before applying."
    );
    ensure!(
        profile.mode(current.mode_raw).is_some(),
        "The current fan mode is unknown; no settings were changed."
    );
    let target = FanSettings {
        mode_raw: match change.mode {
            CoolingMode::Firmware => profile.firmware,
            CoolingMode::Custom => profile.custom,
        },
        // MSI sends zero duty in firmware mode. Nonzero duty can reject the mode change.
        reserved: current.reserved,
        duty_percent: if change.mode == CoolingMode::Custom {
            change.duty_percent
        } else {
            0
        },
        zero_fan: change.zero_fan,
    };
    let mut observed_zero_fan = current.zero_fan;
    if (current.mode_raw, current.duty_percent) != (target.mode_raw, target.duty_percent) {
        write_result(
            transport.write_fan([target.mode_raw, target.reserved, target.duty_percent]),
            "fan",
        )?;
        let observed = transport
            .read_settings()
            .context("Fan write sent, but readback failed. Read settings before trying again.")?;
        // Firmware may change zero-fan as a side effect of switching fan mode. Verify the
        // 0x41 fields here, then use observed.zero_fan to decide whether 0x43 is needed.
        ensure!(
            observed.mode_raw == target.mode_raw
                && observed.reserved == target.reserved
                && observed.duty_percent == target.duty_percent,
            "Fan readback did not match. No further writes were sent; read settings again."
        );
        observed_zero_fan = observed.zero_fan;
    }
    if observed_zero_fan != target.zero_fan {
        write_result(transport.write_zero_fan(target.zero_fan), "zero-fan")?;
    }
    let observed = transport
        .read_settings()
        .context("Settings may have changed, but final readback failed. Read settings again.")?;
    ensure!(
        observed == target,
        "Settings readback did not match. Read settings before trying again."
    );
    Ok(observed)
}

fn decode_safeguard(raw: [u8; 8]) -> Result<SafeguardConfiguration> {
    use railwatch_protocol::{Scale, unsigned_linear11};
    ensure!(raw[0] <= 1, "Unknown safeguard enable value.");
    Ok(SafeguardConfiguration {
        raw,
        settings: SafeguardSettings {
            enabled: raw[0] == 1,
            overcurrent_ma: u16::try_from(unsigned_linear11(
                u16::from_le_bytes([raw[1], raw[2]]),
                Scale::Milli,
            ))?,
            imbalance_ma: u16::try_from(unsigned_linear11(
                u16::from_le_bytes([raw[3], raw[4]]),
                Scale::Milli,
            ))?,
            overcurrent_delay: raw[5],
            imbalance_delay: raw[6],
            warning_time: raw[7],
        },
    })
}

fn encode_safeguard(current: [u8; 8], settings: SafeguardSettings) -> Result<[u8; 8]> {
    let original = decode_safeguard(current)?.settings;
    settings.validate_change(original)?;
    let mut target = current;
    target[0] = u8::from(settings.enabled);
    for (index, old, new) in [
        (1, original.overcurrent_ma, settings.overcurrent_ma),
        (3, original.imbalance_ma, settings.imbalance_ma),
    ] {
        if old != new {
            let raw = 0xe000 | (u32::from(new) * 16 / 1000) as u16;
            target[index..index + 2].copy_from_slice(&raw.to_le_bytes());
        }
    }
    target[5] = settings.overcurrent_delay;
    target[6] = settings.imbalance_delay;
    target[7] = settings.warning_time;
    Ok(target)
}

fn apply_device(transport: &mut impl CoolingTransport, action: &DeviceAction) -> Result<()> {
    match *action {
        DeviceAction::Safeguard { expected, settings } => {
            let target = encode_safeguard(expected, settings)?;
            ensure!(
                transport.read_safeguard()? == expected,
                "Safeguard settings changed. Read settings again."
            );
            if target != expected {
                write_result(transport.write_safeguard(target), "safeguard")?;
            }
            ensure!(
                transport.read_safeguard()? == target,
                "Safeguard readback did not match. Read settings again."
            );
        }
        DeviceAction::Buzzer => write_result(transport.device_action(0xc2), "buzzer")?,
        DeviceAction::Save {
            expected_fan,
            expected_safeguard,
        } => {
            ensure!(
                transport.read_settings()? == expected_fan
                    && transport.read_safeguard()? == expected_safeguard,
                "Device settings changed. Read settings before saving."
            );
            write_result(transport.device_action(0xf1), "save")?;
        }
    }
    Ok(())
}

impl HidDevice {
    fn fan_profile(&self) -> Option<FanProfile> {
        fan_profile(self.info.pid)
    }
    fn build_configuration(
        &self,
        session_id: &str,
        settings: FanSettings,
        safeguard: Option<SafeguardConfiguration>,
    ) -> CoolingConfiguration {
        let profile = self.fan_profile();
        let reason = match (profile.is_some(), safeguard.is_some()) {
            (true, true) => "The PSU may override the requested duty for cooling protection.",
            (true, false) => {
                "The PSU may override the requested duty for cooling protection. GPU Safeguard settings could not be read."
            }
            (false, _) => "Fan control is not supported for this model.",
        };
        CoolingConfiguration {
            device_id: self.info.id.clone(),
            session_id: session_id.into(),
            settings,
            mode: profile.and_then(|p| p.mode(settings.mode_raw)),
            writable: profile.is_some(),
            safeguard,
            reason: reason.into(),
        }
    }
    pub fn cooling_configuration(&mut self, session_id: &str) -> Result<CoolingConfiguration> {
        let settings = self.read_settings()?;
        let safeguard = self.read_safeguard().and_then(decode_safeguard).ok();
        Ok(self.build_configuration(session_id, settings, safeguard))
    }
    pub fn apply_device(
        &mut self,
        change: &ApplyDevice,
        session_id: &str,
    ) -> Result<CoolingConfiguration> {
        ensure!(
            change.device_id == self.info.id && change.session_id == session_id,
            "The device reconnected or changed. Read settings again."
        );
        ensure!(
            self.fan_profile().is_some(),
            "Device controls are unsupported for this model."
        );
        apply_device(self, &change.action)?;
        let action_name = match change.action {
            DeviceAction::Safeguard { .. } => "safeguard",
            DeviceAction::Buzzer => "buzzer",
            DeviceAction::Save { .. } => "save",
        };
        self.cooling_configuration(session_id).with_context(|| {
            format!(
                "The {action_name} command was acknowledged by the PSU, but refreshing settings failed. Do not retry automatically; read settings first."
            )
        })
    }
    pub fn apply_cooling(
        &mut self,
        change: &ApplyCooling,
        session_id: &str,
    ) -> Result<CoolingConfiguration> {
        ensure!(
            change.device_id == self.info.id && change.session_id == session_id,
            "The device reconnected or changed. Read settings again before applying."
        );
        let profile = self.fan_profile();
        let observed = apply(self, profile, change)?;
        let safeguard = self.read_safeguard().and_then(decode_safeguard).ok();
        Ok(self.build_configuration(session_id, observed, safeguard))
    }
}
impl CoolingTransport for HidDevice {
    fn read_settings(&mut self) -> Result<FanSettings> {
        let fan = self.read(0x41)?;
        let fan = response(&fan, READ, 0x41, 3)?;
        let duty = self.read(0x42)?;
        let duty = response(&duty, READ, 0x42, 4)?;
        ensure!(
            fan[2] <= 100 && duty[3] <= 1,
            "Invalid cooling settings returned by PSU."
        );
        Ok(FanSettings {
            mode_raw: fan[0],
            reserved: fan[1],
            duty_percent: fan[2],
            zero_fan: duty[3] == 1,
        })
    }
    fn write_fan(&mut self, value: [u8; 3]) -> Result<()> {
        self.exchange(0x50, 0x41, &value).map(|_| ())
    }
    fn write_zero_fan(&mut self, value: bool) -> Result<()> {
        self.exchange(0x50, 0x43, &[u8::from(value)]).map(|_| ())
    }
    fn read_safeguard(&mut self) -> Result<[u8; 8]> {
        let report = self.read(0xc0)?;
        Ok(response(&report, READ, 0xc0, 8)?.try_into()?)
    }
    fn write_safeguard(&mut self, value: [u8; 8]) -> Result<()> {
        self.exchange(0x50, 0xc0, &value).map(|_| ())
    }
    fn device_action(&mut self, command: u8) -> Result<()> {
        self.exchange(0x50, command, &[]).map(|_| ())
    }
}

/// The simulator exercises the same compare/write/readback logic, without a HID descriptor.
pub struct SimulatedCooling {
    settings: FanSettings,
    safeguard: [u8; 8],
}
impl Default for SimulatedCooling {
    fn default() -> Self {
        Self {
            safeguard: [1, 192, 224, 88, 224, 20, 20, 180],
            settings: FanSettings {
                mode_raw: 1,
                reserved: 0,
                duty_percent: 40,
                zero_fan: true,
            },
        }
    }
}
const SIMULATED_PROFILE: FanProfile = FanProfile {
    firmware: 1,
    custom: 3,
};
impl SimulatedCooling {
    pub fn configuration(&self, device_id: &str, session_id: &str) -> CoolingConfiguration {
        CoolingConfiguration {
            device_id: device_id.into(),
            session_id: session_id.into(),
            settings: self.settings,
            mode: SIMULATED_PROFILE.mode(self.settings.mode_raw),
            writable: true,
            reason: "Simulated device. No physical PSU writes.".into(),
            safeguard: Some(
                decode_safeguard(self.safeguard).expect("validated simulator settings"),
            ),
        }
    }
    pub fn apply_device(
        &mut self,
        change: &ApplyDevice,
        device_id: &str,
        session_id: &str,
    ) -> Result<CoolingConfiguration> {
        ensure!(
            change.device_id == device_id && change.session_id == session_id,
            "The device reconnected or changed. Read settings again."
        );
        apply_device(self, &change.action)?;
        Ok(self.configuration(device_id, session_id))
    }
    pub fn apply(
        &mut self,
        change: &ApplyCooling,
        device_id: &str,
        session_id: &str,
    ) -> Result<CoolingConfiguration> {
        ensure!(
            change.device_id == device_id && change.session_id == session_id,
            "The device reconnected or changed. Read settings again before applying."
        );
        apply(self, Some(SIMULATED_PROFILE), change)?;
        Ok(self.configuration(device_id, session_id))
    }
}
impl CoolingTransport for SimulatedCooling {
    fn read_settings(&mut self) -> Result<FanSettings> {
        Ok(self.settings)
    }
    fn write_fan(&mut self, value: [u8; 3]) -> Result<()> {
        self.settings.mode_raw = value[0];
        self.settings.reserved = value[1];
        self.settings.duty_percent = value[2];
        Ok(())
    }
    fn write_zero_fan(&mut self, value: bool) -> Result<()> {
        self.settings.zero_fan = value;
        Ok(())
    }
    fn read_safeguard(&mut self) -> Result<[u8; 8]> {
        Ok(self.safeguard)
    }
    fn write_safeguard(&mut self, value: [u8; 8]) -> Result<()> {
        self.safeguard = value;
        Ok(())
    }
    fn device_action(&mut self, _command: u8) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negative_reply_and_lost_reply_have_distinct_errors() {
        let rejected = write_result(Err(WriteNotAccepted(0xc2).into()), "buzzer")
            .unwrap_err()
            .to_string();
        assert!(rejected.contains("did not accept the buzzer"));
        assert!(!rejected.contains("unknown"));
        let timeout = write_result(Err(anyhow::anyhow!("timeout")), "buzzer")
            .unwrap_err()
            .to_string();
        assert!(timeout.contains("outcome is unknown"));
    }
    struct Fake {
        state: SimulatedCooling,
        writes: usize,
        fail: bool,
        mismatch: bool,
    }
    impl CoolingTransport for Fake {
        fn read_settings(&mut self) -> Result<FanSettings> {
            self.state.read_settings()
        }
        fn write_fan(&mut self, value: [u8; 3]) -> Result<()> {
            self.writes += 1;
            if self.fail {
                anyhow::bail!("timeout");
            }
            if !self.mismatch {
                self.state.write_fan(value)?;
            }
            Ok(())
        }
        fn write_zero_fan(&mut self, value: bool) -> Result<()> {
            self.writes += 1;
            self.state.write_zero_fan(value)
        }
        fn read_safeguard(&mut self) -> Result<[u8; 8]> {
            self.state.read_safeguard()
        }
        fn write_safeguard(&mut self, value: [u8; 8]) -> Result<()> {
            self.writes += 1;
            if self.fail {
                anyhow::bail!("timeout");
            }
            if !self.mismatch {
                self.state.write_safeguard(value)?;
            }
            Ok(())
        }
        fn device_action(&mut self, _command: u8) -> Result<()> {
            self.writes += 1;
            if self.fail {
                anyhow::bail!("timeout");
            }
            Ok(())
        }
    }
    #[test]
    fn cooling_requires_profile_current_state_and_observed_readback() {
        let mut t = Fake {
            state: SimulatedCooling::default(),
            writes: 0,
            fail: false,
            mismatch: false,
        };
        t.state.settings.reserved = 17;
        let change = ApplyCooling {
            device_id: "test".into(),
            session_id: "session".into(),
            expected: t.state.settings,
            mode: CoolingMode::Custom,
            duty_percent: 55,
            zero_fan: false,
        };
        assert!(apply(&mut t, None, &change).is_err());
        assert_eq!(t.writes, 0);
        let mut invalid = change.clone();
        invalid.duty_percent = 101;
        assert!(apply(&mut t, Some(SIMULATED_PROFILE), &invalid).is_err());
        assert_eq!(t.writes, 0);
        t.fail = true;
        assert!(
            apply(&mut t, Some(SIMULATED_PROFILE), &change)
                .unwrap_err()
                .to_string()
                .contains("unknown")
        );
        assert_eq!(t.writes, 1);
        t.fail = false;
        t.mismatch = true;
        assert!(apply(&mut t, Some(SIMULATED_PROFILE), &change).is_err());
        assert_eq!(t.writes, 2);
        t.mismatch = false;
        let observed = apply(&mut t, Some(SIMULATED_PROFILE), &change).unwrap();
        assert_eq!(observed.reserved, 17);
        assert_eq!(observed.duty_percent, 55);
        assert!(!observed.zero_fan);
        assert_eq!(t.writes, 4);
        assert!(apply(&mut t, Some(SIMULATED_PROFILE), &change).is_err());
        assert_eq!(t.writes, 4);
        let mut firmware = change;
        firmware.expected = observed;
        firmware.mode = CoolingMode::Firmware;
        firmware.duty_percent = 0;
        assert_eq!(
            apply(&mut t, Some(SIMULATED_PROFILE), &firmware)
                .unwrap()
                .duty_percent,
            0
        );
    }

    #[test]
    fn ts_models_use_vendor_fan_modes() {
        for pid in [0x808c, 0xaa6f] {
            let profile = fan_profile(pid).expect("TS fan controls must be available");
            assert_eq!(profile.mode(1), Some(CoolingMode::Firmware));
            assert_eq!(profile.mode(3), Some(CoolingMode::Custom));
            assert_eq!(profile.mode(0), None);
        }
        assert!(fan_profile(0x56d4).is_none());
    }

    #[test]
    fn safeguard_bounds_reject_before_writing_and_accept_endpoints() {
        let mut t = Fake {
            state: SimulatedCooling::default(),
            writes: 0,
            fail: false,
            mismatch: false,
        };
        let original = decode_safeguard(t.state.safeguard).unwrap().settings;
        let invalid = [
            SafeguardSettings {
                overcurrent_ma: 9_999,
                ..original
            },
            SafeguardSettings {
                overcurrent_ma: 14_001,
                ..original
            },
            SafeguardSettings {
                imbalance_ma: 3_999,
                ..original
            },
            SafeguardSettings {
                imbalance_ma: 8_001,
                ..original
            },
            SafeguardSettings {
                overcurrent_delay: 4,
                ..original
            },
            SafeguardSettings {
                overcurrent_delay: 31,
                ..original
            },
            SafeguardSettings {
                imbalance_delay: 4,
                ..original
            },
            SafeguardSettings {
                imbalance_delay: 31,
                ..original
            },
            SafeguardSettings {
                warning_time: 29,
                ..original
            },
            SafeguardSettings {
                warning_time: 241,
                ..original
            },
            SafeguardSettings {
                overcurrent_ma: 13_001,
                ..original
            },
            SafeguardSettings {
                imbalance_ma: 5_501,
                ..original
            },
        ];
        for settings in invalid {
            let action = DeviceAction::Safeguard {
                expected: t.state.safeguard,
                settings,
            };
            assert!(apply_device(&mut t, &action).is_err(), "{settings:?}");
            assert_eq!(t.writes, 0);
        }
        for settings in [
            SafeguardSettings {
                enabled: false,
                overcurrent_ma: 10_000,
                imbalance_ma: 4_000,
                overcurrent_delay: 5,
                imbalance_delay: 5,
                warning_time: 30,
            },
            SafeguardSettings {
                enabled: true,
                overcurrent_ma: 14_000,
                imbalance_ma: 8_000,
                overcurrent_delay: 30,
                imbalance_delay: 30,
                warning_time: 240,
            },
            SafeguardSettings {
                overcurrent_ma: 13_125,
                ..original
            },
        ] {
            let action = DeviceAction::Safeguard {
                expected: t.state.safeguard,
                settings,
            };
            apply_device(&mut t, &action).unwrap();
            assert_eq!(
                decode_safeguard(t.state.safeguard).unwrap().settings,
                settings
            );
        }
        assert_eq!(t.writes, 3);
    }

    #[test]
    fn safeguard_preserves_fractional_limits_and_checks_readback() {
        let mut t = Fake {
            state: SimulatedCooling::default(),
            writes: 0,
            fail: false,
            mismatch: false,
        };
        let original = t.state.safeguard;
        let config = decode_safeguard(original).unwrap();
        assert_eq!(config.settings.overcurrent_ma, 12_000);
        assert_eq!(config.settings.imbalance_ma, 5_500);
        let mut settings = config.settings;
        settings.overcurrent_ma = 13_000;
        let action = DeviceAction::Safeguard {
            expected: original,
            settings,
        };
        t.mismatch = true;
        assert!(apply_device(&mut t, &action).is_err());
        assert_eq!(t.writes, 1);
        t.mismatch = false;
        apply_device(&mut t, &action).unwrap();
        assert_eq!(t.state.safeguard, [1, 208, 224, 88, 224, 20, 20, 180]);
        assert!(apply_device(&mut t, &action).is_err());
        assert_eq!(t.writes, 2);
        settings.overcurrent_ma = 15_000;
        assert!(
            apply_device(
                &mut t,
                &DeviceAction::Safeguard {
                    expected: original,
                    settings
                }
            )
            .is_err()
        );
        assert_eq!(t.writes, 2);
        let save = DeviceAction::Save {
            expected_fan: t.state.settings,
            expected_safeguard: t.state.safeguard,
        };
        apply_device(&mut t, &save).unwrap();
        assert_eq!(t.writes, 3);
        t.fail = true;
        assert!(apply_device(&mut t, &DeviceAction::Buzzer).is_err());
        assert_eq!(t.writes, 4);
    }

    #[test]
    fn coupled_zero_fan_transition_avoids_spurious_mismatch() {
        struct CoupledFirmware {
            state: SimulatedCooling,
            fan_writes: usize,
            zero_fan_writes: usize,
        }
        impl CoolingTransport for CoupledFirmware {
            fn read_settings(&mut self) -> Result<FanSettings> {
                self.state.read_settings()
            }
            fn write_fan(&mut self, value: [u8; 3]) -> Result<()> {
                self.fan_writes += 1;
                self.state.write_fan(value)?;
                // Simulate firmware clearing zero-fan automatically when entering custom mode.
                if value[0] == SIMULATED_PROFILE.custom {
                    self.state.settings.zero_fan = false;
                }
                Ok(())
            }
            fn write_zero_fan(&mut self, value: bool) -> Result<()> {
                self.zero_fan_writes += 1;
                self.state.write_zero_fan(value)
            }
            fn read_safeguard(&mut self) -> Result<[u8; 8]> {
                self.state.read_safeguard()
            }
            fn write_safeguard(&mut self, value: [u8; 8]) -> Result<()> {
                self.state.write_safeguard(value)
            }
            fn device_action(&mut self, command: u8) -> Result<()> {
                self.state.device_action(command)
            }
        }
        let mut t = CoupledFirmware {
            state: SimulatedCooling::default(),
            fan_writes: 0,
            zero_fan_writes: 0,
        };
        let change = ApplyCooling {
            device_id: "test".into(),
            session_id: "session".into(),
            expected: t.state.settings,
            mode: CoolingMode::Custom,
            duty_percent: 55,
            zero_fan: false,
        };
        let observed = apply(&mut t, Some(SIMULATED_PROFILE), &change).unwrap();
        assert_eq!(observed.mode_raw, SIMULATED_PROFILE.custom);
        assert_eq!(observed.duty_percent, 55);
        assert!(!observed.zero_fan);
        assert_eq!(t.fan_writes, 1);
        assert_eq!(t.zero_fan_writes, 0);

        // When the user keeps zero-fan enabled across the mode switch, 0x43 restores it.
        let mut keep_zero = CoupledFirmware {
            state: SimulatedCooling::default(),
            fan_writes: 0,
            zero_fan_writes: 0,
        };
        let change_keep = ApplyCooling {
            device_id: "test".into(),
            session_id: "session".into(),
            expected: keep_zero.state.settings,
            mode: CoolingMode::Custom,
            duty_percent: 55,
            zero_fan: true,
        };
        let observed = apply(&mut keep_zero, Some(SIMULATED_PROFILE), &change_keep).unwrap();
        assert_eq!(observed.mode_raw, SIMULATED_PROFILE.custom);
        assert_eq!(observed.duty_percent, 55);
        assert!(observed.zero_fan);
        assert_eq!(keep_zero.fan_writes, 1);
        assert_eq!(keep_zero.zero_fan_writes, 1);
    }
}
