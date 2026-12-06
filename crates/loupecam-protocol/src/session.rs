//! A control session with one camera: open, configure, start and stop streaming.
//!
//! The sequences here reproduce what the vendor SDK sends, built from named
//! parameters instead of replayed byte blobs. The vendor SDK's 16-byte
//! challenge-response at open is omitted: the camera does not require it (the SDK
//! appears to use it to check the camera is genuine).

use crate::flash::FactoryData;
use crate::frame::SampleFormat;
use crate::isp::{fpga, ColorMatrix, StatsWindow, ToneLut, WbGains};
use crate::model::{CameraProfile, Model, Resolution, UsbMode};
use crate::request::{self as rq, ACK};
use crate::sensor::ar1820::{self, reg, Gain, SizeMode};
use crate::{Error, Result, Transport};

/// Identity and version information read at open.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub model: &'static Model,
    pub serial: String,
    pub firmware_version: String,
    pub hardware_version: String,
    /// FPGA version as (major, minor).
    pub fpga_version: (u8, u8),
    pub sensor_id: u16,
    pub production_date: Option<(u16, u8, u8)>,
    pub factory: FactoryData,
}

/// Pixel delivery mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelMode {
    /// Raw sensor data, 8 bits per sample.
    Raw8,
    /// Raw sensor data, 12 significant bits in 16-bit samples.
    Raw12,
    /// FPGA ISP enabled (white balance, colour matrix, tone LUT), 8 bits per sample,
    /// still mosaic-domain: the host demosaics.
    Processed8,
}

impl PixelMode {
    pub const ALL: [PixelMode; 3] = [PixelMode::Raw8, PixelMode::Raw12, PixelMode::Processed8];

    /// Lower-case name, as accepted by [`str::parse`].
    pub fn name(self) -> &'static str {
        match self {
            PixelMode::Raw8 => "raw8",
            PixelMode::Raw12 => "raw12",
            PixelMode::Processed8 => "processed8",
        }
    }

    pub fn sample_format(self) -> SampleFormat {
        match self {
            PixelMode::Raw8 | PixelMode::Processed8 => SampleFormat::U8,
            PixelMode::Raw12 => SampleFormat::U16 { bits: 12 },
        }
    }
    fn sixteen_bit(self) -> bool {
        matches!(self, PixelMode::Raw12)
    }
}

impl std::str::FromStr for PixelMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        PixelMode::ALL
            .into_iter()
            .find(|m| m.name().eq_ignore_ascii_case(s))
            .ok_or_else(|| Error::OutOfRange(format!("pixel mode {s:?} (expected raw8, raw12 or processed8)")))
    }
}

/// Region of interest, in output-image pixels of the selected size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roi {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Hardware ISP parameters (used in [`PixelMode::Processed8`]).
#[derive(Debug, Clone, PartialEq)]
pub struct IspConfig {
    pub wb: WbGains,
    pub ccm: ColorMatrix,
    pub lut: ToneLut,
}

/// Everything needed to start a stream.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamConfig {
    /// Index into [`Model::resolutions`].
    pub size_index: usize,
    pub pixel_mode: PixelMode,
    pub exposure_us: u32,
    pub gain: Gain,
    /// 0 (slowest readout) ..= 3 (fastest).
    pub speed: u8,
    /// Sum neighbouring pixels instead of skipping when subsampling.
    pub binning: bool,
    pub roi: Option<Roi>,
    pub isp: IspConfig,
    pub test_pattern: u8,
}

impl StreamConfig {
    pub fn new(size_index: usize, pixel_mode: PixelMode) -> Self {
        StreamConfig {
            size_index,
            pixel_mode,
            exposure_us: 20_000,
            gain: Gain::UNITY,
            speed: 3,
            binning: false,
            roi: None,
            isp: IspConfig {
                wb: WbGains::UNITY,
                ccm: ColorMatrix::IDENTITY,
                lut: ToneLut::identity(),
            },
            test_pattern: 0,
        }
    }
}

/// Geometry and timing of a running stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamGeometry {
    pub resolution: Resolution,
    pub format: SampleFormat,
    pub line_length_pck: u16,
    pub frame_length_lines: u16,
    /// Effective pixel rate selected by the camera's board and clock mode.
    pub pixel_rate_hz: f64,
    /// Exposure actually programmed, in µs.
    pub exposure_us: f64,
}

impl StreamGeometry {
    pub fn exposure_lines(&self, exposure_us: u32) -> u16 {
        exposure_lines(exposure_us, self.line_length_pck, self.pixel_rate_hz)
    }

    pub fn lines_to_us(&self, lines: u16) -> f64 {
        lines_to_us(lines, self.line_length_pck, self.pixel_rate_hz)
    }

    /// Upper bound on frame rate from sensor timing.
    pub fn max_fps(&self, exposure_lines: u16) -> f64 {
        let lines = u32::from(self.frame_length_lines).max(u32::from(exposure_lines) + 1) as f64;
        self.pixel_rate_hz / (lines * f64::from(self.line_length_pck))
    }

    /// Time to allow for a frame, including startup's discarded partial frames.
    /// Use the programmed exposure, which may have been clamped to the sensor's
    /// integration limit, rather than the exposure originally requested.
    pub fn frame_timeout(&self) -> std::time::Duration {
        let line_seconds = f64::from(self.line_length_pck) / self.pixel_rate_hz;
        let frame_seconds = (f64::from(self.frame_length_lines) * line_seconds)
            .max(self.exposure_us / 1e6 + line_seconds);
        std::time::Duration::from_secs_f64((3.0 * frame_seconds + 2.0).max(5.0))
    }
}

/// Time the sensor needs after [`rq::TRANSFER`] enable before it answers on I²C.
/// Without it, sensor reads/writes answer `09` instead of the `08` ack. The vendor SDK
/// waits ~138 ms.
const SENSOR_POWER_UP: std::time::Duration = std::time::Duration::from_millis(150);

/// Lines the sensor needs beyond the output height (blanking).
const FRAME_BLANKING_LINES: u16 = 92;
/// Exposure programmed before streaming starts; the real one follows.
const STARTUP_EXPOSURE_US: u32 = 1000;

pub struct Session<T: Transport> {
    t: T,
    key: u16,
    model: &'static Model,
    pixel_rate_hz: f64,
    streaming: Option<Active>,
}

#[derive(Debug, Clone)]
struct Active {
    cfg: StreamConfig,
    geom: StreamGeometry,
}

impl<T: Transport> Session<T> {
    /// Open a session: seed the scrambler, enable transfers, and read the camera's
    /// identity. `seed` should be random; any value works.
    pub fn open(mut t: T, model: &'static Model, seed: u16) -> Result<(Self, DeviceInfo)> {
        let r = t.control_in(rq::SEED, seed, 0, 2)?;
        expect_ack(rq::SEED, &r)?;
        let mut s = Session { t, key: rq::session_key(seed), model, pixel_rate_hz: ar1820::PIXEL_RATE_HZ, streaming: None };
        let opened = (|| {
            s.transfer_enable(true)?;
            s.t.delay(SENSOR_POWER_UP);
            let sensor_id = s.check_sensor_id()?;
            let _status = s.t.control_in(rq::STATUS, 0, 0, 1)?;
            // Validate the MU1803 frame-trailer generation before using it.
            let mu_fpga = if model.profile == CameraProfile::Mu1803 {
                Some(s.check_mu1803_fpga()?)
            } else {
                None
            };
            let factory = FactoryData::parse(&s.read_flash()?)?;
            let firmware_version = s.read_string(rq::FW_VERSION)?;
            let hardware_version = s.read_string(rq::HW_VERSION)?;
            let fpga = match mu_fpga {
                Some(fpga) => fpga,
                None => s.read16(rq::READ_FPGA_VERSION)?,
            };
            if model.profile == CameraProfile::Mu1803Hs {
                s.write_sensor(reg::UNKNOWN_30B4, 0x0011)?;
                let _ = s.t.control_in(rq::READ3, 0, 0x30b2, 3)?;
            }
            Ok(DeviceInfo {
                model,
                serial: factory.serial.clone(),
                firmware_version,
                hardware_version,
                fpga_version: ((fpga >> 8) as u8, fpga as u8),
                sensor_id,
                production_date: factory.production_date(),
                factory,
            })
        })();
        match opened {
            Ok(info) => Ok((s, info)),
            Err(error) => {
                let _ = s.disable_transfers();
                Err(error)
            }
        }
    }

    /// Start a new scrambling session on an already-open camera. Required before
    /// starting again after [`stop`](Self::stop): until re-seeded, the camera rejects
    /// register writes (it answers `09` instead of the `08` ack). The vendor SDK does the
    /// same on every restart.
    pub fn reseed(&mut self, seed: u16) -> Result<()> {
        let r = self.t.control_in(rq::SEED, seed, 0, 2)?;
        expect_ack(rq::SEED, &r)?;
        self.key = rq::session_key(seed);
        let result = (|| {
            self.transfer_enable(true)?;
            self.t.delay(SENSOR_POWER_UP);
            self.check_sensor_id()?;
            let _status = self.t.control_in(rq::STATUS, 0, 0, 1)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.disable_transfers();
        }
        result
    }

    pub fn model(&self) -> &'static Model {
        self.model
    }

    pub fn geometry(&self) -> Option<StreamGeometry> {
        self.streaming.as_ref().map(|a| a.geom)
    }

    pub fn config(&self) -> Option<&StreamConfig> {
        self.streaming.as_ref().map(|a| &a.cfg)
    }

    /// Check capabilities before stopping an existing stream or allocating USB I/O.
    pub fn validate_config(&self, cfg: &StreamConfig) -> Result<()> {
        if self.model.profile == CameraProfile::Mu1803 {
            self.validate_mu1803_config(cfg)?;
        }
        let size = Self::size_mode(cfg.size_index)?;
        if let Some(roi) = cfg.roi {
            ar1820::roi_window(&size, roi.x, roi.y, roi.width, roi.height)?;
        }
        Ok(())
    }

    /// Program the sensor and FPGA for `cfg` and start streaming. The caller must have
    /// bulk transfers ready on endpoint 0x81.
    pub fn start(&mut self, cfg: &StreamConfig) -> Result<StreamGeometry> {
        self.validate_config(cfg)?;
        if self.streaming.is_some() {
            self.stop()?;
        }
        let result = match self.model.profile {
            CameraProfile::Mu1803Hs => self.start_hs(cfg),
            CameraProfile::Mu1803 => self.start_mu1803(cfg),
        };
        if result.is_err() {
            let _ = self.stop();
        }
        result
    }

    fn start_hs(&mut self, cfg: &StreamConfig) -> Result<StreamGeometry> {
        let size = Self::size_mode(cfg.size_index)?;
        let sixteen = cfg.pixel_mode.sixteen_bit();

        self.write_fpga(fpga::UNKNOWN_FC, 1)?;
        self.write_fpga(fpga::UNKNOWN_F8, 1)?;
        let _ = self.t.control_in(rq::READ3, 0, 0x0000, 3)?;
        let _ = self.t.control_in(rq::READ3, 0, 0x3064, 3)?;

        self.write_sensor(reg::MODE_SELECT, 0)?;
        self.hold(|s| {
            for &(r, v) in ar1820::PLL {
                s.write_sensor(r, v)?;
            }
            Ok(())
        })?;
        self.write_fpga(fpga::TRANSPORT_16BIT, sixteen as u16)?;
        self.write_sensor(reg::MODE_SELECT, 0)?;
        for &(r, v) in ar1820::TUNING {
            self.write_sensor(r, v)?;
        }
        self.write_fpga(fpga::SIZE_INDEX, size.fpga_size_index)?;
        let (resolution, out_h) = self.program_window(&size, cfg.roi)?;
        let line_length = size.line_length(cfg.speed, sixteen);
        let frame_length = out_h + FRAME_BLANKING_LINES;
        self.hold(|s| s.write_sensor(reg::LINE_LENGTH_PCK, line_length))?;
        self.write_exposure_lines(frame_length, ar1820::exposure_lines(cfg.exposure_us, line_length))?;
        let read_mode = size.read_mode | if cfg.binning { ar1820::READ_MODE_BIN } else { 0 };
        self.write_sensor(reg::READ_MODE, read_mode)?;
        self.write_sensor(reg::RESET_REGISTER, 0x0010)?;
        self.write_sensor(reg::DATA_PEDESTAL, 0)?;
        self.write_exposure_lines(frame_length, ar1820::exposure_lines(STARTUP_EXPOSURE_US, line_length))?;
        self.write_sensor(reg::RESET_REGISTER, 0x001e)?; // streaming on

        let processed = cfg.pixel_mode == PixelMode::Processed8;
        self.write_fpga(fpga::ISP_ENABLE, processed as u16)?;
        self.write_fpga(fpga::UNKNOWN_FA, 1)?;
        self.write_fpga(fpga::UNKNOWN_F4, 4)?;
        self.write_fpga(fpga::UNKNOWN_F6, 4)?;
        // The SDK's ordering differs by mode; reproduced as observed.
        if processed {
            self.write_ccm(&cfg.isp.ccm)?;
            self.write_lut(&cfg.isp.lut)?;
            self.write_wb(cfg.isp.wb)?;
        } else {
            self.write_wb(WbGains::UNITY)?;
            self.write_ccm(&ColorMatrix::IDENTITY)?;
            self.write_lut(&ToneLut::identity())?;
        }
        let lines = ar1820::exposure_lines(cfg.exposure_us, line_length);
        self.write_exposure_lines(frame_length, lines)?;
        self.hold(|s| s.write_sensor(reg::GLOBAL_GAIN, cfg.gain.register()))?;
        if cfg.test_pattern != 0 {
            self.write_fpga(fpga::TEST_PATTERN, cfg.test_pattern as u16)?;
        }
        let win = StatsWindow::default_for(resolution.width as u16, resolution.height as u16);
        self.t.control_out(rq::STATS_WINDOW, 0, 0, &win.payload(0))?;
        self.t.control_out(rq::STATS_WINDOW, 0, 0, &win.payload(1))?;
        self.transfer_enable(true)?;

        let geom = StreamGeometry {
            resolution,
            format: cfg.pixel_mode.sample_format(),
            line_length_pck: line_length,
            frame_length_lines: frame_length,
            pixel_rate_hz: self.pixel_rate_hz,
            exposure_us: ar1820::lines_to_us(lines, line_length),
        };
        self.streaming = Some(Active { cfg: cfg.clone(), geom });
        Ok(geom)
    }

    fn start_mu1803(&mut self, cfg: &StreamConfig) -> Result<StreamGeometry> {
        let size = Self::size_mode(cfg.size_index)?;
        self.check_sensor_id()?;
        self.write_fpga(0x40, 1)?;
        let clock_mode = self.read_sensor(0x3064)?;
        self.pixel_rate_hz = if clock_mode & 0x2000 == 0 { 534.0e6 } else { 267.0e6 };
        if self.model.usb_mode == UsbMode::HighSpeed {
            self.pixel_rate_hz /= 4.0;
        }

        self.write_sensor(reg::MODE_SELECT, 0)?;
        self.hold(|s| {
            for &(register, value) in ar1820::PLL {
                let value = if register == reg::PRE_PLL_CLK_DIV && s.model.usb_mode == UsbMode::HighSpeed {
                    ar1820::MU1803_USB2_PRE_PLL_CLK_DIV
                } else {
                    value
                };
                s.write_sensor(register, value)?;
            }
            Ok(())
        })?;
        self.t.delay(std::time::Duration::from_millis(30));
        self.write_sensor(reg::GROUPED_PARAMETER_HOLD, 0)?;
        self.t.delay(std::time::Duration::from_millis(30));
        self.write_sensor(reg::MODE_SELECT, 0)?;
        for &(register, value) in ar1820::TUNING {
            self.write_sensor(register, value)?;
        }
        self.write_fpga(fpga::SIZE_INDEX, size.fpga_size_index)?;
        let resolution = self.program_mu1803_window(&size)?;
        let line_length = self.line_length(cfg.size_index, cfg.pixel_mode, cfg.speed)?;
        let frame_length = size.height + 100;
        let lines = exposure_lines(cfg.exposure_us, line_length, self.pixel_rate_hz);
        self.hold(|s| s.write_sensor(reg::LINE_LENGTH_PCK, line_length))?;
        self.write_exposure_lines(frame_length, lines)?;
        self.write_sensor(reg::READ_MODE, size.read_mode | if cfg.binning { ar1820::READ_MODE_BIN } else { 0 })?;
        self.write_sensor(reg::RESET_REGISTER, 0x0010)?;
        self.write_sensor(reg::DATA_PEDESTAL, 0)?;
        self.write_sensor(reg::RESET_REGISTER, 0x001e)?;
        self.t.delay(std::time::Duration::from_millis(30));
        self.hold(|s| s.write_sensor(reg::LINE_LENGTH_PCK, line_length))?;
        self.write_exposure_lines(frame_length, lines)?;
        // The vendor reapplies exposure after starting its host image pipeline.
        self.write_exposure_lines(frame_length, lines)?;
        self.hold(|s| s.write_sensor(reg::GLOBAL_GAIN, cfg.gain.register()))?;
        self.transfer_enable(true)?;

        let geom = StreamGeometry {
            resolution,
            format: SampleFormat::U8,
            line_length_pck: line_length,
            frame_length_lines: frame_length,
            pixel_rate_hz: self.pixel_rate_hz,
            exposure_us: lines_to_us(lines, line_length, self.pixel_rate_hz),
        };
        self.streaming = Some(Active { cfg: cfg.clone(), geom });
        Ok(geom)
    }

    pub fn stop(&mut self) -> Result<()> {
        // Always attempt to disable transfers, even if a sensor write fails.
        let sensor = self.write_sensor(reg::MODE_SELECT, 0);
        let disabled = self.disable_transfers();
        let stopped = self.t.control_in(rq::STOPPED, 0, 0, 2);
        self.streaming = None;
        sensor?;
        disabled?;
        stopped?;
        Ok(())
    }

    /// Change exposure while streaming. Returns the exposure actually programmed (µs).
    pub fn set_exposure(&mut self, exposure_us: u32) -> Result<f64> {
        let a = self.active_mut()?;
        a.cfg.exposure_us = exposure_us;
        let geom = a.geom;
        let lines = geom.exposure_lines(exposure_us);
        self.write_exposure_lines(geom.frame_length_lines, lines)?;
        let us = geom.lines_to_us(lines);
        self.active_mut()?.geom.exposure_us = us;
        Ok(us)
    }

    pub fn set_gain(&mut self, gain: Gain) -> Result<()> {
        self.active_mut()?.cfg.gain = gain;
        self.hold(|s| s.write_sensor(reg::GLOBAL_GAIN, gain.register()))
    }

    pub fn set_speed(&mut self, speed: u8) -> Result<StreamGeometry> {
        let a = self.active_mut()?;
        let (size_index, pixel_mode, speed) = (a.cfg.size_index, a.cfg.pixel_mode, speed.min(3));
        let ll = self.line_length(size_index, pixel_mode, speed)?;
        let a = self.active_mut()?;
        a.cfg.speed = speed;
        a.geom.line_length_pck = ll;
        let (geom, us) = (a.geom, a.cfg.exposure_us);
        self.hold(|s| s.write_sensor(reg::LINE_LENGTH_PCK, ll))?;
        let lines = geom.exposure_lines(us);
        self.write_exposure_lines(geom.frame_length_lines, lines)?;
        let a = self.active_mut()?;
        a.geom.exposure_us = geom.lines_to_us(lines);
        Ok(a.geom)
    }

    pub fn set_binning(&mut self, binning: bool) -> Result<()> {
        let a = self.active_mut()?;
        a.cfg.binning = binning;
        let size = Self::size_mode(a.cfg.size_index)?;
        self.write_fpga(fpga::SIZE_INDEX, size.fpga_size_index)?;
        self.write_sensor(reg::READ_MODE, size.read_mode | if binning { ar1820::READ_MODE_BIN } else { 0 })
    }

    pub fn set_test_pattern(&mut self, pattern: u8) -> Result<()> {
        self.require_hs_isp()?;
        self.active_mut()?.cfg.test_pattern = pattern;
        self.write_fpga(fpga::TEST_PATTERN, pattern as u16)
    }

    /// Update ISP parameters (only meaningful in [`PixelMode::Processed8`]).
    pub fn set_isp(&mut self, isp: &IspConfig) -> Result<()> {
        self.require_hs_isp()?;
        self.active_mut()?.cfg.isp = isp.clone();
        self.write_isp(isp)
    }

    pub fn set_wb(&mut self, wb: WbGains) -> Result<()> {
        self.require_hs_isp()?;
        self.active_mut()?.cfg.isp.wb = wb;
        self.write_wb(wb)
    }

    pub fn set_ccm(&mut self, ccm: ColorMatrix) -> Result<()> {
        self.require_hs_isp()?;
        self.active_mut()?.cfg.isp.ccm = ccm;
        self.write_ccm(&ccm)
    }

    pub fn set_lut(&mut self, lut: &ToneLut) -> Result<()> {
        self.require_hs_isp()?;
        self.active_mut()?.cfg.isp.lut = lut.clone();
        self.write_lut(lut)
    }

    /// Change the ROI while streaming. The frame size changes, so the bulk reader must
    /// be told the new geometry (returned).
    pub fn set_roi(&mut self, roi: Option<Roi>) -> Result<StreamGeometry> {
        if self.model.profile == CameraProfile::Mu1803 {
            return Err(Error::Unsupported("MU1803 hardware ROI has not been validated".into()));
        }
        let a = self.active_mut()?;
        a.cfg.roi = roi;
        let cfg = a.cfg.clone();
        let size = Self::size_mode(cfg.size_index)?;
        let (resolution, out_h) = self.program_window(&size, roi)?;
        let ll = size.line_length(cfg.speed, cfg.pixel_mode.sixteen_bit());
        self.hold(|s| s.write_sensor(reg::LINE_LENGTH_PCK, ll))?;
        let fl = out_h + FRAME_BLANKING_LINES;
        let lines = ar1820::exposure_lines(cfg.exposure_us, ll);
        self.write_exposure_lines(fl, lines)?;
        let a = self.active_mut()?;
        a.geom.resolution = resolution;
        a.geom.frame_length_lines = fl;
        a.geom.line_length_pck = ll;
        a.geom.exposure_us = ar1820::lines_to_us(lines, ll);
        Ok(a.geom)
    }

    /// Raw access for experimentation: write a sensor register.
    pub fn write_sensor(&mut self, register: u16, value: u16) -> Result<()> {
        let request = match self.model.profile {
            CameraProfile::Mu1803Hs => rq::WRITE_SENSOR,
            CameraProfile::Mu1803 => rq::mu1803::WRITE_SENSOR,
        };
        let r = self.t.control_in(request, value ^ self.key, register ^ self.key, 1)?;
        expect_ack(request, &r).map_err(|e| context(e, format!("sensor register {register:#06x} = {value:#06x}")))
    }

    /// Raw access for experimentation: write an FPGA register.
    pub fn write_fpga(&mut self, register: u8, value: u16) -> Result<()> {
        let request = match self.model.profile {
            CameraProfile::Mu1803Hs => rq::WRITE_FPGA,
            CameraProfile::Mu1803 => rq::mu1803::WRITE_FPGA,
        };
        let index = (register as u16) << 8;
        let r = self.t.control_in(request, value ^ self.key, index ^ self.key, 1)?;
        expect_ack(request, &r).map_err(|e| context(e, format!("FPGA register {register:#04x} = {value:#06x}")))
    }

    /// Raw 16-bit firmware/FPGA read. HS reads are scrambled; MU1803 reads are plain.
    pub fn read16(&mut self, (value, index): (u16, u16)) -> Result<u16> {
        let (request, key) = match self.model.profile {
            CameraProfile::Mu1803Hs => (rq::READ, self.key),
            CameraProfile::Mu1803 => (rq::mu1803::READ_FPGA, 0),
        };
        let r = self.t.control_in(request, value ^ key, index ^ key, 2)?;
        match r[..] {
            [hi, lo] => Ok(u16::from_be_bytes([hi, lo])),
            _ => Err(Error::UnexpectedResponse { request, detail: format!("{} bytes", r.len()) }),
        }
    }

    /// Read a native sensor register and require the trailing I²C acknowledgement.
    pub fn read_sensor(&mut self, register: u16) -> Result<u16> {
        let request = match self.model.profile {
            CameraProfile::Mu1803Hs => rq::READ3,
            CameraProfile::Mu1803 => rq::mu1803::READ_SENSOR,
        };
        let r = self.t.control_in(request, 0, register, 3)?;
        match r[..] {
            [hi, lo, ACK] => Ok(u16::from_be_bytes([hi, lo])),
            _ => Err(Error::UnexpectedResponse { request, detail: format!("sensor register {register:#06x}: expected two bytes and ack 08, got {r:02x?}") }),
        }
    }

    pub fn into_transport(self) -> T {
        self.t
    }

    pub fn transport(&mut self) -> &mut T {
        &mut self.t
    }

    // --- internals ---

    fn check_sensor_id(&mut self) -> Result<u16> {
        let (id, expected, request) = match self.model.profile {
            CameraProfile::Mu1803Hs => (self.read16(rq::READ_SENSOR_ID)?, self.model.sensor.chip_id(), rq::READ),
            CameraProfile::Mu1803 => (self.read_sensor(0)?, rq::mu1803::SENSOR_ID, rq::mu1803::READ_SENSOR),
        };
        if id != expected {
            return Err(Error::UnexpectedResponse {
                request,
                detail: format!("sensor ID {id:#06x}, expected {expected:#06x} for {}", self.model.name),
            });
        }
        Ok(id)
    }

    fn check_mu1803_fpga(&mut self) -> Result<u16> {
        let fpga = self.read16(rq::READ_FPGA_VERSION)?;
        if !(0x0501..0x1000).contains(&fpga) {
            return Err(Error::Unsupported(format!("MU1803 FPGA version {fpga:#06x}; only the 5.1–15.x frame format is supported")));
        }
        Ok(fpga)
    }

    fn validate_mu1803_config(&self, cfg: &StreamConfig) -> Result<()> {
        if cfg.pixel_mode != PixelMode::Raw8 {
            return Err(Error::Unsupported("MU1803 supports RAW8 only".into()));
        }
        if cfg.roi.is_some() {
            return Err(Error::Unsupported("MU1803 hardware ROI has not been validated".into()));
        }
        if cfg.test_pattern != 0 {
            return Err(Error::Unsupported("MU1803 FPGA test patterns have not been validated".into()));
        }
        Ok(())
    }

    fn require_hs_isp(&self) -> Result<()> {
        if self.model.profile == CameraProfile::Mu1803 {
            return Err(Error::Unsupported("MU1803 hardware ISP is not supported; use host image processing".into()));
        }
        Ok(())
    }

    fn line_length(&self, size_index: usize, pixel_mode: PixelMode, speed: u8) -> Result<u16> {
        let size = Self::size_mode(size_index)?;
        Ok(match self.model.profile {
            CameraProfile::Mu1803Hs => size.line_length(speed, pixel_mode.sixteen_bit()),
            CameraProfile::Mu1803 => {
                let speed = speed.min(3) as usize;
                match self.model.usb_mode {
                    UsbMode::SuperSpeed => {
                        let scale = if self.pixel_rate_hz == 534.0e6 { 2 } else { 1 };
                        ar1820::MU1803_LINE_LENGTHS[size_index][speed] * scale
                    }
                    UsbMode::HighSpeed => ar1820::MU1803_USB2_LINE_LENGTHS[size_index][speed],
                }
            }
        })
    }

    fn active_mut(&mut self) -> Result<&mut Active> {
        self.streaming
            .as_mut()
            .ok_or_else(|| Error::Unsupported("camera is not streaming".into()))
    }

    fn size_mode(index: usize) -> Result<SizeMode> {
        ar1820::SIZES
            .get(index)
            .copied()
            .ok_or_else(|| Error::OutOfRange(format!("size index {index}")))
    }

    fn program_window(&mut self, size: &SizeMode, roi: Option<Roi>) -> Result<(Resolution, u16)> {
        let r = match roi {
            Some(r) => ar1820::roi_window(size, r.x, r.y, r.width, r.height)?,
            None => ar1820::roi_window(size, 0, 0, size.width, size.height)?,
        };
        self.hold(|s| {
            s.write_sensor(reg::X_ADDR_START, r.x_start)?;
            s.write_sensor(reg::X_ADDR_END, r.x_end)?;
            s.write_sensor(reg::Y_ADDR_START, r.y_start)?;
            s.write_sensor(reg::Y_ADDR_END, r.y_end)?;
            s.write_sensor(reg::X_OUTPUT_SIZE, r.out_width)?;
            s.write_sensor(reg::Y_OUTPUT_SIZE, r.out_height)?;
            s.write_fpga(fpga::WIDTH_DIV4, r.width / 4)?;
            s.write_fpga(fpga::HEIGHT, r.height)?;
            s.write_fpga(fpga::UNKNOWN_A6, 0)?;
            s.write_fpga(fpga::UNKNOWN_A8, 2)
        })?;
        Ok((Resolution::new(r.width as u32, r.height as u32), r.out_height))
    }

    fn program_mu1803_window(&mut self, size: &SizeMode) -> Result<Resolution> {
        let r = ar1820::roi_window(size, 0, 0, size.width, size.height)?;
        self.write_fpga(fpga::WIDTH_DIV4, r.width / 4)?;
        self.write_fpga(fpga::HEIGHT, r.height)?;
        self.write_fpga(fpga::UNKNOWN_A6, 1)?;
        self.write_fpga(fpga::UNKNOWN_A8, if size.fpga_size_index == 2 { 0 } else { 2 })?;
        self.hold(|s| {
            s.write_sensor(reg::X_ADDR_START, r.x_start)?;
            s.write_sensor(reg::X_ADDR_END, r.x_end)?;
            s.write_sensor(reg::Y_ADDR_START, r.y_start)?;
            s.write_sensor(reg::Y_ADDR_END, r.y_end)?;
            s.write_sensor(reg::X_OUTPUT_SIZE, r.out_width)?;
            s.write_sensor(reg::Y_OUTPUT_SIZE, r.out_height)
        })?;
        Ok(Resolution::new(r.width as u32, r.height as u32))
    }

    fn write_exposure_lines(&mut self, frame_length: u16, lines: u16) -> Result<()> {
        self.write_sensor(reg::FRAME_LENGTH_LINES, frame_length)?;
        self.write_sensor(reg::COARSE_INTEGRATION_TIME, lines)
    }

    fn write_isp(&mut self, isp: &IspConfig) -> Result<()> {
        self.write_wb(isp.wb)?;
        self.write_ccm(&isp.ccm)?;
        self.write_lut(&isp.lut)
    }

    fn write_wb(&mut self, wb: WbGains) -> Result<()> {
        let [r, g, b] = wb.registers();
        self.write_fpga(fpga::WB_R, r)?;
        self.write_fpga(fpga::WB_G, g)?;
        self.write_fpga(fpga::WB_B, b)
    }

    fn write_ccm(&mut self, ccm: &ColorMatrix) -> Result<()> {
        for (i, v) in ccm.registers().into_iter().enumerate() {
            self.write_fpga(fpga::CCM_BASE + 2 * i as u8, v as u16)?;
        }
        Ok(())
    }

    fn write_lut(&mut self, lut: &ToneLut) -> Result<()> {
        for (index, data) in lut.chunks() {
            self.t.control_out(rq::LUT_UPLOAD, 0, index, &data)?;
        }
        Ok(())
    }

    /// Run `f` inside a sensor grouped-parameter hold so its writes take effect on the
    /// same frame.
    fn hold(&mut self, f: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        self.write_sensor(reg::GROUPED_PARAMETER_HOLD, 0x0100)?;
        let r = f(self);
        self.write_sensor(reg::GROUPED_PARAMETER_HOLD, 0x0000)?;
        r
    }

    fn transfer_enable(&mut self, on: bool) -> Result<()> {
        self.t.control_out(rq::TRANSFER, if on { 3 } else { 0 }, 0x0f, &[])
    }

    fn disable_transfers(&mut self) -> Result<()> {
        let first = self.transfer_enable(false);
        let second = self.transfer_enable(false);
        first.and(second)
    }

    fn read_flash(&mut self) -> Result<Vec<u8>> {
        let head = self.t.control_in(rq::FLASH_READ, 0, 0, 4)?;
        let len_word = u32::from_le_bytes(
            head.get(..4)
                .and_then(|b| b.try_into().ok())
                .ok_or_else(|| Error::Flash("short length read".into()))?,
        );
        let total = FactoryData::total_len(len_word);
        if total > 1 << 20 {
            return Err(Error::Flash(format!("implausible length {total}")));
        }
        let mut blob = Vec::with_capacity(total);
        while blob.len() < total {
            let n = (total - blob.len()).min(4096) as u16;
            let chunk = self.t.control_in(rq::FLASH_READ, blob.len() as u16, 0, n)?;
            if chunk.is_empty() {
                return Err(Error::Flash(format!("empty read at offset {}", blob.len())));
            }
            blob.extend_from_slice(&chunk);
        }
        Ok(blob)
    }

    fn read_string(&mut self, request: u8) -> Result<String> {
        let b = self.t.control_in(request, 0, 0, 16)?;
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        Ok(String::from_utf8_lossy(&b[..end]).into_owned())
    }
}

fn exposure_lines(exposure_us: u32, line_length_pck: u16, pixel_rate_hz: f64) -> u16 {
    (f64::from(exposure_us) * pixel_rate_hz / 1e6 / f64::from(line_length_pck))
        .round()
        .clamp(1.0, f64::from(u16::MAX)) as u16
}

fn lines_to_us(lines: u16, line_length_pck: u16, pixel_rate_hz: f64) -> f64 {
    f64::from(lines) * f64::from(line_length_pck) / pixel_rate_hz * 1e6
}

fn context(e: Error, what: String) -> Error {
    match e {
        Error::UnexpectedResponse { request, detail } => Error::UnexpectedResponse { request, detail: format!("{what}: {detail}") },
        e => e,
    }
}

fn expect_ack(request: u8, r: &[u8]) -> Result<()> {
    if r.first() == Some(&ACK) {
        Ok(())
    } else {
        Err(Error::UnexpectedResponse { request, detail: format!("expected ack 08, got {r:02x?}") })
    }
}
