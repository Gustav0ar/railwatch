# Validation record

Date: 2026-09-13. Host: CachyOS Linux, MPG Ai1600TS, firmware revision `10`. Live captures and the database stay in ignored `.runtime` files; committed evidence omits the serial number.

## Automated checks

After separating the hardware and service crates, all 27 workspace and native GUI tests passed, together with Clippy, formatting and the Noctalia linter. Captured Linux frames run directly against `railwatch-protocol`. An exhaustive numeric test checks all 65,536 wire encodings at the largest supported scale. The protocol library builds with `no_std` and no default features. Dependency checks require no runtime dependencies for that crate and reject daemon, hardware or SQLite dependencies in the production GUI and socket client.

The migration test also checks device IDs nested in incident trigger readings, retained evidence, acknowledgement timestamps, energy and pricing after two executions of the migration transaction. These checks use isolated data. System installation requires local administrator authentication; machine-specific migration evidence is retained locally.

`scripts/check.sh` runs the core Rust tests, Clippy with warnings denied, formatting, native GUI build/tests, Rust transport tests, Noctalia entry behavior tests in an embedded Luau VM and the installed Noctalia offline linter.

Coverage includes:

- Sanitized actual Linux frame decoding and report length/echo validation.
- Runtime counters with low byte `0xFE`, including the live values that exposed the original sentinel bug.
- Integer price precision, delayed tariff entry, daily rate changes, duplicate-date rejection, atomic price edits/removals, stale-edit protection and a persistent global currency, all calendar periods, DST's repeated hour, raw-sample pruning, process restart and incomplete pricing.
- Immediate hardware alarms, delayed software imbalance, no-load behavior and stale readings that cannot clear hardware incidents.
- Actual daemon and CLI subprocesses over Unix sockets, watch streaming, acknowledgement persistence, active-incident identity across restart, policy revision conflicts, read-socket mutation rejection and explicit disconnect state.
- A real SQLite write lock held until the bounded queue overflowed. Telemetry, software/hardware alerts and read-only history queries continued; recording and incident evidence recovered after the lock was released.
- Calendar boundaries across 23-hour and 25-hour days, midnight clock changes and a skipped date. Clients use the system time zone unless explicitly overridden.
- A blocked GUI consumer cannot accumulate more than eight pending updates. Closing the receiver releases its worker; a full action queue displays an error. Hung notification/audio processes have a five-second deadline and are terminated and reaped.
- Native software-rendered navigation clicks and form callbacks for energy queries, dated prices and acknowledgement. Rendered stale/storage-error states retain the last reading and show the problem.
- Noctalia panel, widget and service behavior with real entry scripts in the Luau VM and a documented-host API test double. The persistent Rust plugin stream is exercised against the simulator daemon.

## Live hardware run

The first four-minute capture retained 241 samples and all energy coverage. Two runtime groups were incorrectly rejected because their ordinary binary counter values had low byte `FE`. Power and energy remained available. The decoder now distinguishes that byte from an otherwise empty error-pattern reply.

The repeat capture ran for 270 seconds:

| Observation | Result |
| --- | --- |
| Samples retained | 270 |
| Time between first and last samples | 268,961 ms |
| Missing reading groups | 0 |
| Previously problematic counter values | Both decoded successfully |
| DC output range | 126–352 W |
| Temperature range | 48–50 °C |
| Fan range | 396–420 RPM |
| DC energy | 0.013207576 kWh |
| Estimated wall energy | 0.016096337 kWh |
| Valid energy coverage | 268,961 ms |
| SQLite integrity check | `ok` |

See [machine-readable evidence](live-validation.json). The existing live database was subsequently reused for client preview, with a new integration session; the recorded values above describe only the completed repeat run.

A subsequent optimized-build hardware run retained 66 readings across 64,946 ms, with zero missing reading groups, output of 218–382 W, and SQLite integrity `ok`. See [release-build hardware evidence](release-live-validation.json).

The CLI, Noctalia's persistent transport and native GUI renderer read the same daemon. Multiple clients did not open HID. Firmware changed fan speed while raw mode remained 1 and requested duty remained zero. No PSU control or nonvolatile write was sent.

## Desktop and packaging

The optimized Rust `plugin-stream` process was profiled against a simulator with active incidents: 20 seconds of warm-up, 300 seconds of measurement, and a separate 20-second stalled-reader check. It used 5,840–5,888 KiB RSS and 0.070% of one CPU core. The simulator daemon used 8,544–9,412 KiB RSS and 0.140% of one core. Open descriptors stayed at four for the stream and twelve for the daemon. A stalled reader used 5,764 KiB, and closing the pipe ended the stream within five seconds. A separate integration test restarted the daemon and verified that the same stream process reconnected. See [resource measurements](performance.json).

These observations do not prove zero leaks over indefinite operation. The checks enforce explicit memory-growth, descriptor and CPU budgets. Run `cargo test --release --test performance -- --ignored --nocapture` for the endurance check; `RAILWATCH_SOAK_SECONDS` can extend its measured window up to 86,400 seconds. Application transport and tests use Rust; Noctalia entries and their host fixture use Luau. No Python runtime is required.

A labeled desktop notification and one-second warning tone were sent through `notify-send` and `pw-play`. Both processes completed successfully. This proves delivery to the notification/audio stack, not independently measured speaker audibility. The check used an isolated user-state directory and did not install a notifier service.

Systemd's offline verifier accepted copies of the service definitions with executable paths pointing to the development binaries. Installed service validation followed on the daily-driver system, as recorded below.

The Arch package was built locally with `makepkg`, including its daemon/CLI integration and native GUI checks. The recipe includes all three binaries and the Noctalia source. CachyOS's default GCC LTO produced incompatible bundled SQLite objects on the first build. The package-specific `!lto` setting fixed the link. A source archive SHA-256 was verified before the successful build.

Earlier GUI builds embedded the local build directory in Rust diagnostics. Starting with `0.1.0-6`, the Arch recipe maps project, Cargo and Rust source paths to stable locations under `/usr/src`. This change does not establish byte-for-byte reproducibility.

## Installed system

With explicit user approval, the pre-rename development package was installed through pacman on 2026-09-13. The package SHA-256 was `8fb0d1a8179dc2fcdd41bd218d7ca4955f292eea612153843f3deb0397632e88`.

Both `railwatchd.service` and the user service `railwatch-notify.service` are enabled and active. The installed CLI confirmed fresh Ai1600TS telemetry, advancing database commits, zero dropped samples, and no device or storage error. Read-only cooling and safeguard diagnostics succeeded through the control socket. An hourly query returned 0.013984088333333335 kWh output and 0.016947159670555555 kWh estimated input across 263,958 ms of observed coverage. No tariff is configured; cost correctly remained null. The installed notification test and audio player completed successfully.

The live Noctalia configuration now enables `gustav0ar/railwatch` from `/usr/share/railwatch/noctalia`, with its summary widget after WireView. Configuration validation succeeded with four existing unrelated warnings. Opening the dashboard created Noctalia's attached panel on DP-1. A private backup of the previous settings remains in ignored `.runtime`.

An old development ACL initially left the HID owning group without access despite the udev mode. Restoring the group's read/write ACL allowed the daemon to reconnect automatically. The obsolete direct-user HID grant was removed. Gustavo now belongs to the reader and control groups. Temporary socket ACLs bridged the original desktop session until the next login.

After a user-initiated reboot and move to another motherboard USB header, the daemon discovered the PSU at `/dev/hidraw15` without configuration changes. Both enabled services started successfully with zero restarts. Reader and control sockets had ordinary group permissions with no temporary user ACL, and both telemetry and read-only diagnostics succeeded. Sequence 192 was fresh at 250 ms, with no missing groups, device errors, storage errors, dropped samples or active incidents. Recorded history remained available and continued accumulating across the new session. The Noctalia plugin stayed enabled, its dashboard opened on DP-2, and the installed native GUI opened an `Railwatch` window successfully. No firmware settings were changed.

## Rendered native UI

These Railwatch images come from the actual Slint components connected to an isolated simulator, including simulated alerts:

![Native overview](screenshots/overview.png)

![Native energy query](screenshots/energy.png)

The selected design is A, connector focus. Both clients also ran together in the installed Noctalia v5.1.0 on a private headless Umbriel display. The test used separate XDG/configuration directories, a private D-Bus session, a simulator database and software rendering. The daily-driver shell configuration was not modified.

Actual pointer input opened the plugin's full-view button, which launched the release Rust GUI. Native navigation, scrolling, dated-price submission and acknowledgement were exercised. CLI queries confirmed the saved BRL 1.00/kWh rate and incident acknowledgement in the daemon database. Stopping the simulator froze values with an explicit stale state in both clients; restarting it restored monitoring and retained the acknowledgement.

![Noctalia on the private display](screenshots/noctalia.png)

## Remaining qualification

No dangerous cable faults were induced. Hardware alarm cases use deterministic simulated/captured protocol states. Physical cable orientation, threshold calibration under sustained workloads, suspend/resume, USB detach/reconnect, daemon-crash firmware cooling behavior, physical power cycles and models other than this Ai1600TS remain unverified.

Physical protection-fault testing, power-cycle persistence verification and the kernel driver remain staged work, as described in the plan. Release publishing and kernel submission have not occurred. This is an installed and tested monitoring implementation; the complete upstream roadmap is not finished.

## Cooling layout A development validation

The native Cooling page now includes fan mode, duty slider and numeric input, zero-fan state, inline review, revert, and readback status. Software-rendered checks covered 1220×850, 900×850 and 2440×1700 at 2× scale, including the expanded review. An isolated simulated daemon accepted a 55% custom-duty request with zero-fan disabled; the rebuilt native GUI read and rendered the resulting settings and telemetry.

Focused transport tests cover the unqualified-profile gate, invalid duty, changed expected settings, preservation of unrelated bytes, failed writes without retry, mismatched readback, and return to firmware control. API tests cover reader-socket rejection, wrong device/session, stale edits, observed telemetry, and restart invalidation. GUI tests cover draft preservation, review/apply, duplicate-click blocking, revert, reconnect invalidation and read-only configuration. Workspace and GUI tests, builds, and Clippy checks passed. These checks used simulation and temporary databases; no installed service, live history or physical PSU setting was changed. This initial validation covered the gated build. The subsequent control fix is documented in `psu-controls.md`.

## Installed TS control fix

The unconditional physical-device gate was reproduced through `CoolingConfiguration`, which returned `writable: false`. After verifying MSI's current DLL definitions and installing the fix, the same Ai1600TS returned `writable: true`, firmware mode 1, zero-fan enabled, and decoded safeguard limits of 12 A and 5.5 A. The rebuilt GUI rendered enabled mode/zero-fan controls and available safeguard, buzzer and save actions. Requested duty remains disabled while firmware mode is selected and becomes editable in Customized duty mode.

Workspace tests, GUI tests, Clippy, release builds and 900/1220 logical-pixel rendering with 2× scaling passed. Isolated API tests exercised all actions, current bounds, stale writes and restart rejection; transport tests checked fractional-limit preservation and readback failures. Installed binary hashes matched the release builds, the daemon remained active with advancing fresh telemetry, and the updated GUI reopened on Cooling. Prices, global currency and retained energy were verified against `/var/backups/railwatch/controls-20260914-140806`.

A proposed temporary 50% physical fan test was rejected by automatic approval review because explicit authorization for the hardware mutation was required. It did not execute. No physical fan, safeguard, buzzer or persistence write was performed during this installation. Physical write behavior and power-cycle persistence remain untested; command definitions, simulated execution and live configuration reads are verified.

## Buzzer response and failure recovery

The user reported an `FE` buzzer response followed by every control becoming disabled. A GUI regression test reproduced that lockout and passed after adding a read-only configuration refresh following command failures. The refresh cancels confirmation and keeps controls available only when settings can be read successfully. Fan drafts survive refresh on the same attachment; failed reads still require a fresh read before editing.

Static inspection of MSI's `Set` receive loop showed that it waits beyond `FE` for a final acknowledgment. A Unix datagram test now exercises the actual `HidDevice::exchange` method with `FE` followed by acknowledgment, and with `FE` alone until the deadline. Both verify exactly one outgoing request. Negative replies and lost replies produce distinct errors; client errors no longer include JSON quoting and the Varlink namespace. Workspace tests, five GUI tests, release builds and Clippy passed. No live PSU writes were used to validate this fix; actual buzzer acceptance remains unconfirmed.


## Safeguard draft and save correction

A native GUI regression reproduced Save accepting an unapplied 13 A protection draft while sending the original 12 A settings. Save now blocks pending protection drafts as well as fan drafts. Read-only refresh, failed commands and unrelated successful actions preserve the draft on the same attachment. Protection apply readback clears its draft, revert restores the latest read values, and reconnect replaces the old form.

Six GUI tests passed, including review of 13 A followed by Save carrying the updated expected bytes. The hardware test verifies the vendor encoding `[1, 208, 224, 88, 224, 20, 20, 180]`, retaining 5.5 A and all timers. The isolated daemon API test confirms 13 A readback, range checks, stale-write rejection and Save using the applied state. No physical protection or persistence writes were performed. The reported physical Save rejection is separate from this reproduced GUI defect and remains unverified.


## Protection value validation and timer units

A GUI test reproduced invalid 9 A current input reaching confirmation. Shared protection validation now checks current ranges, timer ranges and representability before GUI review and before hardware writes. Seven GUI tests passed. Hardware tests reject both sides of every protection bound without writing, accept every endpoint and an exact fractional current, and retain existing readback checks. Isolated API checks reject invalid ranges, fractional/negative timer values and invalid boolean types, then confirm the device configuration was unchanged.

Timer labels now show seconds in the form, confirmation and diagnostics. The model-specific 20-second trigger behavior and three-minute warning duration are documented with sources and the mapping inference in `psu-controls.md`. No physical faults or PSU writes were used for these checks.
