use railwatch::ipc::{INTERFACE, call, read_frame, send};
use railwatch_client::{Connection, IncidentSummary, IncidentsReply};
use serde_json::json;
use std::{
    io::BufReader,
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
struct Daemon(Child);
#[test]
fn cooling_configuration_checks_access_identity_and_readback() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path(), &[]);
    let read = dir.path().join("run/monitor.sock");
    let control = dir.path().join("run/control.sock");
    assert!(call(&read, "CoolingConfiguration", json!({})).is_err());
    let started = Instant::now();
    let config =
        call(&control, "CoolingConfiguration", json!({})).unwrap()["configuration"].clone();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "control commands must execute without waiting for the next 1 s poll"
    );
    assert_eq!(config["writable"], true);
    let change = json!({"device_id":config["device_id"], "session_id":config["session_id"], "expected":config["settings"], "mode":"custom", "duty_percent":55, "zero_fan":false});
    assert!(call(&read, "ApplyCooling", change.clone()).is_err());
    let mut invalid = change.clone();
    invalid["duty_percent"] = json!(101);
    assert!(call(&control, "ApplyCooling", invalid).is_err());
    let mut wrong_device = change.clone();
    wrong_device["device_id"] = json!("another-device");
    assert!(call(&control, "ApplyCooling", wrong_device).is_err());
    let mut old_session = change.clone();
    old_session["session_id"] = json!("old-attachment");
    assert!(call(&control, "ApplyCooling", old_session).is_err());
    let updated = call(&control, "ApplyCooling", change.clone()).unwrap()["configuration"].clone();
    assert_eq!(updated["mode"], "custom");
    assert_eq!(updated["settings"]["duty_percent"], 55);
    assert_eq!(updated["settings"]["zero_fan"], false);
    assert_eq!(
        call(&control, "CoolingConfiguration", json!({})).unwrap()["configuration"]["settings"],
        updated["settings"]
    );
    assert!(call(&control, "ApplyCooling", change.clone()).is_err());
    wait_until(|| {
        call(&read, "Snapshot", json!({}))
            .is_ok_and(|v| v["snapshot"]["telemetry"]["fan"]["requested_duty_percent"] == 55)
    });
    let mut protection = updated["safeguard"]["settings"].clone();
    assert_eq!(protection["imbalance_ma"], 5500);
    protection["overcurrent_ma"] = json!(13000);
    let device_change = json!({"device_id":config["device_id"],"session_id":config["session_id"],"action":{"kind":"safeguard","expected":updated["safeguard"]["raw"],"settings":protection}});
    assert!(call(&read, "ApplyDevice", device_change.clone()).is_err());
    for (field, value) in [
        ("overcurrent_ma", json!(9999)),
        ("overcurrent_ma", json!(14001)),
        ("overcurrent_ma", json!(13001)),
        ("imbalance_ma", json!(3999)),
        ("imbalance_ma", json!(8001)),
        ("overcurrent_delay", json!(4)),
        ("overcurrent_delay", json!(31)),
        ("imbalance_delay", json!(4)),
        ("imbalance_delay", json!(31)),
        ("warning_time", json!(29)),
        ("warning_time", json!(241)),
        ("warning_time", json!(1.5)),
        ("warning_time", json!(-1)),
        ("enabled", json!("true")),
    ] {
        let mut invalid = device_change.clone();
        invalid["action"]["settings"][field] = value;
        assert!(call(&control, "ApplyDevice", invalid).is_err(), "{field}");
    }
    assert_eq!(
        call(&control, "CoolingConfiguration", json!({})).unwrap()["configuration"]["safeguard"],
        updated["safeguard"]
    );
    let protected =
        call(&control, "ApplyDevice", device_change.clone()).unwrap()["configuration"].clone();
    assert_eq!(protected["safeguard"]["settings"]["overcurrent_ma"], 13000);
    assert_eq!(
        protected["safeguard"]["raw"],
        json!([1, 208, 224, 88, 224, 20, 20, 180])
    );
    assert_eq!(protected["safeguard"]["settings"]["imbalance_ma"], 5500);
    assert!(call(&control, "ApplyDevice", device_change).is_err());
    let save = json!({"device_id":config["device_id"],"session_id":config["session_id"],"action":{"kind":"save","expected_fan":protected["settings"],"expected_safeguard":protected["safeguard"]["raw"]}});
    call(&control, "ApplyDevice", save.clone()).unwrap();
    let buzzer = json!({"device_id":config["device_id"],"session_id":config["session_id"],"action":{"kind":"buzzer"}});
    call(&control, "ApplyDevice", buzzer).unwrap();
    drop(daemon);
    let _next = start(dir.path(), &[]);
    assert!(call(&control, "ApplyCooling", change).is_err());
    assert!(call(&control, "ApplyDevice", save).is_err());
}

#[test]
fn daily_price_controls_round_trip_and_require_control_access() {
    let dir = tempfile::tempdir().unwrap();
    let _daemon = start(dir.path(), &[]);
    let read = dir.path().join("run/monitor.sock");
    let control = dir.path().join("run/control.sock");
    let currency = json!({"currency":"BRL","expected":null});
    assert!(call(&read, "SetCurrency", currency.clone()).is_err());
    call(&control, "SetCurrency", currency.clone()).unwrap();
    assert!(call(&control, "SetCurrency", currency).is_err());
    let request = json!({"date":"2000-01-01","timezone":"America/Sao_Paulo","microcurrency_per_kwh":1_165_000,"original":null});
    assert!(call(&read, "SaveDailyTariff", request.clone()).is_err());
    let first = call(&control, "SaveDailyTariff", request.clone()).unwrap()["tariff"].clone();
    assert!(call(&control, "SaveDailyTariff", request.clone()).is_err());
    let mut edit = request;
    edit["original"] = first.clone();
    edit["date"] = json!("2000-01-02");
    edit["microcurrency_per_kwh"] = json!(1_200_000);
    let mut updated = call(&control, "SaveDailyTariff", edit.clone()).unwrap()["tariff"].clone();
    assert_ne!(updated["effective_at_ms"], first["effective_at_ms"]);
    assert!(call(&control, "SaveDailyTariff", edit).is_err());
    assert_eq!(
        call(&read, "Tariffs", json!({})).unwrap()["tariffs"],
        json!([updated.clone()])
    );
    assert!(call(&read, "RemoveTariff", json!({"original":updated})).is_err());
    assert!(call(&control, "RemoveTariff", json!({"original":first})).is_err());
    call(
        &control,
        "SetCurrency",
        json!({"currency":"USD","expected":"BRL"}),
    )
    .unwrap();
    assert!(call(&control, "RemoveTariff", json!({"original":updated})).is_err());
    updated["currency"] = json!("USD");
    let prices = call(&read, "Tariffs", json!({})).unwrap();
    assert_eq!(prices["currency"], "USD");
    assert_eq!(prices["tariffs"], json!([updated.clone()]));
    call(&control, "RemoveTariff", json!({"original":updated})).unwrap();
    assert_eq!(
        call(&read, "Tariffs", json!({})).unwrap()["tariffs"],
        json!([])
    );
    assert_eq!(
        call(&read, "Tariffs", json!({})).unwrap()["currency"],
        "USD"
    );
    // Verify CLI tariff currency and remove subcommands end-to-end.
    let status = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args(["tariff", "currency", "EUR"])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        call(&read, "Tariffs", json!({})).unwrap()["currency"],
        "EUR"
    );
    let status = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args([
            "tariff",
            "set",
            "--price",
            "0.50",
            "--currency",
            "EUR",
            "--effective",
            "2026-09-01T00:00:00Z",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let status = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args(["tariff", "remove", "--effective", "2026-09-01T00:00:00Z"])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        call(&read, "Tariffs", json!({})).unwrap()["tariffs"],
        json!([])
    );
}

#[test]
fn daemon_sends_systemd_ready_notification() {
    use std::os::unix::net::UnixDatagram;
    let dir = tempfile::tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let notify = UnixDatagram::bind(&notify_path).unwrap();
    notify
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_railwatchd"))
        .env("NOTIFY_SOCKET", &notify_path)
        .args(["--simulate", "--runtime-dir"])
        .arg(dir.path().join("run"))
        .arg("--database")
        .arg(dir.path().join("history.db"))
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut buf = [0u8; 64];
    let n = notify.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"READY=1");
    // Socket must already be accepting connections as soon as READY=1 arrives.
    call(&dir.path().join("run/monitor.sock"), "Snapshot", json!({})).unwrap();
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.0.try_wait() {
            return;
        }
        unsafe {
            libc::kill(self.0.id() as i32, libc::SIGTERM);
        }
        let _ = self.0.wait();
    }
}

#[test]
fn notifier_exits_cleanly_during_the_two_second_wait() {
    let dir = tempfile::tempdir().unwrap();
    let _daemon = start(dir.path(), &[]);
    let mut notifier = Daemon(
        Command::new(env!("CARGO_BIN_EXE_railwatch"))
            .env("XDG_STATE_HOME", dir.path())
            .arg("--runtime-dir")
            .arg(dir.path().join("run"))
            .args(["notify", "run", "--silent"])
            .spawn()
            .unwrap(),
    );
    wait_until(|| dir.path().join("railwatch/notifier.lock").exists());
    let start = Instant::now();
    assert_eq!(
        unsafe { libc::kill(notifier.0.id() as i32, libc::SIGTERM) },
        0
    );
    wait_until(|| notifier.0.try_wait().unwrap().is_some());
    assert!(notifier.0.wait().unwrap().success());
    assert!(start.elapsed() < Duration::from_secs(1));
}

fn start(dir: &Path, extra: &[&str]) -> Daemon {
    let child = Command::new(env!("CARGO_BIN_EXE_railwatchd"))
        .args(["--simulate", "--runtime-dir"])
        .arg(dir.join("run"))
        .arg("--database")
        .arg(dir.join("history.db"))
        .args(extra)
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let d = Daemon(child);
    wait_until(|| call(&dir.join("run/monitor.sock"), "Snapshot", json!({})).is_ok());
    d
}
fn wait_until(mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(12);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for daemon");
        thread::sleep(Duration::from_millis(100));
    }
}
#[test]
fn daemon_cli_durability_faults_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let d = start(dir.path(), &["--fault-after", "1"]);
    let read = dir.path().join("run/monitor.sock");
    let control = dir.path().join("run/control.sock");
    wait_until(|| {
        call(&read, "Incidents", json!({"active":true,"limit":100}))
            .is_ok_and(|v| v["incidents"].as_array().unwrap().len() == 3)
    });
    let incidents = call(&read, "Incidents", json!({"active":true,"limit":100})).unwrap();
    let id = incidents["incidents"][0]["id"].as_str().unwrap();
    assert!(call(&read, "Acknowledge", json!({"id":id})).is_err());
    call(&control, "Acknowledge", json!({"id":id})).unwrap();
    assert!(!call(&read,"Incidents",json!({"active":true,"limit":100})).unwrap()["incidents"][0]["acknowledged_at_ms"].is_null());
    assert!(
        !call(&read, "Evidence", json!({"id":id})).unwrap()["samples"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let policy = call(&read, "Policy", json!({})).unwrap();
    call(
        &control,
        "SetPolicy",
        json!({"expected_revision":0,"policy":policy["policy"]}),
    )
    .unwrap();
    assert!(
        call(
            &control,
            "SetPolicy",
            json!({"expected_revision":0,"policy":policy["policy"]})
        )
        .is_err()
    );
    assert!(call(&read, "Snapshot", json!({"typo":1})).is_err());
    let before = call(&read, "Snapshot", json!({})).unwrap();
    let mut client = Connection::new(read.clone());
    let live: IncidentsReply<IncidentSummary> =
        client.call_typed("ActiveIncidents", json!({})).unwrap();
    let acknowledged = live.incidents.iter().find(|i| i.id == id).unwrap();
    assert!(acknowledged.acknowledged_at_ms.is_some());
    let from = before["snapshot"]["started_at_ms"].as_i64().unwrap() / 60000 * 60000;
    let q = json!({"device_id":"demo-ai1600ts","from_ms":from,"to_ms":from+120000,"period":"hour","timezone":"UTC"});
    let unpriced = call(&read, "Energy", q.clone()).unwrap();
    assert!(unpriced["buckets"][0]["cost"].is_null());
    call(
        &control,
        "SetTariff",
        json!({"tariff":{"effective_at_ms":from,"microcurrency_per_kwh":1000000,"currency":"BRL"}}),
    )
    .unwrap();
    assert!(call(&read, "Energy", q.clone()).unwrap()["buckets"][0]["cost"].is_string());
    let output = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args(["--json", "watch", "--count", "2"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let full = String::from_utf8(output.stdout).unwrap();
    assert_eq!(full.lines().count(), 2);
    let first: serde_json::Value = serde_json::from_str(full.lines().next().unwrap()).unwrap();
    assert!(first["snapshot"]["active_incidents"][0]["trigger_sample"].is_object());
    let output = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args(["plugin-stream", "--compact", "--count", "2"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.iter().filter(|e| e["kind"] == "snapshot").count(), 2);
    let snapshot = &events[0]["data"]["snapshot"];
    let telemetry = &snapshot["telemetry"];
    assert_eq!(
        snapshot["device"]["model"],
        before["snapshot"]["device"]["model"]
    );
    assert_eq!(
        telemetry["connector_currents_ma"].as_array().unwrap().len(),
        2
    );
    assert!(telemetry["fan"]["rpm"].is_number());
    assert!(telemetry["session_id"].is_string());
    assert!(telemetry["power_uw"].is_number());
    assert_eq!(snapshot["active_incidents"], json!(live.incidents));
    let history = events.iter().find(|e| e["kind"] == "history").unwrap();
    let recent = history["incidents"]["incidents"].as_array().unwrap();
    assert_eq!(recent.len(), 3);
    assert_eq!(recent[0], json!(acknowledged));
    let mut stream = UnixStream::connect(&read).unwrap();
    send(
        &mut stream,
        &json!({"method":format!("{INTERFACE}.Watch"),"more":true,"parameters":{"unexpected":1}}),
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let watch_err = read_frame(&mut reader, 1_000_000).unwrap().unwrap();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&watch_err)
            .unwrap()
            .get("error")
            .is_some()
    );
    let mut stream = UnixStream::connect(&read).unwrap();
    send(
        &mut stream,
        &json!({"method":format!("{INTERFACE}.Snapshot"),"parameters":{}}),
    )
    .unwrap();
    let framed = read_frame(&mut BufReader::new(stream), 1_000_000)
        .unwrap()
        .unwrap();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&framed)
            .unwrap()
            .get("parameters")
            .is_some()
    );
    drop(d);
    let _restarted = start(dir.path(), &["--fault-after", "0"]);
    wait_until(|| {
        call(&read, "Snapshot", json!({}))
            .is_ok_and(|v| v["snapshot"]["telemetry"]["sequence"].as_u64().is_some())
    });
    let resumed = call(&read, "Incidents", json!({"active":true,"limit":100})).unwrap();
    assert_eq!(resumed["incidents"].as_array().unwrap().len(), 3);
    assert_eq!(resumed["incidents"][0]["id"], id);
    assert!(!resumed["incidents"][0]["acknowledged_at_ms"].is_null());
    assert!(call(&read, "Energy", q).unwrap()["buckets"][0]["cost"].is_string());
}
#[test]
fn disconnection_freezes_values_and_stops_energy() {
    let dir = tempfile::tempdir().unwrap();
    let _d = start(dir.path(), &["--disconnect-after", "2"]);
    let socket = dir.path().join("run/monitor.sock");
    wait_until(|| {
        call(&socket, "Snapshot", json!({}))
            .is_ok_and(|v| v["snapshot"]["last_error"] == "simulated disconnect")
    });
    let v = call(&socket, "Snapshot", json!({})).unwrap();
    assert_eq!(v["stale"], true);
    assert_eq!(v["snapshot"]["telemetry"]["sequence"], 1);
    assert!(v["snapshot"]["telemetry"]["power_uw"].as_i64().unwrap() > 0);
}

#[test]
fn storage_backlog_keeps_monitoring_and_reads_available_then_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let _daemon = start(dir.path(), &["--fault-after", "1"]);
    let socket = dir.path().join("run/monitor.sock");
    wait_until(|| {
        call(&socket, "Snapshot", json!({}))
            .is_ok_and(|v| !v["snapshot"]["last_persisted_at_ms"].is_null())
    });
    let writer = rusqlite::Connection::open(dir.path().join("history.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    wait_until(|| {
        call(&socket, "Snapshot", json!({}))
            .is_ok_and(|v| v["snapshot"]["storage_error"].is_string())
    });
    let before = call(&socket, "Snapshot", json!({})).unwrap();
    // WAL readers must work even while another connection prevents all writes.
    call(&socket, "Tariffs", json!({})).unwrap();
    call(&socket, "Incidents", json!({"limit":10})).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    let blocked = loop {
        let v = call(&socket, "Snapshot", json!({})).unwrap();
        if v["snapshot"]["dropped_samples"].as_u64().unwrap() > 0 {
            break v;
        }
        assert!(Instant::now() < deadline, "storage queue never filled");
        thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(blocked["stale"], false);
    // Notifications must see incidents that have not yet reached SQLite.
    let live = call(&socket, "ActiveIncidents", json!({})).unwrap();
    let summaries: IncidentsReply<IncidentSummary> =
        serde_json::from_value(json!({"incidents":blocked["snapshot"]["active_incidents"]}))
            .unwrap();
    assert_eq!(live["incidents"], json!(summaries.incidents));
    assert!(
        blocked["snapshot"]["telemetry"]["sequence"]
            .as_u64()
            .unwrap()
            > before["snapshot"]["telemetry"]["sequence"]
                .as_u64()
                .unwrap()
                + 10
    );
    assert_eq!(
        blocked["snapshot"]["active_incidents"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    writer.execute_batch("ROLLBACK").unwrap();
    let at = blocked["snapshot"]["telemetry"]["captured_at_ms"]
        .as_i64()
        .unwrap();
    wait_until(|| {
        call(&socket, "Snapshot", json!({})).is_ok_and(|v| {
            v["snapshot"]["storage_error"].is_null()
                && v["snapshot"]["last_persisted_at_ms"]
                    .as_i64()
                    .is_some_and(|p| p > at)
        })
    });
    let incidents = call(&socket, "Incidents", json!({"active":true,"limit":10})).unwrap();
    assert_eq!(incidents["incidents"].as_array().unwrap().len(), 3);
    for i in incidents["incidents"].as_array().unwrap() {
        assert!(
            !call(&socket, "Evidence", json!({"id":i["id"]})).unwrap()["samples"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn persistent_plugin_stream_reconnects_without_restarting_process() {
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path(), &[]);
    let child = Command::new(env!("CARGO_BIN_EXE_railwatch"))
        .arg("--runtime-dir")
        .arg(dir.path().join("run"))
        .args(["plugin-stream", "--compact"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut client = Daemon(child);
    let stdout = client.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            if tx.send(value).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut old_session = String::new();
    while old_session.is_empty() {
        assert!(Instant::now() < deadline);
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if event["kind"] == "snapshot" {
            old_session = event["data"]["snapshot"]["telemetry"]["session_id"]
                .as_str()
                .unwrap_or("")
                .into();
        }
    }
    drop(daemon);
    let _restarted = start(dir.path(), &[]);
    let mut offline = false;
    let mut recovered = false;
    while !recovered {
        assert!(Instant::now() < deadline, "stream did not recover");
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        offline |= event["kind"] == "offline";
        if event["kind"] == "snapshot" {
            if let Some(session) = event["data"]["snapshot"]["telemetry"]["session_id"].as_str() {
                recovered = session != old_session;
            }
        }
    }
    assert!(offline, "disconnect must be explicit");
    assert!(
        client.0.try_wait().unwrap().is_none(),
        "the same Rust stream process must survive reconnect"
    );
    drop(client);
    drop(rx);
    reader.join().unwrap();
}
