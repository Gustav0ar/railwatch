//! One Rust process adapts the Unix socket stream to Noctalia's line-oriented API.
use crate::ipc::{self, INTERFACE};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use chrono_tz::Tz;
use serde_json::{Value, json};
use std::{
    fmt,
    io::{BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

/// Distinguishes a closed stdout pipe (Noctalia stopped the child) from a daemon socket BrokenPipe.
#[derive(Debug)]
struct OutputClosed;

impl fmt::Display for OutputClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("output pipe closed")
    }
}

impl std::error::Error for OutputClosed {}

fn publish(output: &mut impl Write, event: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let io_result = output.write_all(&line).and_then(|()| output.flush());
    match io_result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(OutputClosed.into()),
        Err(e) => Err(e.into()),
    }
}

pub fn stream(
    socket: &Path,
    timezone: &str,
    count: Option<usize>,
    compact: bool,
    output: &mut impl Write,
) -> Result<()> {
    ensure!(count != Some(0), "count must be positive");
    let tz: Tz = timezone.parse()?;
    let mut delivered = 0;
    loop {
        let result = connected(socket, tz, count, compact, &mut delivered, output);
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Only exit cleanly when stdout itself closed, not when the daemon socket broke.
                if e.is::<OutputClosed>() {
                    return Ok(());
                }
                if let Err(pub_err) = publish(
                    output,
                    &json!({"kind":"offline","message":format!("{e:#}")}),
                ) {
                    if pub_err.is::<OutputClosed>() {
                        return Ok(());
                    }
                    return Err(pub_err);
                }
                if count.is_some() {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}
fn connected(
    socket: &Path,
    tz: Tz,
    count: Option<usize>,
    compact: bool,
    delivered: &mut usize,
    output: &mut impl Write,
) -> Result<()> {
    let mut stream = UnixStream::connect(socket).context("connect to railwatchd")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let params = if compact {
        json!({"compact":true})
    } else {
        json!({})
    };
    ipc::send(
        &mut stream,
        &json!({"method":format!("{INTERFACE}.Watch"),"parameters":params,"more":true}),
    )?;
    let mut reader = BufReader::new(stream);
    let mut next_history = Instant::now();
    loop {
        let bytes =
            ipc::read_frame(&mut reader, 4 * 1024 * 1024)?.context("railwatchd disconnected")?;
        let mut reply: Value = serde_json::from_slice(&bytes)?;
        ensure!(reply.get("error").is_none(), "daemon error: {reply}");
        let data = reply.get_mut("parameters").context("missing snapshot")?;
        if let Some(captured) = data["snapshot"]["telemetry"]["monotonic_ms"].as_u64() {
            let age = crate::runtime::monotonic_ms().saturating_sub(captured);
            data["age_ms"] = json!(age);
            if age > crate::runtime::MAX_GAP_MS {
                data["stale"] = json!(true);
            }
        }
        let mut event = json!({"kind":"snapshot"});
        event["data"] = data.take();
        publish(output, &event)?;
        *delivered += 1;
        if Instant::now() >= next_history {
            if let Some(device) = event["data"]["snapshot"]["device"]["id"].as_str() {
                next_history = Instant::now() + Duration::from_secs(15);
                let result = (|| -> Result<Value> {
                    let now = Utc::now();
                    let (start, _) = crate::calendar::today(now, tz)?;
                    let end = now.timestamp_millis() / 60_000 * 60_000 + 60_000;
                    let energy = ipc::call(
                        socket,
                        "Energy",
                        json!({"device_id":device,"from_ms":start,"to_ms":end,"period":"day","timezone":tz.name()}),
                    )?;
                    let query = if compact {
                        json!({"limit":4,"compact":true})
                    } else {
                        json!({"limit":10})
                    };
                    let incidents = ipc::call(socket, "Incidents", query)?;
                    Ok(json!({"kind":"history","energy":energy,"incidents":incidents}))
                })();
                match result {
                    Ok(event) => publish(output, &event)?,
                    Err(e) => publish(
                        output,
                        &json!({"kind":"history_error","message":format!("{e:#}")}),
                    )?,
                }
            }
        }
        if count.is_some_and(|limit| *delivered >= limit) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct BrokenPipeWriter;
    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn closed_stdout_while_offline_exits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.sock");
        let mut writer = BrokenPipeWriter;
        assert!(stream(&missing, "UTC", Some(1), false, &mut writer).is_ok());
    }

    #[test]
    fn daemon_broken_pipe_is_not_treated_as_closed_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("closing.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let peer = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            drop(conn);
        });
        let mut out = Vec::new();
        let err = stream(&sock, "UTC", Some(1), false, &mut out);
        peer.join().unwrap();
        assert!(err.is_err());
        let line: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(line["kind"], "offline");
    }
}
