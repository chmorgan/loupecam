//! MU1803 regressions against captured vendor control sequences and timing tables.
//!
//! The mock deliberately uses literal request codes and its own decoder: the HS
//! request map scrambles reads and would silently hide the original incompatibility.

use loupecam_protocol::frame::SampleFormat;
use loupecam_protocol::isp::{ColorMatrix, ToneLut, WbGains};
use loupecam_protocol::model::{
    self, BayerPattern, CameraProfile, ColorFilter, Model, MU1803,
};
use loupecam_protocol::sensor::ar1820::Gain;
use loupecam_protocol::session::{PixelMode, Roi};
use loupecam_protocol::{Error, Result, Session, StreamConfig, Transport};
use std::io::Write;
use std::time::Duration;

struct Mock {
    key: u16,
    log: Vec<String>,
    raw_in: Vec<(u8, u16, u16, u16)>,
    delay_points: Vec<(usize, Duration)>,
    flash: Vec<u8>,
    sensor_reply: Vec<u8>,
    clock_reply: Vec<u8>,
    fpga_reply: Vec<u8>,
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
            log: Vec::new(),
            raw_in: Vec::new(),
            delay_points: Vec::new(),
            flash,
            sensor_reply: vec![0x00, 0x50, 0x08],
            clock_reply: vec![0x58, 0x40, 0x08],
            fpga_reply: vec![0x05, 0x02],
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
                vec![0x08]
            }
            (0x0a, 0, 0, 3) => self.sensor_reply.clone(),
            (0x0a, 0, 0x3064, 3) => self.clock_reply.clone(),
            (0x0c, 0, 0xfeff, 2) => self.fpga_reply.clone(),
            (0x0b | 0x0d, _, _, 1) => vec![0x08],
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

#[test]
fn usb3_mu1803_uses_its_native_protocol_and_verified_raw_layout() {
    let model = model::find(0x0547, 0x3018).unwrap();
    assert_eq!(model.name, "MU1803");
    assert_eq!(model.profile, CameraProfile::Mu1803);
    assert_eq!(model.max_bit_depth, 8);
    assert_eq!(
        model::find(0x0547, 0x1142).unwrap().profile,
        CameraProfile::Mu1803Hs
    );
    // Native sensor color bars and vendor RGB/RAW comparisons establish these
    // independently of the HS model's RGGB layout.
    assert_eq!(model.color, ColorFilter::Bayer(BayerPattern::Grbg));
    assert!(model.rows_bottom_up);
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
    for model in [&MU1803] {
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
fn all_captured_sizes_and_speeds_program_the_vendor_geometry() {
    for (model, name) in [
        (&MU1803, "mu1803_timing"),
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
    for (model, active) in [&MU1803]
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
    for model in [&MU1803] {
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
