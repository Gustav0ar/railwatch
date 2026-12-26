use anyhow::{Context, Result, ensure};
use clap::Parser;
use railwatch::{
    ipc::{Service, serve_client},
    runtime::{self, STOP},
};
use std::{
    fs::{self, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
            net::{SocketAddr, UnixDatagram, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
const MAX_READ_CLIENTS: usize = 32;
const MAX_CONTROL_CLIENTS: usize = 8;
#[derive(Parser)]
#[command(version, about = "Railwatch telemetry and history daemon")]
struct Args {
    #[arg(long, default_value = "/run/railwatch")]
    runtime_dir: PathBuf,
    #[arg(long, default_value = "/var/lib/railwatch/history.db")]
    database: PathBuf,
    #[arg(long)]
    device: Option<PathBuf>,
    /// Optional Unix group allowed to change local policy and prices.
    #[arg(long)]
    control_group: Option<String>,
    #[arg(long)]
    simulate: bool,
    #[arg(long, requires = "simulate")]
    fault_after: Option<u64>,
    #[arg(long, requires = "simulate")]
    disconnect_after: Option<u64>,
    /// Exit after N seconds, for qualification runs.
    #[arg(long)]
    run_for: Option<u64>,
}
/// Signal systemd (`Type=notify`) once sockets are bound and workers have started.
fn notify_ready() {
    let Some(target) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let bytes = target.as_bytes();
    if bytes.is_empty() {
        return;
    }
    let Ok(socket) = UnixDatagram::unbound() else {
        return;
    };
    if let Some(abstract_name) = bytes.strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;
        if let Ok(addr) = SocketAddr::from_abstract_name(abstract_name) {
            let _ = socket.send_to_addr(b"READY=1", &addr);
        }
    } else {
        let _ = socket.send_to(b"READY=1", Path::new(&target));
    }
}
fn bind(path: &Path, mode: u32) -> Result<UnixListener> {
    if let Ok(m) = fs::symlink_metadata(path) {
        ensure!(
            m.file_type().is_socket(),
            "refusing to remove non-socket {}",
            path.display()
        );
        ensure!(
            UnixStream::connect(path).is_err(),
            "another daemon is listening at {}",
            path.display()
        );
        fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    l.set_nonblocking(true)?;
    Ok(l)
}
fn main() -> Result<()> {
    let a = Args::parse();
    let shutdown = runtime::shutdown_socket()?;
    unsafe { libc::umask(0o077) };
    fs::create_dir_all(&a.runtime_dir)?;
    let meta = fs::symlink_metadata(&a.runtime_dir)?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "runtime directory must be a directory, not a symlink"
    );
    ensure!(
        meta.permissions().mode() & 0o022 == 0,
        "runtime directory must not be writable by group or others"
    );
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(a.runtime_dir.join("daemon.lock"))?;
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "another daemon owns this runtime directory"
    );
    if let Some(parent) = a.database.parent() {
        fs::create_dir_all(parent)?;
    }
    let read_path = a.runtime_dir.join("monitor.sock");
    let control_path = a.runtime_dir.join("control.sock");
    let read = bind(&read_path, 0o660)?;
    let control = bind(&control_path, 0o600)?;
    if let Some(group) = &a.control_group {
        let name = std::ffi::CString::new(group.as_str())?;
        let entry = unsafe { libc::getgrnam(name.as_ptr()) };
        ensure!(!entry.is_null(), "control group does not exist: {group}");
        let gid = unsafe { (*entry).gr_gid };
        let path = std::ffi::CString::new(control_path.as_os_str().as_encoded_bytes())?;
        ensure!(
            unsafe { libc::chown(path.as_ptr(), !0, gid) } == 0,
            "set control socket group: {}",
            std::io::Error::last_os_error()
        );
        fs::set_permissions(&control_path, fs::Permissions::from_mode(0o660))?;
    }
    let rt = runtime::start(
        a.database.clone(),
        a.device,
        a.simulate,
        a.fault_after,
        a.disconnect_after,
    )?;
    let service = Service {
        shared: rt.shared.clone(),
        database: a.database,
        commands: rt.commands,
    };
    let read_clients = Arc::new(AtomicUsize::new(0));
    let control_clients = Arc::new(AtomicUsize::new(0));
    let started = std::time::Instant::now();
    notify_ready();
    eprintln!(
        "railwatchd listening on {}{}",
        read_path.display(),
        if a.simulate { " (SIMULATED)" } else { "" }
    );
    loop {
        let mut timeout_ms = -1;
        if let Some(limit) = a.run_for {
            let limit = Duration::from_secs(limit);
            if started.elapsed() >= limit {
                break;
            }
            let remaining = limit.saturating_sub(started.elapsed());
            timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        }
        let mut fds = [
            libc::pollfd {
                fd: read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e).context("poll sockets");
        }
        if ready == 0 {
            continue;
        }
        if fds[2].revents != 0 {
            break;
        }
        for ((listener, admin, clients, limit), pollfd) in [
            (&read, false, &read_clients, MAX_READ_CLIENTS),
            (&control, true, &control_clients, MAX_CONTROL_CLIENTS),
        ]
        .into_iter()
        .zip(&fds)
        {
            if pollfd.revents & libc::POLLIN == 0 {
                continue;
            }
            // Recheck the shutdown socket even under continuous connection attempts.
            for _ in 0..limit {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if clients.load(Ordering::Relaxed) >= limit {
                            drop(stream);
                            continue;
                        }
                        if admin && a.control_group.is_none() {
                            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
                            let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
                            let ok = unsafe {
                                libc::getsockopt(
                                    stream.as_raw_fd(),
                                    libc::SOL_SOCKET,
                                    libc::SO_PEERCRED,
                                    &mut cred as *mut _ as *mut _,
                                    &mut n,
                                )
                            };
                            if ok != 0 || !(cred.uid == 0 || cred.uid == unsafe { libc::geteuid() })
                            {
                                continue;
                            }
                        }
                        clients.fetch_add(1, Ordering::Relaxed);
                        let count = clients.clone();
                        let service = service.clone();
                        std::thread::spawn(move || {
                            let _ = serve_client(stream, &service, admin);
                            count.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e).context("accept client"),
                }
            }
        }
    }
    STOP.store(true, Ordering::Relaxed);
    // A full queue already wakes the monitor. Unpark storage if it is retrying a write.
    let _ = service.commands.try_send(runtime::DeviceCommand::Shutdown);
    for worker in rt.workers {
        worker.thread().unpark();
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("worker panicked"))?;
    }
    fs::remove_file(read_path)?;
    fs::remove_file(control_path)?;
    Ok(())
}
