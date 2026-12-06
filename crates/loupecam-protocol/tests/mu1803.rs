//! MU1803 regressions against captured vendor control sequences and timing tables.
//!
//! The mock deliberately uses literal request codes and its own decoder: the HS
//! request map scrambles reads and would silently hide the original incompatibility.

use loupecam_protocol::frame::SampleFormat;
use loupecam_protocol::isp::{ColorMatrix, ToneLut, WbGains};
use loupecam_protocol::model::{
    self, BayerPattern, CameraProfile, ColorFilter, Model, UsbMode, MU1803, MU1803_USB2,
};
use loupecam_protocol::sensor::ar1820::Gain;
use loupecam_protocol::session::{PixelMode, Roi};
use loupecam_protocol::{Error, Result, Session, StreamConfig, Transport};
use std::io::Write;
use std::time::Duration;

struct Mock {
    key: u16,
    seed_valid: bool,
    transfers_enabled: bool,
    log: Vec<String>,
    raw_in: Vec<(u8, u16, u16, u16)>,
    delay_points: Vec<(usize, Duration)>,
    flash: Vec<u8>,
    sensor_reply: Vec<u8>,
    clock_reply: Vec<u8>,
    fpga_reply: Vec<u8>,
    reject_sensor_writes: bool,
    fail_next_disable: bool,
}

impl Mock {
    fn new() -> Self {
        // Synthetic factory contents, unrelated to the captured camera's identity.
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz.write_all(b"synthetic MU1803 defect map").unwrap();
        let bz = bz.finish().unwrap();
        let mut flash = ((4 + 5 + bz.len()) as u32).to_le_bytes().to_vec();
        flash.extend_from_slice(&[0x32, 0xc7, 0x19, 0, 0]);
        flash.extend_from_slice(&bz);
        let mut serial = b"TP2401020000000000000000000TEST".to_vec();
        serial.resize(32, 0);
        flash.extend_from_slice(&serial);
        Self {
            key: 0,
            seed_valid: false,
            transfers_enabled: false,
            log: Vec::new(),
            raw_in: Vec::new(),
            delay_points: Vec::new(),
            flash,
            sensor_reply: vec![0x00, 0x50, 0x08],
            clock_reply: vec![0x58, 0x40, 0x08],
            fpga_reply: vec![0x05, 0x02],
            reject_sensor_writes: false,
            fail_next_disable: false,
        }
    }

    fn clear(&mut self) {
        self.log.clear();
        self.raw_in.clear();
        self.delay_points.clear();
    }
}

impl Transport for Mock {
    fn control_in(&mut self, req: u8, value: u16, index: u16, length: u16) -> Result<Vec<u8>> {
        self.raw_in.push((req, value, index, length));
        let (v, i) = if matches!(req, 0x0b | 0x0d) {
            (value ^ self.key, index ^ self.key)
        } else {
            (value, index)
        };
        self.log
            .push(format!("in  {req:02x} {v:04x} {i:04x} {length}"));
        Ok(match (req, v, i, length) {
            (0x16, _, 0, 2) => {
                self.key = value.rotate_right(4);
                self.seed_valid = true;
                vec![0x08]
            }
            (0x0a, 0, 0, 3) => self.sensor_reply.clone(),
            (0x0a, 0, 0x3064, 3) => self.clock_reply.clone(),
            (0x0c, 0, 0xfeff, 2) => self.fpga_reply.clone(),
            (0x0b, _, _, 1) => vec![if self.reject_sensor_writes || !self.seed_valid {
                0x09
            } else {
                0x08
            }],
            (0x0d, _, _, 1) => vec![if self.seed_valid { 0x08 } else { 0x09 }],
            (0x10, 0, 0, 1) => vec![0x33],
            (0x20, offset, 0, _) => {
                let off = usize::from(offset);
                self.flash[off..(off + usize::from(length)).min(self.flash.len())].to_vec()
            }
            (0x1e, 0, 0, 16) => b"3.5.5.20210708\0".to_vec(),
            (0x1f, 0, 0, 16) => b"3.0\0".to_vec(),
            (0x17, 0, 0, 2) => vec![0, 0],
            _ => panic!("unexpected MU1803 request: {}", self.log.last().unwrap()),
        })
    }

    fn control_out(&mut self, req: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        assert_eq!((req, index, data), (0x01, 0x000f, [].as_slice()));
        assert!(matches!(value, 0 | 3));
        self.log
            .push(format!("out {req:02x} {value:04x} {index:04x}"));
        if value == 0 {
            if self.fail_next_disable {
                self.fail_next_disable = false;
                return Err(Error::Transfer("injected first disable failure".into()));
            }
            self.seed_valid = false;
        }
        self.transfers_enabled = value != 0;
        Ok(())
    }

    fn delay(&mut self, duration: Duration) {
        self.delay_points.push((self.log.len(), duration));
    }
}

fn fixture(name: &str) -> Vec<String> {
    let path = format!("{}/tests/fixtures/{name}.txt", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn opened() -> Session<Mock> {
    opened_model(&MU1803)
}

fn opened_model(model: &'static Model) -> Session<Mock> {
    let (mut session, _) = Session::open(Mock::new(), model, 0x5ee0).unwrap();
    session.transport().clear();
    session
}

fn captured_config(size: usize, speed: u8) -> StreamConfig {
    let mut cfg = StreamConfig::new(size, PixelMode::Raw8);
    cfg.speed = speed;
    cfg.exposure_us = 20_000;
    cfg.gain = Gain::from_register(0x1609);
    cfg
}

fn assert_disabled(mock: &Mock) {
    assert!(!mock.transfers_enabled);
    assert!(!mock.seed_valid);
    assert_eq!(
        mock.log
            .iter()
            .filter(|line| *line == "out 01 0000 000f")
            .count(),
        2
    );
    assert!(
        !mock.log.iter().any(|line| line.starts_with("in  20")),
        "identity failure must precede flash reads"
    );
}

#[test]
fn usb2_and_usb3_mu1803_share_the_native_protocol_with_distinct_timing_modes() {
    let model = model::find(0x0547, 0x3018).unwrap();
    assert_eq!(model.name, "MU1803");
    assert_eq!(model.profile, CameraProfile::Mu1803);
    assert_eq!(model.usb_mode, UsbMode::SuperSpeed);
    assert_eq!(model.max_bit_depth, 8);
    assert_eq!(
        model::find(0x0547, 0x1142).unwrap().profile,
        CameraProfile::Mu1803Hs
    );
    let usb2 = model::find(0x0547, 0x4018).unwrap();
    assert_eq!(usb2.profile, CameraProfile::Mu1803);
    assert_eq!(usb2.usb_mode, UsbMode::HighSpeed);
    assert_eq!(usb2.max_bit_depth, 8);
    assert_eq!(usb2.resolutions, model.resolutions);
    assert_eq!(usb2, &MU1803_USB2);
    // Native sensor color bars and vendor RGB/RAW comparisons establish these
    // independently of the HS model's RGGB layout.
    assert_eq!(model.color, ColorFilter::Bayer(BayerPattern::Grbg));
    assert_eq!(usb2.color, model.color);
    assert!(model.rows_bottom_up && usb2.rows_bottom_up);
}

#[test]
fn open_uses_native_unscrambled_reads_and_validates_identity() {
    let (mut session, info) = Session::open(Mock::new(), &MU1803, 0x5ee0).unwrap();
    assert_eq!(info.sensor_id, 0x0050);
    assert_eq!(info.fpga_version, (5, 2));
    assert_eq!(info.firmware_version, "3.5.5.20210708");
    assert_eq!(info.serial, "TP2401020000000000000000000TEST");
    assert_eq!(info.production_date, Some((2024, 1, 2)));
    let mock = session.transport();
    assert!(mock.raw_in.contains(&(0x0a, 0, 0, 3)));
    assert!(mock.raw_in.contains(&(0x0c, 0, 0xfeff, 2)));
    assert!(!mock
        .raw_in
        .iter()
        .any(|&(req, _, _, _)| matches!(req, 0x0b | 0x0d)));
    assert_eq!(
        mock.delay_points.first().map(|&(_, duration)| duration),
        Some(Duration::from_millis(150))
    );
}

#[test]
fn nonzero_reseed_scrambles_only_native_writes() {
    let mut session = opened();
    session.reseed(0xee4e).unwrap();
    assert_eq!(session.read_sensor(0x3064).unwrap(), 0x5840);
    assert_eq!(session.read16((0, 0xfeff)).unwrap(), 0x0502);
    session.write_sensor(0x305e, 0x1609).unwrap();
    session.write_fpga(0x40, 1).unwrap();
    let raw = &session.transport().raw_in;
    assert!(raw.contains(&(0x0a, 0, 0, 3)));
    assert!(raw.contains(&(0x0a, 0, 0x3064, 3)));
    assert!(raw.contains(&(0x0c, 0, 0xfeff, 2)));
    // 0xee4e rotated right by four is 0xeee4, independently of the driver helper.
    assert!(raw.contains(&(0x0b, 0x1609 ^ 0xeee4, 0x305e ^ 0xeee4, 1)));
    assert!(raw.contains(&(0x0d, 1 ^ 0xeee4, 0x4000 ^ 0xeee4, 1)));
}

#[test]
fn startup_matches_both_vendor_sdks_at_1228x922_speed0() {
    let mut session = opened();
    let geom = session.start(&captured_config(2, 0)).unwrap();
    let want = fixture("mu1803_start_raw8_1228x922_speed0");
    assert_eq!(want.len(), 59);
    assert_eq!(session.transport().log, want);
    assert_eq!((geom.resolution.width, geom.resolution.height), (1228, 922));
    assert_eq!(geom.format, SampleFormat::U8);
    assert_eq!(geom.line_length_pck, 26_800);
    assert_eq!(geom.frame_length_lines, 1022);
    assert_eq!(geom.pixel_rate_hz, 534_000_000.0);
    assert_eq!(geom.exposure_lines(20_000), 399);
    assert!((geom.exposure_us - 399.0 * 26_800.0 / 534.0).abs() < 1e-6);
}

#[test]
fn startup_preserves_sensor_settling_delays_at_the_captured_transfer_boundaries() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        session.start(&captured_config(2, 0)).unwrap();
        let mock = session.transport();
        assert_eq!(
            mock.delay_points,
            [
                (12, Duration::from_millis(30)),
                (13, Duration::from_millis(30)),
                (48, Duration::from_millis(30)),
            ]
        );
        // Each delay follows the relevant sensor write, not merely any three
        // points in an otherwise matching transfer list.
        assert_eq!(mock.log[11], "in  0b 0000 0104 1");
        assert_eq!(mock.log[12], "in  0b 0000 0104 1");
        assert_eq!(mock.log[47], "in  0b 001e 301a 1");
    }
}

#[test]
fn usb2_startup_matches_the_working_amcam_sdk_capture() {
    let mut session = opened_model(&MU1803_USB2);
    let geom = session.start(&captured_config(2, 0)).unwrap();
    // Amcam SDK53 delivered five valid frames with this complete control sequence.
    let want = fixture("mu1803_usb2_start_raw8_1228x922_speed0");
    assert_eq!(want.len(), 59);
    assert_eq!(session.transport().log, want);
    assert_eq!((geom.resolution.width, geom.resolution.height), (1228, 922));
    assert_eq!(geom.format, SampleFormat::U8);
    assert_eq!(geom.pixel_rate_hz, 133_500_000.0);
    assert_eq!(geom.line_length_pck, 10_000);
    assert_eq!(geom.frame_length_lines, 1022);
    assert_eq!(geom.exposure_lines(20_000), 267);
    assert!((geom.exposure_us - 20_000.0).abs() < 1e-6);
}

#[test]
fn usb2_timing_matches_static_sdk_tables_for_both_sensor_clock_modes() {
    // Independently decoded SDK53 USB2 line-length table, with 20 ms exposure
    // rounded to sensor lines at 133.5 MHz / 66.75 MHz respectively. USB2 never
    // applies the line-length doubling used by the USB3 534 MHz clock branch.
    let timings = [
        (0, 0, 40_000, 3784, 67, 33),
        (0, 1, 30_000, 3784, 89, 45),
        (0, 2, 25_000, 3784, 107, 53),
        (0, 3, 20_000, 3784, 134, 67),
        (1, 0, 20_000, 1942, 134, 67),
        (1, 1, 18_000, 1942, 148, 74),
        (1, 2, 14_000, 1942, 191, 95),
        (1, 3, 10_000, 1942, 267, 134),
        (2, 0, 10_000, 1022, 267, 134),
        (2, 1, 8_000, 1022, 334, 167),
        (2, 2, 7_000, 1022, 381, 191),
        (2, 3, 5_650, 1022, 473, 236),
    ];
    for (size, speed, ll, fl, fast_lines, slow_lines) in timings {
        for (clock_byte, clock_hz, lines) in [
            (0x58, 133_500_000.0, fast_lines),
            (0x78, 66_750_000.0, slow_lines),
        ] {
            let mut mock = Mock::new();
            mock.clock_reply = vec![clock_byte, 0x40, 0x08];
            let (mut session, _) = Session::open(mock, &MU1803_USB2, 0x5ee0).unwrap();
            session.transport().clear();
            let geom = session.start(&captured_config(size, speed)).unwrap();
            assert_eq!(geom.pixel_rate_hz, clock_hz);
            assert_eq!(
                geom.line_length_pck, ll,
                "size {size}, speed {speed}, clock {clock_hz}"
            );
            assert_eq!(geom.frame_length_lines, fl);
            assert_eq!(geom.exposure_lines(20_000), lines);
            assert!(
                (geom.exposure_us - f64::from(lines) * f64::from(ll) / clock_hz * 1e6).abs() < 1e-6
            );
            let log = &session.transport().log;
            assert!(log.contains(&"in  0b 0018 0304 1".to_owned()));
            for (register, value, count) in [(0x0342, ll, 2), (0x0340, fl, 3), (0x3012, lines, 3)] {
                let writes: Vec<_> = log
                    .iter()
                    .filter(|line| {
                        line.starts_with("in  0b ") && line.ends_with(&format!(" {register:04x} 1"))
                    })
                    .collect();
                assert_eq!(writes.len(), count);
                assert!(writes
                    .iter()
                    .all(|line| **line == format!("in  0b {value:04x} {register:04x} 1")));
            }
        }
    }
}

#[test]
fn usb2_speed_and_exposure_updates_keep_the_usb2_clock_and_line_lengths() {
    let mut session = opened_model(&MU1803_USB2);
    session.start(&captured_config(2, 0)).unwrap();
    session.transport().clear();
    let geom = session.set_speed(3).unwrap();
    assert_eq!(geom.pixel_rate_hz, 133_500_000.0);
    assert_eq!(geom.line_length_pck, 5650);
    assert_eq!(geom.exposure_lines(20_000), 473);
    assert_eq!(
        session.transport().log,
        [
            "in  0b 0100 0104 1",
            "in  0b 1612 0342 1",
            "in  0b 0000 0104 1",
            "in  0b 03fe 0340 1",
            "in  0b 01d9 3012 1",
        ]
    );
    session.transport().clear();
    let us = session.set_exposure(5_000).unwrap();
    assert_eq!(
        session.transport().log,
        ["in  0b 03fe 0340 1", "in  0b 0076 3012 1"]
    );
    assert!((us - 118.0 * 5650.0 / 133.5).abs() < 1e-6);
}

#[test]
fn all_captured_sizes_and_speeds_program_the_vendor_geometry() {
    for (model, name) in [
        (&MU1803, "mu1803_timing"),
        (&MU1803_USB2, "mu1803_usb2_timing"),
    ] {
        let rows = fixture(name);
        assert_eq!(rows.len(), 12);
        for row in rows {
            let fields: Vec<u32> = row
                .split_whitespace()
                .map(|value| value.parse().unwrap())
                .collect();
            let [size, speed, width, height, fpga_width, fpga_height, sensor_width, sensor_height, ll, fl, lines, read_mode, a6, a8] =
                fields.as_slice()
            else {
                panic!("unexpected timing fixture: {row}")
            };
            let mut session = opened_model(model);
            let geom = session
                .start(&captured_config(*size as usize, *speed as u8))
                .unwrap();
            assert_eq!(
                (geom.resolution.width, geom.resolution.height),
                (*width, *height),
                "{row}"
            );
            assert_eq!(u32::from(geom.line_length_pck), *ll, "{row}");
            assert_eq!(u32::from(geom.frame_length_lines), *fl, "{row}");
            assert_eq!(u32::from(geom.exposure_lines(20_000)), *lines, "{row}");
            let log = &session.transport().log;
            for (req, register, value) in [
                (0x0d, 0xa200, fpga_width),
                (0x0d, 0xa400, fpga_height),
                (0x0d, 0xa600, a6),
                (0x0d, 0xa800, a8),
                (0x0b, 0x034c, sensor_width),
                (0x0b, 0x034e, sensor_height),
                (0x0b, 0x0342, ll),
                (0x0b, 0x0340, fl),
                (0x0b, 0x3012, lines),
                (0x0b, 0x3040, read_mode),
            ] {
                let writes: Vec<_> = log
                    .iter()
                    .filter(|line| {
                        line.starts_with(&format!("in  {req:02x} "))
                            && line.ends_with(&format!(" {register:04x} 1"))
                    })
                    .collect();
                assert!(!writes.is_empty(), "missing register {register:04x}: {row}");
                assert!(
                writes
                    .iter()
                    .all(|line| **line == format!("in  {req:02x} {value:04x} {register:04x} 1")),
                "wrong register {register:04x}: {row}"
            );
            }
        }
    }
}

#[test]
fn changing_speed_preserves_exposure_using_the_mu1803_clock() {
    let mut session = opened();
    session.start(&captured_config(2, 0)).unwrap();
    session.transport().clear();
    let geom = session.set_speed(3).unwrap();
    assert_eq!(geom.line_length_pck, 16_000);
    assert_eq!(geom.exposure_lines(20_000), 668);
    assert_eq!(
        session.transport().log,
        [
            "in  0b 0100 0104 1",
            "in  0b 3e80 0342 1",
            "in  0b 0000 0104 1",
            "in  0b 03fe 0340 1",
            "in  0b 029c 3012 1",
        ]
    );
    assert!((geom.exposure_us - 668.0 * 16_000.0 / 534.0).abs() < 1e-6);
    session.transport().clear();
    let us = session.set_exposure(5_000).unwrap();
    assert_eq!(
        session.transport().log,
        ["in  0b 03fe 0340 1", "in  0b 00a7 3012 1"]
    );
    assert!((us - geom.lines_to_us(167)).abs() < 1e-6);
}

#[test]
fn alternate_sensor_clock_bit_scales_line_length_and_pixel_rate_together() {
    let mut mock = Mock::new();
    mock.clock_reply = vec![0x78, 0x40, 0x08];
    let (mut session, _) = Session::open(mock, &MU1803, 0x5ee0).unwrap();
    let geom = session.start(&captured_config(2, 0)).unwrap();
    assert_eq!(geom.pixel_rate_hz, 267_000_000.0);
    assert_eq!(geom.line_length_pck, 13_400);
    assert_eq!(geom.exposure_lines(20_000), 399);
    assert!((geom.max_fps(399) - 534_000_000.0 / (26_800.0 * 1022.0)).abs() < 1e-6);
}

#[test]
fn wrong_sensor_id_short_reads_and_missing_ack_disable_transfers() {
    for reply in [vec![0, 0x51, 8], vec![0, 0x50], vec![0, 0x50, 9]] {
        let mut mock = Mock::new();
        mock.sensor_reply = reply;
        let result = Session::open(&mut mock, &MU1803, 0x5ee0);
        assert!(matches!(
            result,
            Err(Error::UnexpectedResponse { request: 0x0a, .. })
        ));
        assert_disabled(&mock);
    }
}

#[test]
fn unsupported_fpga_generations_disable_transfers_before_reading_factory_data() {
    for version in [0x0500_u16, 0x1000] {
        let mut mock = Mock::new();
        mock.fpga_reply = version.to_be_bytes().to_vec();
        let result = Session::open(&mut mock, &MU1803, 0x5ee0);
        assert!(matches!(result, Err(Error::Unsupported(_))));
        assert_disabled(&mock);
    }
}

#[test]
fn stopping_an_active_stream_disables_transfers_even_when_the_sensor_write_fails() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        session.start(&captured_config(2, 0)).unwrap();
        session.transport().clear();
        session.transport().reject_sensor_writes = true;
        assert!(matches!(
            session.stop(),
            Err(Error::UnexpectedResponse { request: 0x0b, .. })
        ));
        assert_disabled(session.transport());
        assert_eq!(
            session.transport().log,
            [
                "in  0b 0000 0100 1",
                "out 01 0000 000f",
                "out 01 0000 000f",
                "in  17 0000 0000 2",
            ]
        );
        assert!(session.config().is_none());
        assert!(session.geometry().is_none());
    }
}

#[test]
fn stopping_an_active_stream_attempts_both_disables_and_status_after_first_disable_fails() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        session.start(&captured_config(2, 0)).unwrap();
        session.transport().clear();
        session.transport().fail_next_disable = true;
        assert!(matches!(
            session.stop(),
            Err(Error::Transfer(detail)) if detail == "injected first disable failure"
        ));
        assert_disabled(session.transport());
        assert_eq!(
            session.transport().log,
            [
                "in  0b 0000 0100 1",
                "out 01 0000 000f",
                "out 01 0000 000f",
                "in  17 0000 0000 2",
            ]
        );
        assert!(session.config().is_none());
        assert!(session.geometry().is_none());
    }
}

#[test]
fn failed_reseed_disables_transfers_and_allows_a_fresh_seed_to_recover() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        session.transport().sensor_reply = vec![0, 0x50, 9];
        assert!(matches!(
            session.reseed(0xee4e),
            Err(Error::UnexpectedResponse { request: 0x0a, .. })
        ));
        assert_disabled(session.transport());
        session.transport().sensor_reply = vec![0, 0x50, 8];
        session.transport().clear();
        session.reseed(0xabcd).unwrap();
        let cfg = captured_config(2, 0);
        let geom = session.start(&cfg).unwrap();
        assert_eq!(session.transport().log[0], "in  16 abcd 0000 2");
        assert!(session.transport().transfers_enabled);
        assert!(session.transport().seed_valid);
        assert_eq!(session.config(), Some(&cfg));
        assert_eq!(session.geometry(), Some(geom));
    }
}

#[test]
fn startup_failure_requires_a_fresh_seed_before_a_successful_retry() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        let cfg = captured_config(2, 0);
        session.transport().reject_sensor_writes = true;
        assert!(matches!(
            session.start(&cfg),
            Err(Error::UnexpectedResponse { request: 0x0b, .. })
        ));
        assert_disabled(session.transport());
        assert_eq!(
            session.transport().log.last().unwrap(),
            "in  17 0000 0000 2"
        );
        assert!(session.config().is_none());
        assert!(session.geometry().is_none());

        // Successful cleanup invalidates the old scrambling session. Clearing
        // the injected failure alone must not make a second start succeed.
        session.transport().reject_sensor_writes = false;
        session.transport().clear();
        assert!(matches!(
            session.start(&cfg),
            Err(Error::UnexpectedResponse { request: 0x0d, .. })
        ));
        assert_disabled(session.transport());
        assert!(session.config().is_none());
        assert!(session.geometry().is_none());

        session.transport().clear();
        session.reseed(0xee4e).unwrap();
        let geom = session.start(&cfg).unwrap();
        assert_eq!(session.transport().log[0], "in  16 ee4e 0000 2");
        assert!(session.transport().transfers_enabled);
        assert!(session.transport().seed_valid);
        assert_eq!(session.config(), Some(&cfg));
        assert_eq!(session.geometry(), Some(geom));
    }
}

#[test]
fn unsupported_configurations_are_rejected_before_any_io_even_while_streaming() {
    let valid = captured_config(2, 0);
    let mut invalid = vec![
        StreamConfig::new(2, PixelMode::Raw12),
        StreamConfig::new(2, PixelMode::Processed8),
    ];
    let mut roi = valid.clone();
    roi.roi = Some(Roi {
        x: 0,
        y: 0,
        width: 640,
        height: 480,
    });
    invalid.push(roi);
    let mut pattern = valid.clone();
    pattern.test_pattern = 2;
    invalid.push(pattern);
    for (model, active) in [&MU1803, &MU1803_USB2]
        .into_iter()
        .flat_map(|model| [false, true].map(|active| (model, active)))
    {
        let mut session = opened_model(model);
        if active {
            session.start(&valid).unwrap();
        }
        session.transport().clear();
        for cfg in &invalid {
            assert!(matches!(session.start(cfg), Err(Error::Unsupported(_))));
            assert!(session.transport().log.is_empty());
            assert_eq!(session.config(), active.then_some(&valid));
        }
    }
}

#[test]
fn unsupported_hardware_isp_and_roi_controls_leave_the_active_stream_untouched() {
    for model in [&MU1803, &MU1803_USB2] {
        let mut session = opened_model(model);
        let cfg = captured_config(2, 0);
        session.start(&cfg).unwrap();
        session.transport().clear();
        assert!(matches!(
            session.set_isp(&cfg.isp),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            session.set_wb(WbGains::UNITY),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            session.set_ccm(ColorMatrix::IDENTITY),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            session.set_lut(&ToneLut::identity()),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            session.set_test_pattern(2),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            session.set_roi(Some(Roi {
                x: 0,
                y: 0,
                width: 640,
                height: 480
            })),
            Err(Error::Unsupported(_))
        ));
        assert!(session.transport().log.is_empty());
        assert_eq!(session.config(), Some(&cfg));
    }
}
