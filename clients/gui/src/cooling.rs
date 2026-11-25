use crate::{Action, App, localization, queue_action, strings};
use anyhow::{Context, Result, ensure};
use railwatch_client::SnapshotReply;
use railwatch_core::cooling::{
    ApplyCooling, ApplyDevice, CoolingConfiguration, CoolingMode, DeviceAction, SafeguardSettings,
};
use slint::ComponentHandle;
use std::sync::{Arc, Mutex, mpsc};

#[derive(Default)]
pub struct CoolingState {
    config: Option<CoolingConfiguration>,
    attachment: Option<(String, String)>,
    safeguard_initialized: bool,
    pending: Option<ApplyDevice>,
}

pub type SharedCooling = Arc<Mutex<CoolingState>>;

pub fn new_state() -> SharedCooling {
    Arc::new(Mutex::new(CoolingState::default()))
}

fn configuration(state: &SharedCooling) -> Result<CoolingConfiguration> {
    state
        .lock()
        .unwrap()
        .config
        .clone()
        .context("Read device settings first.")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Update {
    Refresh,
    FanApplied,
    SafeguardApplied,
    ActionAcknowledged,
}

pub fn receive(
    ui: &App,
    state: &SharedCooling,
    config: CoolingConfiguration,
    update: Update,
) -> Result<()> {
    let (same_attachment, safeguard_initialized) = {
        let guard = state.lock().unwrap();
        let same = guard
            .attachment
            .as_ref()
            .is_some_and(|(dev, sess)| dev == &config.device_id && sess == &config.session_id);
        (same, guard.safeguard_initialized)
    };
    let preserve = same_attachment && ui.get_cooling_dirty() && update != Update::FanApplied;
    let preserve_safeguard = same_attachment
        && safeguard_initialized
        && ui.get_safeguard_dirty()
        && update != Update::SafeguardApplied;
    let mode = if config.mode == Some(CoolingMode::Custom) {
        1
    } else {
        0
    };
    ui.set_cooling_mode_names(strings(if config.mode.is_some() {
        vec!["Firmware-controlled".into(), "Customized duty".into()]
    } else {
        vec!["Unverified device mode".into()]
    }));
    ui.set_cooling_original_mode(mode);
    ui.set_cooling_original_duty(i32::from(config.settings.duty_percent));
    ui.set_cooling_original_zero(config.settings.zero_fan);
    if !preserve {
        ui.set_cooling_mode(mode);
        ui.set_cooling_duty(i32::from(config.settings.duty_percent));
        ui.set_cooling_zero(config.settings.zero_fan);
    }
    ui.set_safeguard_loaded(config.safeguard.is_some());
    if let Some(safeguard) = config.safeguard {
        let locale = localization::current();
        let current = locale.number(f64::from(safeguard.settings.overcurrent_ma) / 1000., 3);
        let imbalance = locale.number(f64::from(safeguard.settings.imbalance_ma) / 1000., 3);
        ui.set_safeguard_original_enabled(safeguard.settings.enabled);
        ui.set_safeguard_original_current(current.clone().into());
        ui.set_safeguard_original_imbalance(imbalance.clone().into());
        ui.set_safeguard_original_ocp_delay(i32::from(safeguard.settings.overcurrent_delay));
        ui.set_safeguard_original_diff_delay(i32::from(safeguard.settings.imbalance_delay));
        ui.set_safeguard_original_warning(i32::from(safeguard.settings.warning_time));
        if !preserve_safeguard {
            ui.set_safeguard_enabled(safeguard.settings.enabled);
            ui.set_safeguard_current(current.into());
            ui.set_safeguard_imbalance(imbalance.into());
            ui.set_safeguard_ocp_delay(i32::from(safeguard.settings.overcurrent_delay));
            ui.set_safeguard_diff_delay(i32::from(safeguard.settings.imbalance_delay));
            ui.set_safeguard_warning(i32::from(safeguard.settings.warning_time));
        }
    }
    ui.set_device_review(false);
    ui.set_cooling_reason(config.reason.clone().into());
    ui.set_cooling_writable(config.writable && config.mode.is_some());
    {
        let mut guard = state.lock().unwrap();
        let has_safeguard = config.safeguard.is_some();
        guard.attachment = Some((config.device_id.clone(), config.session_id.clone()));
        guard.safeguard_initialized = if same_attachment {
            guard.safeguard_initialized || has_safeguard
        } else {
            has_safeguard
        };
        guard.config = Some(config);
        guard.pending = None;
    }
    ui.set_cooling_loaded(true);
    ui.set_cooling_busy(false);
    ui.set_cooling_review(false);
    ui.set_cooling_error("".into());
    ui.set_cooling_notice(
        if matches!(update, Update::FanApplied | Update::SafeguardApplied) {
            "Applied settings match device readback."
        } else if preserve || preserve_safeguard {
            "Settings read. Your edits are preserved."
        } else {
            "Device settings read."
        }
        .into(),
    );
    Ok(())
}

pub fn failed(ui: &App, state: &SharedCooling, message: String) {
    state.lock().unwrap().pending = None;
    ui.set_device_review(false);
    ui.set_cooling_busy(false);
    ui.set_cooling_review(false);
    ui.set_cooling_loaded(false);
    ui.set_cooling_notice("".into());
    ui.set_cooling_error(message.into());
}

pub fn command_failed(
    ui: &App,
    state: &SharedCooling,
    message: String,
    fresh: Option<CoolingConfiguration>,
) {
    if let Some(fresh) = fresh
        && receive(ui, state, fresh, Update::Refresh).is_ok()
    {
        ui.set_cooling_notice("Settings refreshed. No command was retried.".into());
        ui.set_cooling_error(message.into());
    } else {
        failed(
            ui,
            state,
            format!("{message} Read settings again before editing."),
        );
    }
}

pub fn check_attachment(ui: &App, state: &SharedCooling, reply: &SnapshotReply) {
    let (reconnected, temporary_stale) = {
        let guard = state.lock().unwrap();
        let Some((device_id, session_id)) = guard.attachment.as_ref() else {
            return;
        };
        let live_device = reply.snapshot.device.as_ref().map(|d| d.id.as_str());
        let live_session = reply
            .snapshot
            .telemetry
            .as_ref()
            .map(|t| t.session_id.as_str());
        let identity_changed =
            live_device != Some(device_id.as_str()) || live_session != Some(session_id.as_str());
        (identity_changed, !identity_changed && reply.stale)
    };
    if reconnected {
        let mut guard = state.lock().unwrap();
        guard.config = None;
        guard.attachment = None;
        guard.safeguard_initialized = false;
        drop(guard);
        failed(
            ui,
            state,
            "Device connection changed. Read settings again before editing.".into(),
        );
    } else if temporary_stale {
        // Keep attachment identity and unapplied drafts across brief stale ticks,
        // while closing open confirmations so stale values cannot be applied.
        state.lock().unwrap().pending = None;
        ui.set_cooling_review(false);
        ui.set_device_review(false);
    }
}

fn candidate(ui: &App, state: &SharedCooling) -> Result<ApplyCooling> {
    let config = configuration(state)?;
    ensure!(
        ui.get_cooling_loaded() && !ui.get_stale(),
        "Read fresh settings before applying."
    );
    ensure!(config.writable, "{}", config.reason);
    let mode = match ui.get_cooling_mode() {
        0 => CoolingMode::Firmware,
        1 => CoolingMode::Custom,
        _ => anyhow::bail!("Choose a supported fan mode."),
    };
    let duty = u8::try_from(ui.get_cooling_duty()).context("Invalid fan duty")?;
    ensure!(duty <= 100, "Fan duty must be between 0 and 100 percent.");
    Ok(ApplyCooling {
        device_id: config.device_id,
        session_id: config.session_id,
        expected: config.settings,
        mode,
        duty_percent: duty,
        zero_fan: ui.get_cooling_zero(),
    })
}

pub fn bind(ui: &App, state: SharedCooling, tx: mpsc::SyncSender<Action>) {
    bind_device(ui, state.clone(), tx.clone());
    let weak = ui.as_weak();
    let sender = tx.clone();
    ui.on_read_cooling(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_cooling_busy() {
            return;
        }
        if queue_action(&sender, &weak, Action::ReadCooling) {
            ui.set_cooling_busy(true);
            ui.set_cooling_review(false);
            ui.set_cooling_error("".into());
        }
    });
    let weak = ui.as_weak();
    let review_state = state.clone();
    ui.on_review_cooling(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        match candidate(&ui, &review_state) {
            Ok(change) => {
                let config = configuration(&review_state).unwrap();
                let mut changes = Vec::new();
                if config.mode != Some(change.mode) {
                    changes.push(format!(
                        "Control mode: {}",
                        if change.mode == CoolingMode::Firmware {
                            "Firmware-controlled"
                        } else {
                            "Customized duty"
                        }
                    ));
                }
                if change.mode == CoolingMode::Custom
                    && (change.duty_percent != config.settings.duty_percent
                        || config.mode != Some(change.mode))
                {
                    changes.push(format!("Requested fan duty: {}%", change.duty_percent));
                    if change.duty_percent == 0 {
                        changes.push(
                            "Warning: 0% custom duty stops the fan until the PSU's thermal protection overrides it."
                                .into(),
                        );
                    }
                }
                if change.zero_fan != config.settings.zero_fan {
                    changes.push(format!(
                        "Zero-fan mode: {}",
                        if change.zero_fan {
                            "Enabled"
                        } else {
                            "Disabled"
                        }
                    ));
                }
                review_state.lock().unwrap().pending = None;
                ui.set_device_review(false);
                ui.set_cooling_changes(strings(changes));
                ui.set_cooling_review(ui.get_cooling_dirty());
                ui.set_cooling_error("".into());
            }
            Err(e) => ui.set_cooling_error(format!("{e:#}").into()),
        }
    });
    let weak = ui.as_weak();
    ui.on_revert_cooling(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_cooling_busy() {
            return;
        }
        ui.set_cooling_mode(ui.get_cooling_original_mode());
        ui.set_cooling_duty(ui.get_cooling_original_duty());
        ui.set_cooling_zero(ui.get_cooling_original_zero());
        ui.set_cooling_review(false);
        ui.set_cooling_error("".into());
    });
    let weak = ui.as_weak();
    let apply_state = state;
    ui.on_apply_cooling(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_cooling_busy() || !ui.get_cooling_review() {
            return;
        }
        match candidate(&ui, &apply_state) {
            Ok(change) => {
                if queue_action(&tx, &weak, Action::ApplyCooling(change)) {
                    ui.set_cooling_busy(true);
                    ui.set_cooling_notice("".into());
                }
            }
            Err(e) => ui.set_cooling_error(format!("{e:#}").into()),
        }
    });
}

fn device_request(
    ui: &App,
    state: &SharedCooling,
    kind: i32,
) -> Result<(ApplyDevice, &'static str, Vec<String>)> {
    let config = configuration(state)?;
    ensure!(
        ui.get_cooling_loaded() && !ui.get_stale() && config.writable,
        "Read current device settings first."
    );
    let (action, title, changes) = match kind {
        0 => {
            let current = config.safeguard.context("Read safeguard settings first.")?;
            let locale = localization::current();
            let settings = SafeguardSettings {
                enabled: ui.get_safeguard_enabled(),
                overcurrent_ma: locale.parse_amperes_ma(&ui.get_safeguard_current())?,
                imbalance_ma: locale.parse_amperes_ma(&ui.get_safeguard_imbalance())?,
                overcurrent_delay: u8::try_from(ui.get_safeguard_ocp_delay())?,
                imbalance_delay: u8::try_from(ui.get_safeguard_diff_delay())?,
                warning_time: u8::try_from(ui.get_safeguard_warning())?,
            };
            settings.validate_change(current.settings)?;
            ensure!(
                settings != current.settings,
                "No protection settings have changed."
            );
            let changes = vec![
                format!(
                    "GPU Safeguard: {}",
                    if settings.enabled {
                        "Enabled"
                    } else {
                        "Disabled"
                    }
                ),
                format!(
                    "Current limit: {} A; imbalance limit: {} A",
                    ui.get_safeguard_current(),
                    ui.get_safeguard_imbalance()
                ),
                format!(
                    "Overcurrent delay: {} s; imbalance delay: {} s; warning duration: {} s",
                    settings.overcurrent_delay, settings.imbalance_delay, settings.warning_time
                ),
                "Changes affect the PSU's hardware protection. Save to PSU is a separate action."
                    .into(),
            ];
            (
                DeviceAction::Safeguard {
                    expected: current.raw,
                    settings,
                },
                "Review protection changes",
                changes,
            )
        }
        1 => (
            DeviceAction::Buzzer,
            "Switch hardware buzzer",
            vec![
                "Send the buzzer-switch command once. The PSU does not report the resulting on/off state."
                    .into(),
            ],
        ),
        2 => {
            ensure!(!ui.get_cooling_dirty(), "Apply or revert fan edits before saving.");
            ensure!(
                !ui.get_safeguard_dirty(),
                "Review and apply protection edits before saving."
            );
            let safeguard = config.safeguard.context("Read safeguard settings first.")?;
            (
                DeviceAction::Save {
                    expected_fan: config.settings,
                    expected_safeguard: safeguard.raw,
                },
                "Save applied settings to PSU",
                vec![
                    "Persist the settings currently applied to the device. Unapplied edits are excluded."
                        .into(),
                ],
            )
        }
        _ => anyhow::bail!("Unknown device action."),
    };
    Ok((
        ApplyDevice {
            device_id: config.device_id,
            session_id: config.session_id,
            action,
        },
        title,
        changes,
    ))
}

fn bind_device(ui: &App, state: SharedCooling, tx: mpsc::SyncSender<Action>) {
    let weak = ui.as_weak();
    let revert_state = state.clone();
    ui.on_revert_safeguard(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_cooling_busy() {
            return;
        }
        ui.set_safeguard_enabled(ui.get_safeguard_original_enabled());
        ui.set_safeguard_current(ui.get_safeguard_original_current());
        ui.set_safeguard_imbalance(ui.get_safeguard_original_imbalance());
        ui.set_safeguard_ocp_delay(ui.get_safeguard_original_ocp_delay());
        ui.set_safeguard_diff_delay(ui.get_safeguard_original_diff_delay());
        ui.set_safeguard_warning(ui.get_safeguard_original_warning());
        revert_state.lock().unwrap().pending = None;
        ui.set_device_review(false);
    });
    let weak = ui.as_weak();
    let review_state = state.clone();
    ui.on_review_device(move |kind| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_cooling_busy() {
            return;
        }
        review_state.lock().unwrap().pending = None;
        ui.set_device_review(false);
        ui.set_cooling_review(false);
        match device_request(&ui, &review_state, kind) {
            Ok((request, title, changes)) => {
                review_state.lock().unwrap().pending = Some(request);
                ui.set_device_review_title(title.into());
                ui.set_device_changes(strings(changes));
                ui.set_device_review(true);
                ui.set_cooling_error("".into());
            }
            Err(e) => ui.set_cooling_error(format!("{e:#}").into()),
        }
    });
    let weak = ui.as_weak();
    let apply_state = state;
    ui.on_apply_device(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_cooling_busy()
            || !ui.get_device_review()
            || !ui.get_cooling_loaded()
            || ui.get_stale()
        {
            return;
        }
        let pending = apply_state.lock().unwrap().pending.clone();
        match pending {
            Some(request) => {
                if queue_action(&tx, &weak, Action::ApplyDevice(request)) {
                    ui.set_cooling_busy(true);
                    ui.set_cooling_notice("".into());
                }
            }
            None => failed(&ui, &apply_state, "Review the action again.".into()),
        }
    });
}
