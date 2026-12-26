//! One hardware owner and a bounded persistence queue keep clients off the polling path.
use crate::{
    alerts::{AlertEngine, Incident},
    device::{HidDevice, simulated_sample},
    history::History,
    model::{DeviceInfo, Telemetry},
};
use anyhow::{Result, ensure};
pub use railwatch_core::{
    clock::{MAX_GAP_MS, monotonic_ms},
    cooling::{ApplyCooling, ApplyDevice},
    model::Snapshot,
};
use railwatch_hardware::cooling::SimulatedCooling;
use std::{
    collections::VecDeque,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

pub static STOP: AtomicBool = AtomicBool::new(false);

/// Install once before starting workers. A signal wakes the reader even if it arrived before poll.
pub fn shutdown_socket() -> std::io::Result<UnixStream> {
    let (reader, writer) = UnixStream::pair()?;
    signal_hook::low_level::pipe::register(libc::SIGTERM, writer.try_clone()?)?;
    signal_hook::low_level::pipe::register(libc::SIGINT, writer)?;
    Ok(reader)
}

const STORAGE_QUEUE_SIZE: usize = 16;
const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_EVIDENCE: usize = 2048;
const MAX_EVIDENCE_WINDOWS: usize = 32;
pub type Shared = Arc<Mutex<Snapshot>>;
enum Persist {
    Sample(Box<Telemetry>, Vec<Incident>, Vec<(String, Telemetry)>),
}
pub struct Runtime {
    pub shared: Shared,
    pub commands: SyncSender<DeviceCommand>,
    pub workers: Vec<thread::JoinHandle<()>>,
}
pub enum DeviceCommand {
    Shutdown,
    Inspect(mpsc::Sender<Result<serde_json::Value>>),
    Device {
        change: ApplyDevice,
        expires: Instant,
        reply: mpsc::Sender<Result<serde_json::Value>>,
    },
    Cooling {
        change: Option<ApplyCooling>,
        expires: Instant,
        reply: mpsc::Sender<Result<serde_json::Value>>,
    },
}

pub fn start(
    database: PathBuf,
    path: Option<PathBuf>,
    simulate: bool,
    fault_after: Option<u64>,
    disconnect_after: Option<u64>,
) -> Result<Runtime> {
    ensure!(
        simulate || (fault_after.is_none() && disconnect_after.is_none()),
        "fault injection requires --simulate"
    );
    let history = History::open(&database)?;
    let (revision, policy) = history.policy()?;
    let active = history.incidents(true, 1000)?;
    let shared = Arc::new(Mutex::new(Snapshot {
        started_at_ms: chrono::Utc::now().timestamp_millis(),
        policy_revision: revision,
        policy: policy.clone(),
        active_incidents: active.clone(),
        ..Default::default()
    }));
    let (tx, rx) = mpsc::sync_channel::<Persist>(STORAGE_QUEUE_SIZE);
    let (command_tx, command_rx) = mpsc::sync_channel::<DeviceCommand>(4);
    let storage_shared = shared.clone();
    let storage = thread::spawn(move || {
        let mut h = history;
        while let Ok(Persist::Sample(t, events, evidence)) = rx.recv() {
            loop {
                let result =
                    h.record_batch(&t, MAX_GAP_MS, &events, &evidence, t.sequence % 60 == 0);
                {
                    let mut s = storage_shared.lock().unwrap();
                    match &result {
                        Ok(()) => {
                            s.storage_error = None;
                            s.last_persisted_at_ms = Some(t.captured_at_ms);
                        }
                        Err(e) => s.storage_error = Some(format!("{e:#}")),
                    }
                }
                if result.is_ok() {
                    break;
                }
                if STOP.load(Ordering::Relaxed) {
                    eprintln!("history could not be flushed: {}", result.unwrap_err());
                    return;
                }
                thread::park_timeout(Duration::from_secs(1));
            }
        }
    });
    let live_shared = shared.clone();
    let monitor = thread::spawn(move || {
        let mut session = uuid::Uuid::new_v4().to_string();
        let mut sequence = 0;
        let mut device: Option<HidDevice> = None;
        let mut engine = AlertEngine::default();
        let mut current_id = String::new();
        let mut ring: VecDeque<Telemetry> = VecDeque::new();
        let mut capturing: Vec<(String, u64)> = vec![];
        // Retained transitions are retried if storage is temporarily backlogged.
        let mut pending_events = vec![];
        let mut pending_evidence = vec![];
        let mut simulated_cooling = SimulatedCooling::default();
        while !STOP.load(Ordering::Relaxed) {
            let cycle = Instant::now();
            // Bound pre-sample work to at most one queued command so bursts cannot starve telemetry.
            if let Ok(command) = command_rx.try_recv() {
                handle_command(
                    command,
                    simulate,
                    &mut device,
                    &mut simulated_cooling,
                    &current_id,
                    &session,
                    &live_shared,
                );
            }
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            if !simulate && device.is_none() {
                match HidDevice::open(path.as_deref()) {
                    Ok(d) => {
                        if current_id != d.info.id {
                            current_id = d.info.id.clone();
                            engine = AlertEngine::default();
                            let restored = History::reader(&database)
                                .and_then(|h| h.incidents(true, 1000))
                                .unwrap_or_else(|_| active.clone());
                            for i in restored {
                                if i.device_id == current_id {
                                    engine.active.insert(i.kind.clone(), i);
                                }
                            }
                            capturing.clear();
                        }
                        session = uuid::Uuid::new_v4().to_string();
                        ring.clear();
                        live_shared.lock().unwrap().device = Some(d.info.clone());
                        device = Some(d);
                    }
                    Err(e) => {
                        let mut s = live_shared.lock().unwrap();
                        s.connected = false;
                        s.last_error = Some(format!("{e:#}"));
                        drop(s);
                        wait_or_command(
                            Instant::now() + Duration::from_secs(2),
                            &command_rx,
                            simulate,
                            &mut device,
                            &mut simulated_cooling,
                            &current_id,
                            &session,
                            &live_shared,
                        );
                        continue;
                    }
                }
            }
            let mut result = if simulate {
                if disconnect_after.is_some_and(|n| sequence >= n) {
                    Err(anyhow::anyhow!("simulated disconnect"))
                } else {
                    Ok(simulated_sample(
                        sequence,
                        fault_after.is_some_and(|n| sequence >= n),
                    ))
                }
            } else {
                device.as_mut().unwrap().telemetry()
            };
            if simulate && current_id.is_empty() {
                current_id = "demo-ai1600ts".into();
                for i in &active {
                    if i.device_id == current_id {
                        engine.active.insert(i.kind.clone(), i.clone());
                    }
                }
                live_shared.lock().unwrap().device = Some(DeviceInfo {
                    id: current_id.clone(),
                    model: "MPG Ai1600TS (simulated)".into(),
                    pid: 0x808c,
                    serial: None,
                    revision: None,
                    path: "simulator".into(),
                    backend: "simulator".into(),
                    simulated: true,
                    capabilities: vec![
                        "telemetry".into(),
                        "conductor_currents".into(),
                        "hardware_alerts".into(),
                    ],
                });
            }
            match &mut result {
                Ok(t) => {
                    t.session_id = session.clone();
                    t.sequence = sequence;
                    if simulate {
                        t.captured_at_ms = chrono::Utc::now().timestamp_millis();
                        t.monotonic_ms = monotonic_ms();
                        let cooling = simulated_cooling.configuration(&current_id, &session);
                        let settings = cooling.settings;
                        t.fan.mode_raw = Some(settings.mode_raw);
                        t.fan.requested_duty_percent = Some(settings.duty_percent);
                        t.fan.zero_fan = Some(settings.zero_fan);
                        let duty =
                            if cooling.mode == Some(railwatch_core::cooling::CoolingMode::Custom) {
                                settings.duty_percent
                            } else {
                                35
                            };
                        t.fan.actual_duty_percent = Some(duty);
                        t.fan.calculated_duty_percent = Some(duty);
                        t.fan.rpm = i64::from(duty) * 20;
                    }
                    let policy = {
                        let shared = live_shared.lock().unwrap();
                        sync_acknowledgements(&shared, &mut engine);
                        shared.policy.clone()
                    };
                    let events = engine.observe(t, &policy, MAX_GAP_MS);
                    for event in &events {
                        if event.recovered_at_ms.is_none() {
                            if capturing.len() == MAX_EVIDENCE_WINDOWS {
                                capturing.remove(0);
                                live_shared.lock().unwrap().truncated_evidence_windows += 1;
                            }
                            for pre in &ring {
                                pending_evidence.push((event.id.clone(), pre.clone()));
                            }
                            capturing.push((event.id.clone(), t.monotonic_ms + 120_000));
                        }
                    }
                    pending_events.extend(events);
                    capturing.retain(|(_, until)| t.monotonic_ms <= *until);
                    for (id, _) in &capturing {
                        pending_evidence.push((id.clone(), t.clone()));
                    }
                    ring.push_back(t.clone());
                    while ring
                        .front()
                        .is_some_and(|p| t.monotonic_ms.saturating_sub(p.monotonic_ms) > 60_000)
                    {
                        ring.pop_front();
                    }
                    bound_pending(&mut pending_events, &mut pending_evidence, &live_shared);
                    let item = Persist::Sample(
                        Box::new(t.clone()),
                        std::mem::take(&mut pending_events),
                        std::mem::take(&mut pending_evidence),
                    );
                    let mut s = live_shared.lock().unwrap();
                    if let Err(e) = tx.try_send(item) {
                        s.dropped_samples += 1;
                        s.storage_error = Some(
                            "storage queue full; live monitoring continues, history has gaps"
                                .into(),
                        );
                        if let mpsc::TrySendError::Full(Persist::Sample(_, events, evidence)) = e {
                            pending_events = events;
                            pending_evidence = evidence;
                        }
                    }
                    // Preserve any acknowledgement recorded while observe() ran unlocked.
                    sync_acknowledgements(&s, &mut engine);
                    s.connected = true;
                    s.last_error = None;
                    s.telemetry = Some(t.clone());
                    s.active_incidents = engine.active.values().cloned().collect();
                }
                Err(e) => {
                    let mut s = live_shared.lock().unwrap();
                    s.connected = false;
                    s.last_error = Some(format!("{e:#}"));
                    if let Some(last) = &s.telemetry {
                        if let Some(event) = engine.monitoring_lost(
                            last,
                            &format!("{e:#}"),
                            chrono::Utc::now().timestamp_millis(),
                        ) {
                            pending_events.push(event.clone());
                            pending_evidence
                                .extend(ring.iter().cloned().map(|t| (event.id.clone(), t)));
                        }
                        if !pending_events.is_empty() || !pending_evidence.is_empty() {
                            let item = Persist::Sample(
                                Box::new(last.clone()),
                                std::mem::take(&mut pending_events),
                                std::mem::take(&mut pending_evidence),
                            );
                            if let Err(mpsc::TrySendError::Full(Persist::Sample(
                                _,
                                events,
                                evidence,
                            ))) = tx.try_send(item)
                            {
                                pending_events = events;
                                pending_evidence = evidence;
                                s.storage_error =
                                    Some("storage queue full; incident persistence pending".into());
                            }
                        }
                    }
                    sync_acknowledgements(&s, &mut engine);
                    s.active_incidents = engine.active.values().cloned().collect();
                    device = None;
                }
            }
            sequence += 1;
            wait_or_command(
                cycle + Duration::from_millis(1000),
                &command_rx,
                simulate,
                &mut device,
                &mut simulated_cooling,
                &current_id,
                &session,
                &live_shared,
            );
        }
    });
    Ok(Runtime {
        shared,
        commands: command_tx,
        workers: vec![monitor, storage],
    })
}

fn sync_acknowledgements(shared: &Snapshot, engine: &mut AlertEngine) {
    for incident in &shared.active_incidents {
        if incident.acknowledged_at_ms.is_some() {
            if let Some(active) = engine.active.get_mut(&incident.kind) {
                if active.id == incident.id {
                    active.acknowledged_at_ms = incident.acknowledged_at_ms;
                }
            }
        }
    }
}

fn handle_command(
    command: DeviceCommand,
    simulate: bool,
    device: &mut Option<HidDevice>,
    simulated_cooling: &mut SimulatedCooling,
    current_id: &str,
    session: &str,
    live_shared: &Shared,
) {
    match command {
        DeviceCommand::Shutdown => {}
        DeviceCommand::Inspect(reply) => {
            let result = match device.as_mut() {
                Some(d) => inspect(d),
                None => Err(anyhow::anyhow!(
                    "hardware is not connected; simulator has no hardware configuration"
                )),
            };
            let _ = reply.send(result);
        }
        DeviceCommand::Device {
            change,
            expires,
            reply,
        } => {
            let result = (|| -> Result<serde_json::Value> {
                ensure!(
                    Instant::now() < expires,
                    "Device request expired. No command was sent."
                );
                ensure!(
                    live_shared.lock().unwrap().connected,
                    "PSU is disconnected."
                );
                let config = if simulate {
                    simulated_cooling.apply_device(&change, current_id, session)?
                } else {
                    device
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("PSU is disconnected"))?
                        .apply_device(&change, session)?
                };
                Ok(serde_json::json!({"configuration":config}))
            })();
            let _ = reply.send(result);
        }
        DeviceCommand::Cooling {
            change,
            expires,
            reply,
        } => {
            let result = (|| -> Result<serde_json::Value> {
                ensure!(
                    Instant::now() < expires,
                    "Cooling request expired before execution. No write was sent."
                );
                ensure!(
                    live_shared.lock().unwrap().connected,
                    "PSU is disconnected. Read settings after reconnecting."
                );
                let config = if simulate {
                    match change {
                        Some(change) => simulated_cooling.apply(&change, current_id, session)?,
                        None => simulated_cooling.configuration(current_id, session),
                    }
                } else {
                    let d = device
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("PSU is disconnected"))?;
                    match change {
                        Some(change) => d.apply_cooling(&change, session)?,
                        None => d.cooling_configuration(session)?,
                    }
                };
                Ok(serde_json::json!({"configuration":config}))
            })();
            let _ = reply.send(result);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_or_command(
    deadline: Instant,
    command_rx: &mpsc::Receiver<DeviceCommand>,
    simulate: bool,
    device: &mut Option<HidDevice>,
    simulated_cooling: &mut SimulatedCooling,
    current_id: &str,
    session: &str,
    live_shared: &Shared,
) {
    while !STOP.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match command_rx.recv_timeout(remaining) {
            Ok(command) if !STOP.load(Ordering::Relaxed) => handle_command(
                command,
                simulate,
                device,
                simulated_cooling,
                current_id,
                session,
                live_shared,
            ),
            _ => break,
        }
    }
}

// Keep monitoring alive through a prolonged disk failure or alarm storm. Loss is explicit.
fn bound_pending(
    events: &mut Vec<Incident>,
    evidence: &mut Vec<(String, Telemetry)>,
    shared: &Shared,
) {
    let lost_events = events.len().saturating_sub(MAX_PENDING_EVENTS);
    let lost_evidence = evidence.len().saturating_sub(MAX_PENDING_EVIDENCE);
    if lost_events > 0 || lost_evidence > 0 {
        events.drain(..lost_events);
        evidence.drain(..lost_evidence);
        let mut state = shared.lock().unwrap();
        state.dropped_incident_updates += lost_events as u64;
        state.dropped_evidence_samples += lost_evidence as u64;
    }
}
fn inspect(d: &mut HidDevice) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(d.diagnostics()?)?)
}
