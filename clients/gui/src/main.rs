use anyhow::{Context, Result};
use chrono::TimeZone;
use chrono_tz::Tz;
use clap::Parser;
use railwatch_client::{
    Connection, CoolingReply, CurrencyReply, DevicesReply, EnergyReply, EvidenceReply,
    IncidentSummary, IncidentsReply, SamplesReply, SnapshotReply, TariffsReply, call, call_typed,
};
use railwatch_core::{
    cooling::{ApplyCooling, ApplyDevice, CoolingConfiguration, DeviceAction},
    measurements::imbalance,
    pricing::Tariff,
};
use serde_json::json;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
mod cooling;
mod energy;
mod localization;
slint::include_modules!();

#[derive(Parser)]
#[command(version)]
struct Args {
    #[arg(long, env = "RAILWATCH_RUNTIME_DIR", default_value = "/run/railwatch")]
    runtime_dir: PathBuf,
    #[arg(long)]
    incident: Option<String>,
    /// Calendar time zone; defaults to the system zone.
    #[arg(long)]
    timezone: Option<String>,
    /// Render the real UI with the daemon's current snapshot and exit.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i32).range(0..=4))]
    page: i32,
}

enum Action {
    Energy(i64, i64, String, i32),
    Tariff {
        date: chrono::NaiveDate,
        timezone: String,
        rate: i64,
        original: Option<Tariff>,
    },
    RemoveTariff(Tariff),
    Currency {
        currency: String,
        expected: Option<String>,
    },
    ReadCooling,
    ApplyCooling(ApplyCooling),
    ApplyDevice(ApplyDevice),
    Acknowledge(String),
    Evidence(String),
    Export,
    Incidents,
}

enum ActionResult {
    Energy(EnergyReply),
    CurrencySaved(String),
    PriceSaved,
    PriceRemoved,
    CoolingRead(CoolingConfiguration),
    CoolingApplied(CoolingConfiguration),
    DeviceProtection(CoolingConfiguration),
    DeviceBuzzer(CoolingConfiguration),
    DeviceSave(CoolingConfiguration),
    Incidents(IncidentsReply<IncidentSummary>),
    Evidence(EvidenceReply),
    Exported(PathBuf),
}

type UiUpdate = Box<dyn FnOnce(&App, &cooling::SharedCooling) + Send>;

struct UiUpdates {
    tx: mpsc::SyncSender<UiUpdate>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl UiUpdates {
    // Bounded channel applies backpressure when the UI thread stalls;
    // closing the window drops the receiver and unblocks the worker.
    fn deliver(
        &self,
        update: impl FnOnce(&App, &cooling::SharedCooling) + Send + 'static,
    ) -> Result<(), mpsc::SendError<UiUpdate>> {
        self.tx.send(Box::new(update))?;
        (self.wake)();
        Ok(())
    }
}

fn queue_action(tx: &mpsc::SyncSender<Action>, ui: &slint::Weak<App>, action: Action) -> bool {
    match tx.try_send(action) {
        Ok(()) => true,
        Err(error) => {
            if let Some(ui) = ui.upgrade() {
                ui.set_notice(
                    match error {
                        mpsc::TrySendError::Full(_) => {
                            "Still processing earlier requests. Try again shortly."
                        }
                        mpsc::TrySendError::Disconnected(_) => {
                            "The connection worker stopped. Reopen the application."
                        }
                    }
                    .into(),
                );
            }
            false
        }
    }
}

fn duty(v: Option<u8>) -> String {
    v.map_or("Unavailable".into(), |v| format!("{v}%"))
}

fn strings(values: Vec<String>) -> ModelRc<slint::SharedString> {
    ModelRc::new(VecModel::from(
        values.into_iter().map(Into::into).collect::<Vec<_>>(),
    ))
}

fn format_timestamp(ms: i64, zone: Tz) -> String {
    zone.timestamp_millis_opt(ms)
        .single()
        .map(|at| {
            format!(
                "{} {}",
                localization::current().date(at.date_naive()),
                at.format("%H:%M:%S")
            )
        })
        .unwrap_or_else(|| ms.to_string())
}

fn resolve_recorded_device(monitor: &mut Connection) -> Option<String> {
    monitor
        .call_typed::<DevicesReply>("Devices", json!({}))
        .ok()
        .and_then(|reply| {
            reply.current.map(|d| d.id).or_else(|| {
                reply
                    .recorded
                    .into_iter()
                    .max_by_key(|d| d.last_recorded_ms)
                    .map(|d| d.id)
            })
        })
}

fn update_ui(
    ui: &App,
    cooling_state: &cooling::SharedCooling,
    reply: &SnapshotReply,
    graph: &[f32],
) {
    cooling::check_attachment(ui, cooling_state, reply);
    let s = &reply.snapshot;
    let age = s
        .telemetry
        .as_ref()
        .map(|t| railwatch_core::clock::monotonic_ms().saturating_sub(t.monotonic_ms));
    let stale = reply.stale || age.is_none_or(|age| age > railwatch_core::clock::MAX_GAP_MS);
    ui.set_device_name(
        s.device
            .as_ref()
            .map_or("Railwatch", |d| d.model.as_str())
            .into(),
    );
    ui.set_stale(stale);
    ui.set_status(if stale {
        "Monitoring interrupted. Readings are frozen.".into()
    } else {
        format!("Monitoring · updated {} ms ago", age.unwrap_or(0)).into()
    });
    let mut problems = s
        .active_incidents
        .iter()
        .map(|i| i.message.clone())
        .collect::<Vec<_>>();
    if let Some(e) = &s.storage_error {
        problems.push(format!("History recording failed: {e}"));
    }
    if let Some(e) = &s.last_error {
        problems.push(e.clone());
    }
    for (count, label) in [
        (s.dropped_incident_updates, "incident updates lost"),
        (s.dropped_evidence_samples, "evidence samples lost"),
        (s.truncated_evidence_windows, "evidence windows shortened"),
    ] {
        if count > 0 {
            problems.push(format!("History incomplete: {count} {label}"));
        }
    }
    if let Some(t) = &s.telemetry {
        if !t.group_errors.is_empty() {
            problems.push(format!(
                "Some readings unavailable: {}",
                t.group_errors.join("; ")
            ));
        }
        ui.set_watts(format!("{:.1} W", t.power_uw as f64 / 1e6).into());
        ui.set_efficiency(format!("{:.2}%", t.efficiency_millipercent as f64 / 1000.).into());
        ui.set_temperature(format!("{:.1} °C", t.temperature_mc as f64 / 1000.).into());
        ui.set_fan(format!("{} RPM", t.fan.rpm).into());
        for (n, c) in t.connector_currents_ma.iter().enumerate() {
            let model = ModelRc::new(VecModel::from(
                c.iter()
                    .map(|v| Conductor {
                        amps: format!("{:.3}", *v as f64 / 1000.).into(),
                        level: (*v as f32 / 8000.).clamp(0., 1.),
                    })
                    .collect::<Vec<_>>(),
            ));
            let total = c.iter().sum::<i64>();
            let (spread, dev) = imbalance(c);
            let summary = if total == 0 {
                "No load observed".into()
            } else {
                format!(
                    "Total {:.3} A · deviation {}% · spread {:.3} A",
                    total as f64 / 1000.,
                    dev,
                    spread as f64 / 1000.
                )
            };
            if n == 0 {
                ui.set_connector_one(model);
                ui.set_connector_one_summary(summary.into());
            } else {
                ui.set_connector_two(model);
                ui.set_connector_two_summary(summary.into());
            }
        }
        ui.set_rails(ModelRc::new(VecModel::from(
            t.rails
                .iter()
                .map(|r| RailReading {
                    label: r.label.clone().into(),
                    volts: format!("{:.3}", r.voltage_mv as f64 / 1000.).into(),
                    amps: format!("{:.3}", r.current_ma as f64 / 1000.).into(),
                    // mV × mA gives microwatts; convert before multiplying to avoid integer overflow.
                    watts: format!("{:.2}", r.voltage_mv as f64 * r.current_ma as f64 / 1e6).into(),
                })
                .collect::<Vec<_>>(),
        )));
        ui.set_cooling_actual(duty(t.fan.actual_duty_percent).into());
        ui.set_cooling_demand(duty(t.fan.calculated_duty_percent).into());
    }
    ui.set_problem(problems.join(" · ").into());
    ui.set_graph(ModelRc::new(VecModel::from(graph.to_vec())));
    ui.set_graph_max(graph.iter().copied().fold(100., f32::max) * 1.1);
    let device = s.device.as_ref();
    let capabilities = device
        .map(|d| d.capabilities.join(", "))
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "Unavailable".into());
    let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
    let last_commit = s
        .last_persisted_at_ms
        .map_or_else(|| "None".into(), |ms| format_timestamp(ms, zone));
    ui.set_device_rows(strings(vec![
        format!(
            "Identity: {}",
            device.map_or("Unavailable", |d| d.id.as_str())
        ),
        format!(
            "Backend: {}",
            device.map_or("Unavailable", |d| d.backend.as_str())
        ),
        format!(
            "Firmware revision: {}",
            device
                .and_then(|d| d.revision.as_deref())
                .unwrap_or("Unavailable")
        ),
        format!("Capabilities: {capabilities}"),
        format!("Policy revision: {}", s.policy_revision),
        format!("History samples dropped: {}", s.dropped_samples),
        format!("Last history commit: {last_commit}"),
    ]));
}

fn recent_incidents(monitor: &mut Connection) -> Result<IncidentsReply<IncidentSummary>> {
    monitor.call_typed("Incidents", json!({"limit":50,"compact":true}))
}

fn incident_rows(reply: &IncidentsReply<IncidentSummary>, zone: Tz) -> ModelRc<IncidentRow> {
    ModelRc::new(VecModel::from(
        reply
            .incidents
            .iter()
            .map(|i| IncidentRow {
                id: i.id.clone().into(),
                title: i.message.clone().into(),
                detail: format!(
                    "{} · {} · {}",
                    i.source,
                    if i.recovered_at_ms.is_none() {
                        "Active"
                    } else {
                        "Recovered"
                    },
                    format_timestamp(i.started_at_ms, zone)
                )
                .into(),
                critical: i.severity == "critical",
                acknowledged: i.acknowledged_at_ms.is_some(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn bind_actions(ui: &App, cooling_state: cooling::SharedCooling, tx: mpsc::SyncSender<Action>) {
    energy::bind(ui, tx.clone());
    cooling::bind(ui, cooling_state, tx.clone());
    let t = tx.clone();
    let weak = ui.as_weak();
    ui.on_acknowledge(move |id| {
        queue_action(&t, &weak, Action::Acknowledge(id.into()));
    });
    let t = tx.clone();
    let weak = ui.as_weak();
    ui.on_evidence(move |id| {
        queue_action(&t, &weak, Action::Evidence(id.into()));
    });
    let t = tx.clone();
    let weak = ui.as_weak();
    ui.on_export_data(move || {
        queue_action(&t, &weak, Action::Export);
    });
    let weak = ui.as_weak();
    ui.on_refresh_incidents(move || {
        queue_action(&tx, &weak, Action::Incidents);
    });
}

#[derive(Default)]
struct PowerGraph {
    values: Vec<f32>,
    last: Option<(String, u64)>,
}

impl PowerGraph {
    fn push(&mut self, watts: f32) {
        self.values.push(watts);
        if self.values.len() > 180 {
            self.values.remove(0);
        }
    }

    fn gap(&mut self) {
        if self.values.last() != Some(&-1.) {
            self.push(-1.);
        }
        self.last = None;
    }

    fn observe(&mut self, reply: &SnapshotReply) {
        if reply.stale {
            self.gap();
            return;
        }
        let Some(t) = &reply.snapshot.telemetry else {
            return;
        };
        if let Some((session, sequence)) = &self.last {
            if session != &t.session_id {
                self.gap();
            } else if *sequence == t.sequence {
                return;
            }
        }
        self.push(t.power_uw as f32 / 1e6);
        self.last = Some((t.session_id.clone(), t.sequence));
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let timezone = railwatch_core::calendar::timezone(args.timezone.as_deref())?;
    if let Some(path) = args.screenshot {
        return screenshot(path, args.runtime_dir, args.page, timezone.name());
    }
    let ui = App::new()?;
    let cooling_state = cooling::new_state();
    ui.set_page(args.page);
    let mut default_range = energy::initialize(&ui, timezone)?;
    let (tx, rx) = mpsc::sync_channel(16);
    if let Some(id) = args.incident {
        ui.set_page(2);
        let _ = tx.try_send(Action::Evidence(id));
    }
    if args.page == 3 {
        let _ = tx.try_send(Action::ReadCooling);
    }
    bind_actions(&ui, cooling_state.clone(), tx);

    // Coalesced event-loop wakeup: zero idle timer polling while preserving bounded backpressure.
    let (updates_tx, updates_rx) = mpsc::sync_channel::<UiUpdate>(8);
    let updates_rx = Arc::new(Mutex::new(Some(updates_rx)));
    let scheduled = Arc::new(AtomicBool::new(false));
    let weak_ui = ui.as_weak();
    let drain_rx = updates_rx.clone();
    let drain_scheduled = scheduled.clone();
    let drain_cooling = cooling_state.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if drain_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = weak_ui.clone();
        let rx = drain_rx.clone();
        let scheduled = drain_scheduled.clone();
        let cooling = drain_cooling.clone();
        let _ = slint::invoke_from_event_loop(move || {
            scheduled.store(false, Ordering::Release);
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = rx.lock().unwrap();
            if let Some(rx) = guard.as_ref() {
                for update in rx.try_iter() {
                    update(&ui, &cooling);
                }
            }
        });
    });
    let updates = UiUpdates {
        tx: updates_tx,
        wake,
    };

    let running = Arc::new(AtomicBool::new(true));
    let run = running.clone();
    let worker = std::thread::spawn(move || {
        let socket = args.runtime_dir.join("monitor.sock");
        let control = args.runtime_dir.join("control.sock");
        let mut monitor = Connection::new(socket);
        let mut graph = PowerGraph::default();
        let mut history = energy::History::default();
        let mut next = Instant::now();
        let mut energy_tick = 0u8;
        while run.load(Ordering::Relaxed) {
            if Instant::now() >= next {
                next = Instant::now() + Duration::from_secs(1);
                match monitor.call_typed::<SnapshotReply>("Snapshot", json!({})) {
                    Ok(reply) => {
                        history.observe(&reply.snapshot);
                        graph.observe(&reply);
                        let g = graph.values.clone();
                        let _ = updates.deliver(move |ui, cooling| {
                            update_ui(ui, cooling, &reply, &g);
                        });
                    }
                    Err(e) => {
                        graph.gap();
                        let message = format!("Cannot connect to railwatchd: {e:#}");
                        let _ = updates.deliver(move |ui, _| {
                            ui.set_stale(true);
                            ui.set_status(message.into());
                        });
                    }
                }
                if energy_tick == 0 && run.load(Ordering::Relaxed) {
                    if history.device.is_empty()
                        && let Some(recorded) = resolve_recorded_device(&mut monitor)
                    {
                        history.device = recorded;
                    }
                    let now = chrono::Utc::now();
                    let today = railwatch_core::calendar::today(now, timezone).ok();
                    if let Some((day_start, day_end)) = today
                        && let (Ok(from_text), Ok(to_text)) = (
                            localization::current().instant(day_start, timezone, true),
                            localization::current().instant(day_end, timezone, true),
                        )
                    {
                        let next_default = (from_text, to_text);
                        if next_default != default_range {
                            let prev = std::mem::replace(&mut default_range, next_default.clone());
                            let _ = updates.deliver(move |ui, _| {
                                energy::sync_default_range(ui, &prev, &next_default);
                            });
                        }
                    }
                    if !history.device.is_empty() {
                        let start = today
                            .map(|(start, _)| start)
                            .unwrap_or(now.timestamp_millis() / 60000 * 60000);
                        let end = now.timestamp_millis() / 60000 * 60000 + 60000;
                        if let Ok(reply) = monitor.call_typed::<EnergyReply>(
                            "Energy",
                            json!({"device_id":history.device,"from_ms":start,"to_ms":end,"period":"day","timezone":timezone.name()}),
                        ) {
                            let elapsed = (now.timestamp_millis() - start).max(1) as f64;
                            let _ = updates.deliver(move |ui, _| {
                                if !ui.get_custom_range() {
                                    ui.set_energy_rows(energy::rows(&reply));
                                }
                                energy::apply_today(ui, &reply, Some(elapsed));
                            });
                        }
                    }
                    if run.load(Ordering::Relaxed)
                        && let Ok(reply) = monitor.call_typed::<TariffsReply>("Tariffs", json!({}))
                        && history.update_prices(&reply)
                    {
                        let _ = updates.deliver(move |ui, _| {
                            if let Err(e) = energy::apply_tariffs(ui, &reply) {
                                ui.set_price_error(format!("{e:#}").into());
                            }
                        });
                    }
                    if run.load(Ordering::Relaxed)
                        && let Ok(Some(reply)) = history.refresh(&mut monitor)
                    {
                        let _ = updates.deliver(move |ui, _| {
                            ui.set_energy_rows(energy::rows(&reply));
                        });
                    }
                    if run.load(Ordering::Relaxed)
                        && let Ok(reply) = recent_incidents(&mut monitor)
                    {
                        let _ = updates.deliver(move |ui, _| {
                            let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
                            ui.set_incidents(incident_rows(&reply, zone));
                        });
                    }
                }
                energy_tick = (energy_tick + 1) % 10;
            }
            if let Ok(action) = rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                let energy_action = matches!(&action, Action::Energy(..));
                let cooling_mutation =
                    matches!(&action, Action::ApplyCooling(_) | Action::ApplyDevice(_));
                let cooling_action = matches!(
                    &action,
                    Action::ReadCooling | Action::ApplyCooling(_) | Action::ApplyDevice(_)
                );
                let price_action = matches!(
                    &action,
                    Action::Tariff { .. } | Action::RemoveTariff(_) | Action::Currency { .. }
                );
                let result = (|| -> Result<ActionResult> {
                    match action {
                        Action::Energy(from, to, zone, period) => {
                            if history.device.is_empty()
                                && let Some(recorded) = resolve_recorded_device(&mut monitor)
                            {
                                history.device = recorded;
                            }
                            let reply = history.select(&mut monitor, from, to, zone, period)?;
                            Ok(ActionResult::Energy(reply))
                        }
                        Action::Tariff {
                            date,
                            timezone,
                            rate,
                            original,
                        } => {
                            call(
                                &control,
                                "SaveDailyTariff",
                                json!({"date":date,"timezone":timezone,"microcurrency_per_kwh":rate,"original":original}),
                            )?;
                            energy_tick = 0;
                            next = Instant::now();
                            Ok(ActionResult::PriceSaved)
                        }
                        Action::Currency { currency, expected } => {
                            let reply: CurrencyReply = call_typed(
                                &control,
                                "SetCurrency",
                                json!({"currency":currency,"expected":expected}),
                            )?;
                            energy_tick = 0;
                            next = Instant::now();
                            Ok(ActionResult::CurrencySaved(reply.currency))
                        }
                        Action::RemoveTariff(original) => {
                            call(&control, "RemoveTariff", json!({"original":original}))?;
                            energy_tick = 0;
                            next = Instant::now();
                            Ok(ActionResult::PriceRemoved)
                        }
                        Action::ReadCooling => {
                            let reply: CoolingReply =
                                call_typed(&control, "CoolingConfiguration", json!({}))?;
                            Ok(ActionResult::CoolingRead(reply.configuration))
                        }
                        Action::ApplyCooling(change) => {
                            let reply: CoolingReply = call_typed(
                                &control,
                                "ApplyCooling",
                                serde_json::to_value(change)?,
                            )?;
                            Ok(ActionResult::CoolingApplied(reply.configuration))
                        }
                        Action::ApplyDevice(change) => {
                            let action_kind = match change.action {
                                DeviceAction::Safeguard { .. } => 0,
                                DeviceAction::Buzzer => 1,
                                DeviceAction::Save { .. } => 2,
                            };
                            let reply: CoolingReply =
                                call_typed(&control, "ApplyDevice", serde_json::to_value(change)?)?;
                            Ok(match action_kind {
                                0 => ActionResult::DeviceProtection(reply.configuration),
                                1 => ActionResult::DeviceBuzzer(reply.configuration),
                                _ => ActionResult::DeviceSave(reply.configuration),
                            })
                        }
                        Action::Acknowledge(id) => {
                            call(&control, "Acknowledge", json!({"id":id}))?;
                            recent_incidents(&mut monitor).map(ActionResult::Incidents)
                        }
                        Action::Incidents => {
                            recent_incidents(&mut monitor).map(ActionResult::Incidents)
                        }
                        Action::Evidence(id) => {
                            let reply = monitor
                                .call_typed::<EvidenceReply>("Evidence", json!({"id":id}))?;
                            Ok(ActionResult::Evidence(reply))
                        }
                        Action::Export => {
                            let v = monitor.call_value("Snapshot", json!({}))?;
                            let dir = std::env::var_os("HOME")
                                .map(PathBuf::from)
                                .context("HOME unavailable")?;
                            let path = dir.join(format!(
                                "railwatch-{}.json",
                                chrono::Utc::now().format("%Y%m%dT%H%M%S%3f")
                            ));
                            std::fs::write(&path, serde_json::to_vec_pretty(&v)?)?;
                            Ok(ActionResult::Exported(path))
                        }
                    }
                })();
                let refreshed_cooling = if cooling_mutation && result.is_err() {
                    call_typed::<CoolingReply>(&control, "CoolingConfiguration", json!({}))
                        .ok()
                        .map(|reply| reply.configuration)
                } else {
                    None
                };
                let _ = updates.deliver(move |ui, cooling| match result {
                    Ok(outcome) => match outcome {
                        ActionResult::CoolingRead(config) => {
                            if let Err(e) =
                                cooling::receive(ui, cooling, config, cooling::Update::Refresh)
                            {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            }
                        }
                        ActionResult::CoolingApplied(config) => {
                            if let Err(e) =
                                cooling::receive(ui, cooling, config, cooling::Update::FanApplied)
                            {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            }
                        }
                        ActionResult::DeviceProtection(config) => {
                            if let Err(e) = cooling::receive(
                                ui,
                                cooling,
                                config,
                                cooling::Update::SafeguardApplied,
                            ) {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            } else {
                                ui.set_cooling_notice(
                                    "Protection settings match device readback.".into(),
                                );
                            }
                        }
                        ActionResult::DeviceBuzzer(config) => {
                            if let Err(e) = cooling::receive(
                                ui,
                                cooling,
                                config,
                                cooling::Update::ActionAcknowledged,
                            ) {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            } else {
                                ui.set_cooling_notice(
                                    "Buzzer-switch command acknowledged. The device does not report its on/off state."
                                        .into(),
                                );
                            }
                        }
                        ActionResult::DeviceSave(config) => {
                            if let Err(e) = cooling::receive(
                                ui,
                                cooling,
                                config,
                                cooling::Update::ActionAcknowledged,
                            ) {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            } else {
                                ui.set_cooling_notice("Save command acknowledged by PSU.".into());
                            }
                        }
                        ActionResult::Energy(reply) => {
                            ui.set_energy_rows(energy::rows(&reply));
                            ui.set_range_error("".into());
                        }
                        ActionResult::CurrencySaved(currency) => {
                            ui.set_billing_currency(currency.as_str().into());
                            ui.set_currency_display(energy::currency_label(&currency).into());
                            // This change only relabeled the prices. Preserve the open date/amount edit.
                            let mut editing = ui.get_editing_tariff();
                            editing.currency = currency.as_str().into();
                            ui.set_editing_tariff(editing);
                            let mut removing = ui.get_removing_tariff();
                            removing.currency = currency.into();
                            ui.set_removing_tariff(removing);
                            ui.set_price_busy(false);
                            ui.set_notice("Currency updated for all prices and costs.".into());
                        }
                        ActionResult::PriceSaved => {
                            ui.set_price_busy(false);
                            ui.set_editor_visible(false);
                            ui.set_price_error("".into());
                            ui.set_editing_tariff(TariffRow::default());
                            ui.set_removing_tariff(TariffRow::default());
                            ui.set_notice("Price saved.".into());
                        }
                        ActionResult::PriceRemoved => {
                            ui.set_price_busy(false);
                            ui.set_editor_visible(false);
                            ui.set_price_error("".into());
                            ui.set_editing_tariff(TariffRow::default());
                            ui.set_removing_tariff(TariffRow::default());
                            ui.set_notice("Price removed.".into());
                        }
                        ActionResult::Incidents(reply) => {
                            let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
                            ui.set_incidents(incident_rows(&reply, zone));
                        }
                        ActionResult::Evidence(reply) => {
                            let rows = &reply.samples;
                            let zone = ui.get_timezone().parse::<Tz>().unwrap_or(chrono_tz::UTC);
                            ui.set_incident_detail(
                                format!(
                                    "{} retained readings. First: {}. Last: {}. Export full evidence with railwatch evidence <incident-id> --json.",
                                    rows.len(),
                                    rows.first()
                                        .map(|r| format_timestamp(r.captured_at_ms, zone))
                                        .unwrap_or_default(),
                                    rows.last()
                                        .map(|r| format_timestamp(r.captured_at_ms, zone))
                                        .unwrap_or_default(),
                                )
                                .into(),
                            );
                        }
                        ActionResult::Exported(path) => {
                            ui.set_notice(format!("Exported {}", path.display()).into());
                        }
                    },
                    Err(e) => {
                        if cooling_action {
                            if cooling_mutation {
                                cooling::command_failed(
                                    ui,
                                    cooling,
                                    format!("{e:#}"),
                                    refreshed_cooling,
                                );
                            } else {
                                cooling::failed(ui, cooling, format!("{e:#}"));
                            }
                        } else if price_action {
                            ui.set_price_busy(false);
                            ui.set_price_error(format!("{e:#}").into());
                        } else if energy_action {
                            ui.set_range_error(format!("{e:#}").into());
                        } else {
                            ui.set_notice(format!("{e:#}").into());
                        }
                    }
                });
            }
        }
    });
    let outcome = ui.run();
    running.store(false, Ordering::Relaxed);
    drop(ui); // Release the action senders and wake the worker if it is idle.
    *updates_rx.lock().unwrap() = None;
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("connection worker panicked"))?;
    outcome?;
    Ok(())
}

fn screenshot(path: PathBuf, runtime: PathBuf, page: i32, zone: &str) -> Result<()> {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use std::{cell::RefCell, io::Write, rc::Rc};
    thread_local! {static WINDOW:RefCell<Option<Rc<MinimalSoftwareWindow>>>=const{RefCell::new(None)};}
    struct Platform;
    impl slint::platform::Platform for Platform {
        fn create_window_adapter(
            &self,
        ) -> std::result::Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
        {
            let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            WINDOW.with(|s| *s.borrow_mut() = Some(w.clone()));
            Ok(w)
        }
    }
    slint::platform::set_platform(Box::new(Platform))?;
    let ui = App::new()?;
    let cooling_state = cooling::new_state();
    ui.set_page(page);
    let socket = runtime.join("monitor.sock");
    let mut monitor = Connection::new(socket);
    let reply: SnapshotReply = monitor.call_typed("Snapshot", json!({}))?;
    if page == 3 {
        let result = call_typed::<CoolingReply>(
            &runtime.join("control.sock"),
            "CoolingConfiguration",
            json!({}),
        )
        .and_then(|value| {
            cooling::receive(
                &ui,
                &cooling_state,
                value.configuration,
                cooling::Update::Refresh,
            )
        });
        if let Err(e) = result {
            cooling::failed(&ui, &cooling_state, format!("{e:#}"));
        }
    }
    let id = reply
        .snapshot
        .device
        .as_ref()
        .map(|d| d.id.clone())
        .or_else(|| resolve_recorded_device(&mut monitor))
        .context("no device")?;
    let now = chrono::Utc::now();
    let timezone = railwatch_core::calendar::timezone(Some(zone))?;
    let (start, _) = railwatch_core::calendar::today(now, timezone)?;
    energy::initialize(&ui, timezone)?;
    let end = now.timestamp_millis() / 60000 * 60000 + 60000;
    let samples: SamplesReply = monitor.call_typed(
        "Samples",
        json!({"device_id":id,"from_ms":now.timestamp_millis()-180000,"to_ms":now.timestamp_millis()+1,"limit":180}),
    )?;
    let graph = samples
        .samples
        .iter()
        .map(|s| s.power_uw as f32 / 1e6)
        .collect::<Vec<_>>();
    update_ui(&ui, &cooling_state, &reply, &graph);
    let today: EnergyReply = monitor.call_typed(
        "Energy",
        json!({"device_id":id,"from_ms":start,"to_ms":end,"period":"day","timezone":zone}),
    )?;
    ui.set_energy_rows(energy::rows(&today));
    let tariffs: TariffsReply = monitor.call_typed("Tariffs", json!({}))?;
    energy::apply_tariffs(&ui, &tariffs)?;
    energy::apply_today(&ui, &today, None);
    let incidents = recent_incidents(&mut monitor)?;
    ui.set_incidents(incident_rows(&incidents, timezone));
    ui.show()?;
    let mut pixels = vec![slint::Rgb8Pixel::default(); 1220 * 850];
    WINDOW.with(|s| {
        let w = s.borrow();
        let w = w.as_ref().unwrap();
        w.set_size(slint::PhysicalSize::new(1220, 850));
        w.request_redraw();
        w.draw_if_needed(|r| {
            r.render(&mut pixels, 1220);
        });
    });
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(f, "P6\n1220 850\n255\n")?;
    for p in pixels {
        f.write_all(&[p.r, p.g, p.b])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use railwatch_core::model::{DeviceInfo, EnergySummary, Snapshot};
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::rc::Rc;

    struct TestPlatform(Rc<MinimalSoftwareWindow>);
    impl slint::platform::Platform for TestPlatform {
        fn create_window_adapter(
            &self,
        ) -> std::result::Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
        {
            Ok(self.0.clone())
        }
    }

    fn snapshot_reply(device_id: &str, session_id: &str, stale: bool) -> SnapshotReply {
        let mut telemetry = railwatch_hardware::simulated_sample(1, false);
        telemetry.device_id = device_id.into();
        telemetry.session_id = session_id.into();
        SnapshotReply {
            snapshot: Snapshot {
                device: Some(DeviceInfo {
                    id: device_id.into(),
                    model: "Test PSU".into(),
                    pid: 0x808c,
                    serial: None,
                    revision: None,
                    path: "test".into(),
                    backend: "test".into(),
                    simulated: true,
                    capabilities: vec![],
                }),
                telemetry: Some(telemetry),
                connected: !stale,
                ..Default::default()
            },
            age_ms: Some(0),
            stale,
        }
    }

    #[test]
    fn history_follows_late_writes_then_waits_for_changes() -> Result<()> {
        use std::{io::BufReader, os::unix::net::UnixListener};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("monitor.sock");
        let listener = UnixListener::bind(&path)?;
        let mut monitor = Connection::new(path);
        let server = std::thread::spawn(move || -> Result<Vec<String>> {
            let mut stream = BufReader::new(listener.accept()?.0);
            let mut requests = vec![];
            while let Some(frame) = railwatch_client::read_frame(&mut stream, 4096)? {
                let request: serde_json::Value = serde_json::from_slice(&frame)?;
                let params = &request["parameters"];
                requests.push(params["device_id"].as_str().unwrap().to_owned());
                let reply = json!({"parameters": {
                    "from_ms": params["from_ms"], "to_ms": params["to_ms"],
                    "timezone": params["timezone"], "basis":"input", "buckets":[]
                }});
                railwatch_client::send(stream.get_mut(), &reply)?;
            }
            Ok(requests)
        });

        let mut history = energy::History::default();
        let mut snapshot = snapshot_reply("a", "one", false).snapshot;
        snapshot.last_persisted_at_ms = Some(119_000);
        history.observe(&snapshot);
        let mut prices = TariffsReply {
            tariffs: vec![],
            currency: Some("BRL".into()),
        };
        history.update_prices(&prices);
        history.select(&mut monitor, 60_000, 120_000, "UTC".into(), 0)?;
        assert!(history.refresh(&mut monitor)?.is_none());
        for (at, refresh) in [(119_500, true), (120_500, true), (130_000, false)] {
            snapshot.last_persisted_at_ms = Some(at);
            history.observe(&snapshot);
            assert!(!history.update_prices(&prices));
            assert_eq!(history.refresh(&mut monitor)?.is_some(), refresh);
        }
        prices.tariffs.push(railwatch_core::pricing::Tariff {
            effective_at_ms: 0,
            microcurrency_per_kwh: 500_000,
            currency: "BRL".into(),
        });
        assert!(history.update_prices(&prices));
        assert!(history.refresh(&mut monitor)?.is_some());
        snapshot.started_at_ms += 1;
        history.observe(&snapshot);
        assert!(history.refresh(&mut monitor)?.is_some());
        snapshot.device.as_mut().unwrap().id = "b".into();
        history.observe(&snapshot);
        assert!(history.refresh(&mut monitor)?.is_some());
        drop(monitor);
        assert_eq!(server.join().unwrap()?, ["a", "a", "a", "a", "a", "b"]);
        Ok(())
    }

    #[test]
    fn cooling_drafts_review_readback_and_reconnect() {
        use railwatch_core::cooling::{CoolingConfiguration, CoolingMode, FanSettings};
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let state = cooling::new_state();
        ui.set_stale(false);
        let (tx, rx) = mpsc::sync_channel(16);
        bind_actions(&ui, state.clone(), tx);
        ui.invoke_read_cooling();
        assert!(matches!(rx.try_recv().unwrap(), Action::ReadCooling));
        let config = CoolingConfiguration {
            device_id: "test".into(),
            session_id: "attachment".into(),
            settings: FanSettings {
                mode_raw: 1,
                reserved: 17,
                duty_percent: 40,
                zero_fan: true,
            },
            mode: Some(CoolingMode::Firmware),
            writable: true,
            reason: "Simulated device".into(),
            safeguard: None,
        };
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        // Switching to 0% custom duty warns explicitly during review.
        ui.set_cooling_mode(1);
        ui.set_cooling_duty(0);
        ui.invoke_review_cooling();
        assert!(ui.get_cooling_review());
        assert!(
            slint::Model::iter(&ui.get_cooling_changes())
                .any(|line| line.contains("0% custom duty"))
        );
        ui.set_cooling_duty(55);
        ui.set_cooling_zero(false);
        slint::platform::update_timers_and_animations();
        assert!(!ui.get_cooling_review());
        assert!(ui.get_cooling_dirty());
        ui.invoke_apply_cooling();
        assert!(rx.try_recv().is_err());
        ui.invoke_review_cooling();
        assert!(ui.get_cooling_review());
        ui.invoke_apply_cooling();
        let Action::ApplyCooling(change) = rx.try_recv().unwrap() else {
            panic!("wrong action")
        };
        assert_eq!(change.expected, config.settings);
        assert_eq!(change.duty_percent, 55);
        ui.invoke_apply_cooling();
        assert!(rx.try_recv().is_err());
        let mut updated = config.clone();
        updated.mode = Some(CoolingMode::Custom);
        updated.settings.mode_raw = 3;
        updated.settings.duty_percent = 55;
        updated.settings.zero_fan = false;
        cooling::receive(&ui, &state, updated.clone(), cooling::Update::FanApplied).unwrap();
        assert!(!ui.get_cooling_dirty());
        assert!(!ui.get_cooling_busy());
        ui.set_cooling_duty(60);
        cooling::receive(&ui, &state, updated.clone(), cooling::Update::Refresh).unwrap();
        assert_eq!(ui.get_cooling_duty(), 60);
        ui.invoke_revert_cooling();
        assert_eq!(ui.get_cooling_duty(), 55);
        cooling::check_attachment(
            &ui,
            &state,
            &snapshot_reply("test", "another-attachment", false),
        );
        assert!(!ui.get_cooling_loaded());
        updated.safeguard = railwatch_hardware::cooling::SimulatedCooling::default()
            .configuration("test", "attachment")
            .safeguard;
        cooling::receive(&ui, &state, updated.clone(), cooling::Update::Refresh).unwrap();
        ui.set_safeguard_warning(120);
        slint::platform::update_timers_and_animations();
        ui.invoke_review_device(0);
        assert!(ui.get_device_review());
        assert!(!ui.get_cooling_review());
        ui.invoke_apply_device();
        let Action::ApplyDevice(request) = rx.try_recv().unwrap() else {
            panic!("wrong device action")
        };
        let DeviceAction::Safeguard { expected, settings } = request.action else {
            panic!("wrong protection action")
        };
        assert_eq!(expected, [1, 192, 224, 88, 224, 20, 20, 180]);
        assert_eq!(settings.imbalance_ma, 5500);
        assert_eq!(settings.warning_time, 120);
        ui.invoke_apply_device();
        assert!(rx.try_recv().is_err());
        let safeguard = updated.safeguard.as_mut().unwrap();
        safeguard.settings.warning_time = 120;
        safeguard.raw[7] = 120;
        cooling::receive(
            &ui,
            &state,
            updated.clone(),
            cooling::Update::SafeguardApplied,
        )
        .unwrap();
        ui.invoke_review_device(1);
        ui.invoke_apply_device();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::ApplyDevice(ApplyDevice {
                action: DeviceAction::Buzzer,
                ..
            })
        ));
        cooling::receive(
            &ui,
            &state,
            updated.clone(),
            cooling::Update::ActionAcknowledged,
        )
        .unwrap();
        ui.invoke_review_device(2);
        ui.invoke_apply_device();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::ApplyDevice(ApplyDevice {
                action: DeviceAction::Save { .. },
                ..
            })
        ));
        let mut readonly = updated;
        readonly.writable = false;
        readonly.mode = None;
        cooling::receive(&ui, &state, readonly, cooling::Update::Refresh).unwrap();
        ui.set_cooling_zero(true);
        ui.invoke_review_cooling();
        assert!(!ui.get_cooling_review());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn failed_device_action_keeps_fresh_controls_available() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let state = cooling::new_state();
        ui.set_stale(false);
        let config = railwatch_hardware::cooling::SimulatedCooling::default()
            .configuration("test", "attachment");
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        ui.set_cooling_mode(1);
        ui.set_cooling_duty(55);
        ui.set_cooling_busy(true);
        cooling::command_failed(
            &ui,
            &state,
            "The PSU did not accept the buzzer command.".into(),
            Some(config),
        );
        assert!(
            ui.get_cooling_loaded(),
            "A failed buzzer action must not lock freshly read controls"
        );
        assert!(!ui.get_cooling_busy());
        assert!(ui.get_cooling_writable());
        assert_eq!(ui.get_cooling_duty(), 55);
        assert!(ui.get_cooling_error().contains("buzzer"));
        cooling::command_failed(&ui, &state, "Connection lost".into(), None);
        assert!(!ui.get_cooling_loaded());
    }

    #[test]
    fn safeguard_review_rejects_invalid_values_before_dispatch() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let state = cooling::new_state();
        ui.set_stale(false);
        let (tx, rx) = mpsc::sync_channel(16);
        bind_actions(&ui, state.clone(), tx);
        let config = railwatch_hardware::cooling::SimulatedCooling::default()
            .configuration("test", "attachment");
        let locale = localization::current();
        cooling::receive(&ui, &state, config, cooling::Update::Refresh).unwrap();
        for value in [9.0, 15.0, 13.001] {
            ui.set_safeguard_current(locale.number(value, 3).into());
            slint::platform::update_timers_and_animations();
            ui.invoke_review_device(0);
            assert!(
                !ui.get_device_review(),
                "Invalid {value} A must not reach confirmation"
            );
            assert!(!ui.get_cooling_error().is_empty());
            ui.invoke_apply_device();
            assert!(rx.try_recv().is_err());
        }
        // Non-numeric input must report a current error, never a price error.
        ui.set_safeguard_current("abc".into());
        ui.invoke_review_device(0);
        assert!(!ui.get_device_review());
        assert!(ui.get_cooling_error().contains("Current"));
        assert!(!ui.get_cooling_error().contains("price"));

        ui.invoke_revert_safeguard();
        ui.set_safeguard_imbalance(locale.number(8.125, 3).into());
        ui.invoke_review_device(0);
        assert!(!ui.get_device_review());
        ui.invoke_revert_safeguard();
        ui.set_safeguard_warning(29);
        ui.invoke_review_device(0);
        assert!(!ui.get_device_review());
    }

    #[test]
    fn safeguard_draft_survives_refresh_and_cannot_be_saved_unapplied() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let state = cooling::new_state();
        ui.set_stale(false);
        let (tx, rx) = mpsc::sync_channel(16);
        bind_actions(&ui, state.clone(), tx);
        let config = railwatch_hardware::cooling::SimulatedCooling::default()
            .configuration("test", "attachment");
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        let draft = localization::current().number(13., 3);
        ui.set_safeguard_current(draft.clone().into());
        slint::platform::update_timers_and_animations();
        ui.invoke_review_device(2);
        assert!(
            !ui.get_device_review(),
            "Save must not ignore unapplied protection edits"
        );
        ui.invoke_apply_device();
        assert!(rx.try_recv().is_err());
        cooling::command_failed(&ui, &state, "Save failed".into(), Some(config.clone()));
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        cooling::receive(&ui, &state, config.clone(), cooling::Update::FanApplied).unwrap();
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        cooling::receive(
            &ui,
            &state,
            config.clone(),
            cooling::Update::ActionAcknowledged,
        )
        .unwrap();
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        cooling::command_failed(&ui, &state, "Disconnected".into(), None);
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        // Temporary safeguard read failure or stale tick on the same attachment must preserve draft.
        let mut degraded = config.clone();
        degraded.safeguard = None;
        cooling::receive(&ui, &state, degraded, cooling::Update::Refresh).unwrap();
        assert!(!ui.get_safeguard_loaded());
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        assert!(ui.get_safeguard_loaded());
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        cooling::check_attachment(&ui, &state, &snapshot_reply("test", "attachment", true));
        assert!(ui.get_cooling_loaded());
        cooling::receive(&ui, &state, config.clone(), cooling::Update::Refresh).unwrap();
        assert_eq!(ui.get_safeguard_current().as_str(), draft);
        ui.invoke_revert_safeguard();
        assert!(!ui.get_safeguard_dirty());
        ui.set_safeguard_current(draft.clone().into());
        slint::platform::update_timers_and_animations();
        ui.invoke_review_device(0);
        ui.invoke_apply_device();
        let Action::ApplyDevice(request) = rx.try_recv().unwrap() else {
            panic!("wrong action")
        };
        let DeviceAction::Safeguard { expected, settings } = request.action else {
            panic!("wrong device action")
        };
        assert_eq!(settings.overcurrent_ma, 13_000);
        assert_eq!(expected, [1, 192, 224, 88, 224, 20, 20, 180]);
        let mut applied = config.clone();
        let protection = applied.safeguard.as_mut().unwrap();
        protection.settings = settings;
        protection.raw[1] = 208;
        cooling::receive(&ui, &state, applied, cooling::Update::SafeguardApplied).unwrap();
        assert!(!ui.get_safeguard_dirty());
        ui.invoke_review_device(2);
        ui.invoke_apply_device();
        let Action::ApplyDevice(save) = rx.try_recv().unwrap() else {
            panic!("wrong action")
        };
        assert!(matches!(
            save.action,
            DeviceAction::Save {
                expected_safeguard: [1, 208, 224, 88, 224, 20, 20, 180],
                ..
            }
        ));
        let mut reconnected = config;
        reconnected.session_id = "new-attachment".into();
        cooling::receive(&ui, &state, reconnected, cooling::Update::Refresh).unwrap();
        assert_eq!(
            ui.get_safeguard_current(),
            ui.get_safeguard_original_current()
        );
    }

    #[test]
    fn rendered_navigation_and_forms_dispatch_real_actions() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
        let app = App::new().unwrap();
        let state = cooling::new_state();
        let (tx, rx) = mpsc::sync_channel(16);
        bind_actions(&app, state.clone(), tx);
        app.show().unwrap();
        window.set_size(slint::PhysicalSize::new(1220, 850));
        let mut pixels = vec![slint::Rgb8Pixel::default(); 1220 * 850];
        window.draw_if_needed(|r| {
            r.render(&mut pixels, 1220);
        });
        let position = slint::LogicalPosition::new(85., 181.);
        app.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        app.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        assert_eq!(
            app.get_page(),
            1,
            "the rendered energy navigation button must open its page"
        );
        let prev_range = energy::initialize(&app, "America/Sao_Paulo".parse().unwrap()).unwrap();
        let next_range = (
            "2026-09-02 00:00".to_string(),
            "2026-09-03 00:00".to_string(),
        );
        energy::sync_default_range(&app, &prev_range, &next_range);
        assert_eq!(app.get_from().as_str(), next_range.0);
        assert_eq!(app.get_to().as_str(), next_range.1);
        // Manual edits to From/Until must not be overwritten on midnight rollover.
        app.set_from("manual-edit".into());
        energy::sync_default_range(
            &app,
            &next_range,
            &("2026-09-03 00:00".into(), "2026-09-04 00:00".into()),
        );
        assert_eq!(app.get_from().as_str(), "manual-edit");
        // Stale repeat of the same sample must insert a graph gap before the next session.
        let mut graph = PowerGraph::default();
        graph.observe(&snapshot_reply("demo", "s1", false));
        graph.observe(&snapshot_reply("demo", "s1", false));
        graph.observe(&snapshot_reply("demo", "s1", true));
        graph.gap();
        graph.observe(&snapshot_reply("demo", "s2", false));
        assert_eq!(graph.values.len(), 3);
        assert!(graph.values[0] > 0. && graph.values[1] < 0. && graph.values[2] > 0.);
        let l = energy::locale();
        app.invoke_query_energy(
            format!(
                "{} 00:00",
                l.date(chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
            )
            .into(),
            format!(
                "{} 00:00",
                l.date(chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())
            )
            .into(),
            "America/Sao_Paulo".into(),
            3,
        );
        match rx.try_recv().unwrap() {
            Action::Energy(from, to, zone, period) => {
                assert!(from < to);
                assert_eq!(zone, "America/Sao_Paulo");
                assert_eq!(period, 3);
            }
            _ => panic!("wrong action"),
        }
        app.set_tariff_price(l.price_input(1_234_567).into());
        app.invoke_choose_currency("BRL · Brazilian Real".into());
        assert!(
            matches!(rx.try_recv().unwrap(), Action::Currency {currency, expected: None} if currency == "BRL")
        );
        app.set_price_busy(false);
        energy::apply_tariffs(
            &app,
            &TariffsReply {
                currency: Some("BRL".into()),
                tariffs: vec![],
            },
        )
        .unwrap();
        assert_eq!(app.get_billing_currency(), "BRL");
        app.set_tariff_effective(
            l.date(chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
                .into(),
        );
        app.invoke_save_tariff();
        match rx.try_recv().unwrap() {
            Action::Tariff {
                date,
                rate,
                timezone,
                original,
            } => {
                assert_eq!(rate, 1_234_567);
                assert_eq!(date.to_string(), "2026-09-01");
                assert_eq!(timezone, "America/Sao_Paulo");
                assert!(original.is_none());
            }
            _ => panic!("wrong action"),
        }
        app.set_price_busy(false);
        let tariff = Tariff {
            effective_at_ms: chrono::DateTime::parse_from_rfc3339("2026-09-01T00:00:00-03:00")
                .unwrap()
                .timestamp_millis(),
            microcurrency_per_kwh: 1_234_567,
            currency: "BRL".into(),
        };
        energy::apply_tariffs(
            &app,
            &TariffsReply {
                currency: None,
                tariffs: vec![tariff.clone()],
            },
        )
        .unwrap();
        app.invoke_add_price();
        app.set_tariff_effective(
            l.date(chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
                .into(),
        );
        app.invoke_save_tariff();
        assert!(rx.try_recv().is_err());
        assert!(app.get_price_error().contains("already starts"));
        app.invoke_edit_price(0);
        app.invoke_prepare_calendar(2);
        app.set_calendar_day(2);
        app.set_calendar_hour(23);
        assert!(app.invoke_accept_calendar());
        assert_eq!(
            app.get_tariff_effective(),
            l.date(chrono::NaiveDate::from_ymd_opt(2026, 9, 2).unwrap())
        );
        app.invoke_save_tariff();
        assert!(
            matches!(rx.try_recv().unwrap(), Action::Tariff { date, original: Some(old), .. }
            if date.to_string() == "2026-09-02" && old == tariff)
        );
        app.set_price_busy(false);
        app.invoke_request_remove_price(0);
        app.invoke_remove_price();
        assert!(matches!(rx.try_recv().unwrap(), Action::RemoveTariff(old) if old == tariff));
        app.set_price_busy(false);
        assert!(slint::Model::row_count(&app.invoke_search_zones("".into())) > 500);
        assert!(slint::Model::row_count(&app.invoke_search_currencies("".into())) > 150);
        app.invoke_acknowledge("retained-incident".into());
        assert!(
            matches!(rx.try_recv().unwrap(),Action::Acknowledge(id) if id=="retained-incident")
        );
        // Verify Overview today summary formats cleanly and resets on empty buckets (midnight).
        let unpriced = EnergyReply {
            from_ms: 0,
            to_ms: 60_000,
            timezone: "UTC".into(),
            basis: "test".into(),
            buckets: vec![EnergySummary {
                period: "2026-09-01".into(),
                output_kwh: 0.1,
                estimated_input_kwh: 0.1234,
                output_observed_ms: 60_000,
                input_observed_ms: 60_000,
                priced_observed_ms: 0,
                cost: None,
                currency: None,
                incomplete_pricing: true,
            }],
        };
        energy::apply_today(&app, &unpriced, Some(120_000.));
        assert_eq!(app.get_cost(), "Add a price per kWh");
        let empty = EnergyReply {
            buckets: vec![],
            ..unpriced
        };
        energy::apply_today(&app, &empty, Some(60_000.));
        assert_eq!(app.get_energy(), "No recorded energy");
        assert_eq!(app.get_coverage(), "");

        let mut t = railwatch_hardware::simulated_sample(2, true);
        t.rails = vec![railwatch_core::model::Rail {
            label: "12V".into(),
            voltage_mv: 12_093,
            current_ma: 12_500,
        }];
        let mut reply = snapshot_reply("demo-ai1600ts", "s", true);
        reply.snapshot.telemetry = Some(t);
        reply.snapshot.storage_error = Some("disk full".into());
        reply.snapshot.last_persisted_at_ms = Some(1_756_684_800_000);
        reply.age_ms = Some(5000);
        update_ui(&app, &state, &reply, &[200., -1., 250.]);
        assert!(app.get_stale());
        assert!(app.get_problem().contains("disk full"));
        assert!(slint::Model::iter(&app.get_device_rows()).any(|row| {
            row.starts_with("Last history commit:")
                && row.matches(':').count() >= 3
                && !row.contains("1756684800000")
        }));
        assert_eq!(app.get_watts(), "252.0 W");
        let rail = slint::Model::row_data(&app.get_rails(), 0).unwrap();
        assert_eq!(rail.volts, "12.093");
        assert_eq!(rail.amps, "12.500");
        assert_eq!(rail.watts, "151.16");
        for _ in 0..17 {
            app.invoke_acknowledge("queued".into());
        }
        assert!(app.get_notice().contains("Still processing"));
        drop(rx);
        app.invoke_acknowledge("closed".into());
        assert!(app.get_notice().contains("worker stopped"));
    }

    #[test]
    fn stalled_ui_backpressures_worker_and_close_releases_it() {
        let (tx, rx) = mpsc::sync_channel(8);
        let updates = UiUpdates {
            tx,
            wake: Arc::new(|| {}),
        };
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            for _ in 0..8 {
                updates.deliver(|_, _| {}).unwrap();
            }
            done_tx.send(()).unwrap();
            assert!(updates.deliver(|_, _| {}).is_err());
        });
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!worker.is_finished());
        drop(rx);
        worker.join().unwrap();
    }
}
