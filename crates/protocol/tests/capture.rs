use railwatch_protocol::{READ, decode_ts_safeguards, decode_ts_telemetry, response};
use serde::Deserialize;
use std::collections::BTreeMap;
#[derive(Deserialize)]
struct Fixture {
    reports: BTreeMap<String, Vec<u8>>,
}
#[test]
fn captured_linux_ai1600ts_report_decodes() {
    let f: Fixture =
        serde_json::from_str(include_str!("../../../fixtures/ai1600ts-linux.json")).unwrap();
    let t = decode_ts_telemetry(&f.reports["e0"]).unwrap();
    assert_eq!(t.power_uw, 180_000_000);
    assert_eq!(t.efficiency_millipercent, 81625);
    assert_eq!(t.temperature_mc, 57000);
    assert_eq!(t.fan_rpm, 0);
    assert_eq!(t.connector_currents_ma[0], [0; 6]);
    assert_eq!(t.connector_currents_ma[1], [375, 375, 375, 375, 375, 437]);
    let snapshots = decode_ts_safeguards(&f.reports["c1"]).unwrap();
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.iter().all(|s| s.status_raw == 0));
    assert_eq!(
        response(&f.reports["c0"], READ, 0xc0, 8).unwrap(),
        [1, 192, 224, 88, 224, 20, 20, 180]
    );
}

#[test]
fn binary_counter_low_byte_is_not_an_error_sentinel() {
    let mut report = [0u8; 64];
    report[0] = READ;
    report[1] = 0xd1;
    report[2..6].copy_from_slice(&11518u32.to_le_bytes());
    assert_eq!(report[2], 0xfe);
    assert_eq!(
        u32::from_le_bytes(
            response(&report, READ, 0xd1, 4)
                .unwrap()
                .try_into()
                .unwrap()
        ),
        11518
    );
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd1, None).unwrap(),
        11518
    );

    // 254 s has the same wire bytes as the busy sentinel; accept only when elapsed time matches.
    report[1] = 0xd0;
    report[2..6].copy_from_slice(&254u32.to_le_bytes());
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd0, None),
        Err(railwatch_protocol::Error::Busy)
    );
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd0, Some((10_000, 1))),
        Err(railwatch_protocol::Error::Busy)
    );
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd0, Some((253, 1))).unwrap(),
        254
    );
    // Repeated FE after a long gap or after already seeing 254 must not stick at 254.
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd0, Some((253, 5))),
        Err(railwatch_protocol::Error::Busy)
    );
    assert_eq!(
        railwatch_protocol::decode_counter(&report, 0xd0, Some((254, 1))),
        Err(railwatch_protocol::Error::Busy)
    );
}
