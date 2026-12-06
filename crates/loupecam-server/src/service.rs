//! The camera actor: one thread owns the USB camera, applies settings, runs auto
//! exposure / white balance, and publishes frames, stats and state.
//!
//! Everything else talks to it through [`Service`]: commands go in over a channel,
//! and state comes out through `tokio::sync::watch` channels, which any number of
//! HTTP/WebSocket clients can observe.

use crate::calibration::Calibration;
use crate::calibration::analysis::Measurement;
use crate::settings::{Settings, WbMode, hardware_roi_supported};
use loupecam::{AnyCamera, FrameReceiver, Gain, Model, RawFrame, RecvError, StreamConfig};
use loupecam_isp::auto::{AutoExposure, Exposure, grey_world};
use loupecam_isp::stats::{self, Rect};
use serde::Serialize;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

/// Connection/streaming status.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "detail")]
pub enum Status {
    /// No camera found yet (detail: last error).
    Searching(Option<String>),
    Streaming,
    /// Reconfiguring (e.g. switching to full resolution for a capture).
    Busy(String),
}

/// What clients need to know about the connected camera.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub model: String,
    pub serial: String,
    pub firmware_version: String,
    pub hardware_version: String,
    pub fpga_version: String,
    pub production_date: Option<String>,
    pub resolutions: Vec<[u32; 2]>,
    pub pixel_size_um: f32,
    pub max_bit_depth: u8,
    pub hardware_roi: bool,
    pub max_gain: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub status: Status,
    pub device: Option<DeviceSummary>,
    pub settings: Settings,
}

/// Live measurements, published a few times per second.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStats {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub max_fps: f64,
    pub frames: u64,
    pub dropped: u64,
    pub sequence_gaps: u64,
    /// Exposure actually programmed (after line quantisation), µs.
    pub exposure_us: f64,
    pub gain: f32,
    /// Mean linear level per channel (before white balance), 0..1.
    pub mean: [f32; 3],
    /// Fraction of the frame clipped.
    pub clipped: f32,
    /// 64-bin luma histogram in display (tone-mapped) space.
    pub histogram: Vec<u32>,
}

/// A frame plus what is needed to interpret it.
#[derive(Clone)]
pub struct FrameEnvelope {
    pub raw: Arc<RawFrame>,
    pub model: &'static Model,
    /// Size index the frame was streamed at.
    pub size_index: usize,
    /// Top-left of the frame within the full frame of that size (ROI offset).
    pub origin: (u32, u32),
}

/// A frame captured for saving.
pub struct Captured {
    pub frame: FrameEnvelope,
    pub calibration: Arc<Calibration>,
    pub settings: Settings,
    pub exposure_us: f64,
    pub gain: f32,
}

type Reply<T> = oneshot::Sender<Result<T, String>>;

enum Command {
    Patch(serde_json::Value, Reply<Settings>),
    Capture { full_resolution: bool, reply: Reply<Captured> },
    WhiteBalance { region: Option<Rect>, reply: Reply<[f32; 3]> },
    Measure { spec: MeasureSpec, reply: Reply<Measurement> },
    ReloadCalibration,
    Shutdown,
}

/// What to measure with [`Service::measure`]: averaged raw frames at fixed settings,
/// normalised to 12-bit units, with auto exposure, white balance and ROI out of the way.
#[derive(Debug, Clone, Copy)]
pub struct MeasureSpec {
    pub size_index: usize,
    pub exposure_us: u32,
    pub gain: Gain,
    pub frames: u32,
}

/// Channels shared between the actor and its observers.
pub struct Shared {
    pub state: watch::Sender<State>,
    pub stats: watch::Sender<LiveStats>,
    pub frame: watch::Sender<Option<FrameEnvelope>>,
    /// The connected camera's calibration (empty when none / no camera).
    pub calibration: watch::Sender<Arc<Calibration>>,
    /// Current geometry-based wait, including an older exposure still in flight.
    pub(crate) frame_timeout: watch::Sender<Duration>,
}

impl Shared {
    fn publish_frame_timeout(&self, timeout: Duration, restarted: bool) {
        if restarted {
            // A new stream needs a fresh deadline even if its geometry is unchanged.
            self.frame_timeout.send_replace(timeout);
        } else {
            self.frame_timeout.send_if_modified(|current| {
                if *current == timeout {
                    return false;
                }
                *current = timeout;
                true
            });
        }
    }
}

/// Handle to the camera actor.
pub struct Service {
    tx: Mutex<mpsc::Sender<Command>>,
    pub shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Service {
    pub fn spawn(settings: Settings) -> Arc<Self> {
        Self::spawn_with(settings, Source::Usb)
    }

    /// Run with a camera from `source` (a real one, or the simulator).
    pub fn spawn_with(settings: Settings, source: Source) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            state: watch::Sender::new(State { status: Status::Searching(None), device: None, settings: settings.clone() }),
            stats: watch::Sender::new(LiveStats::default()),
            frame: watch::Sender::new(None),
            calibration: watch::Sender::new(Arc::new(Calibration::default())),
            frame_timeout: watch::Sender::new(DEFAULT_FRAME_TIMEOUT),
        });
        let actor = Actor::new(shared.clone(), rx, settings, source);
        let thread = std::thread::Builder::new()
            .name("loupecam-camera".into())
            .spawn(move || actor.run())
            .expect("spawn camera thread");
        Arc::new(Service { tx: Mutex::new(tx), shared, thread: Mutex::new(Some(thread)) })
    }

    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T, String> {
        let (reply, rx) = oneshot::channel();
        self.tx.lock().unwrap().send(make(reply)).map_err(|_| "camera service stopped".to_string())?;
        rx.await.map_err(|_| "camera service stopped".to_string())?
    }

    /// Apply a JSON merge patch to the settings. Returns the new settings.
    pub async fn patch(&self, patch: serde_json::Value) -> Result<Settings, String> {
        self.call(|r| Command::Patch(patch, r)).await
    }

    /// Grab a frame for saving, switching to full resolution if asked.
    pub async fn capture(&self, full_resolution: bool) -> Result<Captured, String> {
        self.call(|reply| Command::Capture { full_resolution, reply }).await
    }

    /// Average raw frames at fixed settings (for calibration). The stream is restored
    /// afterwards.
    pub async fn measure(&self, spec: MeasureSpec) -> Result<Measurement, String> {
        self.call(|reply| Command::Measure { spec, reply }).await
    }

    /// Re-read the calibration profile from disk (after the wizard saved it).
    pub fn reload_calibration(&self) {
        let _ = self.tx.lock().unwrap().send(Command::ReloadCalibration);
    }

    /// One-shot white balance over a region (frame pixels) assumed neutral, or the whole
    /// frame (grey world) when `None`.
    pub async fn white_balance(&self, region: Option<Rect>) -> Result<[f32; 3], String> {
        self.call(|reply| Command::WhiteBalance { region, reply }).await
    }

    pub fn shutdown(&self) {
        let _ = self.tx.lock().unwrap().send(Command::Shutdown);
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

/// Where the camera comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The first supported USB camera.
    Usb,
    /// A simulated camera ([`loupecam::sim`]), for development without hardware.
    Simulated,
}

struct Live {
    cam: AnyCamera,
    frames: FrameReceiver,
    last_frame: Instant,
    /// Queued frames do not prove that a previous long integration has finished.
    retain_timeout_until: Option<Instant>,
}

struct Actor {
    shared: Arc<Shared>,
    rx: mpsc::Receiver<Command>,
    source: Source,
    settings: Settings,
    live: Option<Live>,
    status: Status,
    device: Option<DeviceSummary>,
    /// Frames to wait after an exposure change before judging it.
    ae_cooldown: u32,
    last_stats: Instant,
    last_state: Instant,
    state_dirty: bool,
    latest: Option<FrameEnvelope>,
}

/// Frames to discard after a reconfiguration before trusting exposure.
const SETTLE_FRAMES: u32 = 4;
/// Bound waits while disconnected, before stream geometry is available.
pub(crate) const DEFAULT_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

impl Actor {
    fn new(shared: Arc<Shared>, rx: mpsc::Receiver<Command>, settings: Settings, source: Source) -> Self {
        Actor {
            shared,
            rx,
            source,
            settings,
            live: None,
            status: Status::Searching(None),
            device: None,
            ae_cooldown: SETTLE_FRAMES,
            last_stats: Instant::now(),
            last_state: Instant::now(),
            state_dirty: true,
            latest: None,
        }
    }

    fn run(mut self) {
        loop {
            if self.live.is_none()
                && let Err(e) = self.connect()
            {
                self.set_status(Status::Searching(Some(e)));
                // Wait for a command or retry in a second.
                match self.rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Ok(cmd) => self.handle(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                self.publish_state(false);
                continue;
            }
            let live = self.live.as_mut().unwrap();
            match live.frames.recv_timeout(Duration::from_millis(50)) {
                Ok(f) => {
                    live.last_frame = Instant::now();
                    self.on_frame(f);
                }
                Err(RecvError::Timeout) => {
                    if live.last_frame.elapsed() > *self.shared.frame_timeout.borrow() {
                        self.disconnect("no frames from camera".into());
                    }
                }
                Err(RecvError::Stopped) => self.disconnect("stream stopped".into()),
            }
            loop {
                match self.rx.try_recv() {
                    Ok(Command::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                        if let Some(l) = self.live.as_mut() {
                            let _ = l.cam.stop();
                        }
                        return;
                    }
                    Ok(cmd) => self.handle(cmd),
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            self.publish_state(false);
        }
    }

    fn connect(&mut self) -> Result<(), String> {
        let mut cam = match self.source {
            Source::Usb => AnyCamera::open_first().map_err(|e| e.to_string())?,
            Source::Simulated => AnyCamera::simulated(),
        };
        self.settings.fit_model(cam.model());
        self.settings.validate_for_model(cam.model()).map_err(|e| e.to_string())?;
        // Load this camera's calibration first: it can change gain register choices.
        let profile = crate::calibration::load(&cam.info().serial);
        self.shared.calibration.send_replace(Arc::new(Calibration::new(profile)));
        let frames = cam.start(&self.settings.stream_config(&self.gains())).map_err(|e| e.to_string())?;
        let i = cam.info();
        self.device = Some(DeviceSummary {
            model: i.model.name.into(),
            serial: i.serial.clone(),
            firmware_version: i.firmware_version.clone(),
            hardware_version: i.hardware_version.clone(),
            fpga_version: format!("{}.{}", i.fpga_version.0, i.fpga_version.1),
            production_date: i.production_date.map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}")),
            resolutions: i.model.resolutions.iter().map(|r| [r.width, r.height]).collect(),
            pixel_size_um: i.model.pixel_size_um,
            max_bit_depth: i.model.max_bit_depth,
            hardware_roi: hardware_roi_supported(i.model),
            max_gain: Gain::max_multiplier(),
        });
        tracing::info!(serial = %i.serial, "camera connected and streaming");
        self.shared.publish_frame_timeout(cam.geometry().unwrap().frame_timeout(), true);
        self.live = Some(Live { cam, frames, last_frame: Instant::now(), retain_timeout_until: None });
        self.ae_cooldown = SETTLE_FRAMES;
        self.set_status(Status::Streaming);
        Ok(())
    }

    fn disconnect(&mut self, why: String) {
        tracing::warn!("camera lost: {why}");
        self.live = None;
        self.device = None;
        self.latest = None;
        self.shared.frame.send_replace(None);
        self.shared.publish_frame_timeout(DEFAULT_FRAME_TIMEOUT, true);
        self.set_status(Status::Searching(Some(why)));
    }

    fn set_status(&mut self, s: Status) {
        if self.status != s {
            self.status = s;
            self.publish_state(true);
        }
    }

    /// Publish state now if `force`, else at most twice a second while dirty.
    fn publish_state(&mut self, force: bool) {
        if !force && !(self.state_dirty && self.last_state.elapsed() > Duration::from_millis(500)) {
            return;
        }
        self.shared.state.send_replace(State {
            status: self.status.clone(),
            device: self.device.clone(),
            settings: self.settings.clone(),
        });
        self.last_state = Instant::now();
        self.state_dirty = false;
    }

    fn on_frame(&mut self, f: RawFrame) {
        let Some(live) = self.live.as_mut() else { return };
        // A queued pre-change frame can arrive while the sensor is still taking
        // an old long exposure. Keep that budget through its bounded grace time.
        if live.retain_timeout_until.is_some_and(|until| Instant::now() >= until) {
            live.retain_timeout_until = None;
            self.shared.publish_frame_timeout(live.cam.geometry().unwrap().frame_timeout(), false);
        }
        let model = live.cam.model();
        let (size_index, origin) = self.frame_place();
        let env = FrameEnvelope { raw: Arc::new(f), model, size_index, origin };
        let pattern = match model.color {
            loupecam::ColorFilter::Bayer(p) => p,
            loupecam::ColorFilter::Mono => loupecam::BayerPattern::Rggb,
        };
        let f = &env.raw;
        let cells = (f.width as u64 * f.height as u64 / 4).max(1);
        let step = ((cells as f64 / 40_000.0).sqrt().ceil() as u32).max(1);
        let st = stats::compute(f, pattern, None, step, self.settings.white_balance.gains);

        if self.ae_cooldown > 0 {
            self.ae_cooldown -= 1;
        } else if self.settings.auto_exposure {
            self.auto_expose(&st);
        }
        if self.settings.white_balance.mode == WbMode::Auto {
            let target = grey_world(&st);
            let g = &mut self.settings.white_balance.gains;
            for k in 0..3 {
                g[k] += 0.15 * (target[k] - g[k]);
            }
            self.state_dirty = true;
        }
        if self.last_stats.elapsed() > Duration::from_millis(200) {
            self.publish_stats(&env, &st);
        }
        self.latest = Some(env.clone());
        self.shared.frame.send_replace(Some(env));
    }

    fn auto_expose(&mut self, st: &stats::Stats) {
        let ae = AutoExposure {
            target: self.settings.ae_target,
            max_exposure_us: self.settings.ae_max_exposure_us,
            max_gain: self.settings.ae_max_gain.min(Gain::max_multiplier()),
            ..Default::default()
        };
        let cur = Exposure { exposure_us: self.settings.exposure_us, gain: self.settings.gain };
        if let Some(next) = ae.update(st, cur) {
            let mut n = self.settings.clone();
            n.exposure_us = next.exposure_us.max(1);
            n.gain = next.gain;
            if let Err(e) = self.apply(n) {
                tracing::warn!("auto exposure: {e}");
            }
            self.ae_cooldown = 2;
        }
    }

    fn publish_stats(&mut self, env: &FrameEnvelope, st: &stats::Stats) {
        let Some(live) = self.live.as_ref() else { return };
        let s = live.frames.stats();
        let geom = live.cam.geometry();
        let tone = self.settings.develop_params_uncalibrated(env.model, self.settings.preview.demosaic).tone;
        let mut hist = vec![0u32; 64];
        for (i, &n) in st.histogram.iter().enumerate() {
            let v = tone.eval((i as f32 + 0.5) / 256.0);
            hist[((v * 64.0) as usize).min(63)] += n;
        }
        self.shared.stats.send_replace(LiveStats {
            width: env.raw.width,
            height: env.raw.height,
            fps: s.fps,
            max_fps: geom.map_or(0.0, |g| {
                g.max_fps(g.exposure_lines(self.settings.exposure_us))
            }),
            frames: s.frames,
            dropped: s.dropped,
            sequence_gaps: s.sequence_gaps,
            exposure_us: geom.map_or(0.0, |g| g.exposure_us),
            gain: self.settings.gain,
            mean: st.mean,
            clipped: st.clipped,
            histogram: hist,
        });
        self.last_stats = Instant::now();
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Patch(patch, reply) => {
                let r = self
                    .settings
                    .patched(&patch)
                    .map_err(|e| e.to_string())
                    .and_then(|n| self.apply(n).map(|()| self.settings.clone()));
                self.publish_state(true);
                let _ = reply.send(r);
            }
            Command::Capture { full_resolution, reply } => {
                let r = self.capture(full_resolution);
                let _ = reply.send(r);
            }
            Command::WhiteBalance { region, reply } => {
                let r = self.white_balance(region);
                self.publish_state(true);
                let _ = reply.send(r);
            }
            Command::Measure { spec, reply } => {
                let r = self.measure(spec);
                let _ = reply.send(r);
            }
            Command::ReloadCalibration => self.reload_calibration(),
            Command::Shutdown => unreachable!("handled by the run loop"),
        }
    }

    /// Make `next` the active settings, reprogramming the camera as needed.
    fn apply(&mut self, next: Settings) -> Result<(), String> {
        if let Some(live) = &self.live {
            next.validate_for_model(live.cam.model()).map_err(|e| e.to_string())?;
        }
        let gains = self.gains();
        let prev = std::mem::replace(&mut self.settings, next.clone());
        self.state_dirty = true;
        let Some(live) = self.live.as_mut() else { return Ok(()) };
        let restarted = prev.needs_restart(&next);
        let (pc, nc) = (prev.stream_config(&gains), next.stream_config(&gains));
        let r = (|| -> Result<(), loupecam::Error> {
            if restarted {
                live.frames = live.cam.start(&nc)?;
                live.last_frame = Instant::now();
                self.ae_cooldown = SETTLE_FRAMES;
                return Ok(());
            }
            if pc.speed != nc.speed {
                live.cam.set_speed(nc.speed)?;
            }
            if pc.exposure_us != nc.exposure_us || pc.speed != nc.speed {
                live.cam.set_exposure(nc.exposure_us)?;
            }
            if pc.gain != nc.gain {
                live.cam.set_gain(nc.gain)?;
            }
            if pc.binning != nc.binning {
                live.cam.set_binning(nc.binning)?;
            }
            if pc.roi != nc.roi {
                live.cam.set_roi(nc.roi)?;
                self.ae_cooldown = SETTLE_FRAMES;
            }
            Ok(())
        })();
        if r.is_ok() {
            let timeout = live.cam.geometry().unwrap().frame_timeout();
            let previous_timeout = *self.shared.frame_timeout.borrow();
            if restarted {
                live.retain_timeout_until = None;
            } else if timeout < previous_timeout && (pc.exposure_us != nc.exposure_us || pc.speed != nc.speed || pc.roi != nc.roi) {
                live.retain_timeout_until = Some(Instant::now() + previous_timeout);
            }
            // An in-place change cannot cancel a long frame already exposing.
            let timeout = if restarted { timeout } else { timeout.max(previous_timeout) };
            self.shared.publish_frame_timeout(timeout, restarted);
        }
        r.map_err(|e| {
            let msg = e.to_string();
            self.disconnect(msg.clone());
            msg
        })
    }

    fn capture(&mut self, full_resolution: bool) -> Result<Captured, String> {
        self.capture_with_start(full_resolution, AnyCamera::start)
    }

    fn capture_with_start(
        &mut self,
        full_resolution: bool,
        mut start: impl FnMut(&mut AnyCamera, &StreamConfig) -> loupecam::Result<FrameReceiver>,
    ) -> Result<Captured, String> {
        let gains = self.gains();
        let live = self.live.as_mut().ok_or("no camera connected")?;
        let model = live.cam.model();
        let grab = |frames: &FrameReceiver, skip: u32, timeout: Duration| -> Result<RawFrame, String> {
            for _ in 0..skip {
                frames.recv_timeout(timeout).map_err(|e| e.to_string())?;
            }
            frames.recv_timeout(timeout).map_err(|e| e.to_string())
        };
        let capture_mode = best_raw_mode(model);
        let switch = full_resolution && (self.settings.size_index != 0 || self.settings.roi.is_some()
            || self.settings.bit_depth != capture_mode.sample_format().bits());
        let (raw, geom) = if switch {
            self.status = Status::Busy("capturing at full resolution".into());
            self.shared.state.send_modify(|s| s.status = self.status.clone());
            // Use the camera's highest supported raw precision for stills.
            let mut cfg = self.settings.stream_config(&gains);
            cfg.size_index = 0;
            cfg.roi = None;
            cfg.pixel_mode = capture_mode;
            let r = start(&mut live.cam, &cfg)
                .map_err(|e| e.to_string())
                .and_then(|frames| {
                    let geom = live.cam.geometry().ok_or("no stream geometry")?;
                    let timeout = geom.frame_timeout();
                    self.shared.publish_frame_timeout(timeout, true);
                    grab(&frames, SETTLE_FRAMES, timeout).map(|raw| (raw, geom))
                });
            let restore = start(&mut live.cam, &self.settings.stream_config(&gains)).map_err(|e| e.to_string());
            match restore {
                Ok(frames) => {
                    live.frames = frames;
                    live.last_frame = Instant::now();
                    live.retain_timeout_until = None;
                    self.shared.publish_frame_timeout(live.cam.geometry().unwrap().frame_timeout(), true);
                    self.ae_cooldown = SETTLE_FRAMES;
                    self.set_status(Status::Streaming);
                }
                Err(e) => self.disconnect(e),
            }
            r?
        } else {
            // A fresh frame, not one that may predate the request.
            let geom = live.cam.geometry().ok_or("no stream geometry")?;
            (grab(&live.frames, 0, *self.shared.frame_timeout.borrow())?, geom)
        };
        let (size_index, origin) = if switch { (0, (0, 0)) } else { self.frame_place() };
        Ok(Captured {
            frame: FrameEnvelope { raw: Arc::new(raw), model, size_index, origin },
            calibration: self.shared.calibration.borrow().clone(),
            settings: self.settings.clone(),
            exposure_us: geom.exposure_us,
            gain: self.settings.gain,
        })
    }

    fn white_balance(&mut self, region: Option<Rect>) -> Result<[f32; 3], String> {
        let env = self.latest.as_ref().ok_or("no frame yet")?;
        let pattern = match env.model.color {
            loupecam::ColorFilter::Bayer(p) => p,
            loupecam::ColorFilter::Mono => return Err("monochrome camera".into()),
        };
        let st = stats::compute(&env.raw, pattern, region, 1, [1.0; 3]);
        if st.cells == 0 {
            return Err("empty region".into());
        }
        let g = grey_world(&st);
        self.settings.white_balance.gains = g;
        self.settings.white_balance.mode = WbMode::Manual;
        self.state_dirty = true;
        Ok(g)
    }

    /// Analog gain stages to use (measured ones when calibrated and enabled).
    fn gains(&self) -> loupecam::protocol::sensor::ar1820::GainTable {
        self.shared.calibration.borrow().gain_table(&self.settings.calibration)
    }

    /// Size index and ROI origin of frames from the current stream (ROI aligned the way
    /// the sensor programming aligns it).
    fn frame_place(&self) -> (usize, (u32, u32)) {
        let origin = self.settings.roi.map_or((0, 0), |r| ((r.x & !3) as u32, (r.y & !1) as u32));
        (self.settings.size_index, origin)
    }

    fn reload_calibration(&mut self) {
        let Some(d) = &self.device else { return };
        let profile = crate::calibration::load(&d.serial);
        self.shared.calibration.send_replace(Arc::new(Calibration::new(profile)));
        // Gain registers may map differently with measured stages.
        let gain = self.settings.stream_config(&self.gains()).gain;
        if let Some(live) = self.live.as_mut()
            && let Err(e) = live.cam.set_gain(gain)
        {
            tracing::warn!("applying calibrated gain: {e}");
        }
    }

    fn measure(&mut self, spec: MeasureSpec) -> Result<Measurement, String> {
        let gains = self.gains();
        let live = self.live.as_mut().ok_or("no camera connected")?;
        let pattern = match live.cam.model().color {
            loupecam::ColorFilter::Bayer(p) => p,
            loupecam::ColorFilter::Mono => loupecam::BayerPattern::Rggb,
        };
        self.status = Status::Busy("measuring for calibration".into());
        self.shared.state.send_modify(|s| s.status = self.status.clone());
        let mut cfg = self.settings.stream_config(&gains);
        cfg.size_index = spec.size_index;
        cfg.roi = None;
        cfg.binning = false;
        cfg.pixel_mode = best_raw_mode(live.cam.model());
        cfg.exposure_us = spec.exposure_us;
        cfg.gain = spec.gain;
        let r = (|| -> Result<Measurement, String> {
            let frames = live.cam.start(&cfg).map_err(|e| e.to_string())?;
            let geom = live.cam.geometry().ok_or("no stream geometry")?;
            let timeout = geom.frame_timeout();
            self.shared.publish_frame_timeout(timeout, true);
            for _ in 0..SETTLE_FRAMES {
                frames.recv_timeout(timeout).map_err(|e| e.to_string())?;
            }
            let n = spec.frames.max(1);
            let (w, h) = (geom.resolution.width, geom.resolution.height);
            let mut sum = vec![0.0; w as usize * h as usize];
            for _ in 0..n {
                let f = frames.recv_timeout(timeout).map_err(|e| e.to_string())?;
                if (f.width, f.height) != (w, h) {
                    return Err("frame dimensions do not match stream geometry".into());
                }
                accumulate_calibration(&mut sum, &f)?;
            }
            sum.iter_mut().for_each(|v| *v /= n as f32);
            Ok(Measurement { width: w, height: h, pattern, mean: sum, exposure_us: geom.exposure_us, frames: n })
        })();
        // Restore the normal stream whatever happened.
        match live.cam.start(&self.settings.stream_config(&gains)) {
            Ok(frames) => {
                live.frames = frames;
                live.last_frame = Instant::now();
                live.retain_timeout_until = None;
                self.shared.publish_frame_timeout(live.cam.geometry().unwrap().frame_timeout(), true);
                self.ae_cooldown = SETTLE_FRAMES;
                self.set_status(Status::Streaming);
            }
            Err(e) => self.disconnect(e.to_string()),
        }
        r
    }
}

fn best_raw_mode(model: &Model) -> loupecam::PixelMode {
    if model.max_bit_depth >= 12 { loupecam::PixelMode::Raw12 } else { loupecam::PixelMode::Raw8 }
}

/// Keep calibration in its existing 12-bit units. Eight-bit input contributes
/// multiples of 16; normalisation does not add precision to the source samples.
fn accumulate_calibration(sum: &mut [f32], frame: &RawFrame) -> Result<(), String> {
    let bits = frame.format.bits();
    if !(1..=16).contains(&bits)
        || sum.len() != frame.width as usize * frame.height as usize
        || frame.data.len() != sum.len() * frame.format.bytes_per_sample()
    {
        return Err("invalid raw frame during calibration".into());
    }
    let scale = 2f32.powi(12 - i32::from(bits));
    match frame.format {
        loupecam::SampleFormat::U8 => {
            for (acc, &sample) in sum.iter_mut().zip(&frame.data) {
                *acc += f32::from(sample) * scale;
            }
        }
        loupecam::SampleFormat::U16 { .. } => {
            for (acc, sample) in sum.iter_mut().zip(frame.data.as_chunks::<2>().0) {
                *acc += f32::from(u16::from_le_bytes(*sample)) * scale;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loupecam::protocol::model::{MU1803, MU1803_HS};
    use loupecam::{BayerPattern, PixelMode, SampleFormat};

    fn simulated_actor(settings: Settings) -> Actor {
        let shared = Arc::new(Shared {
            state: watch::Sender::new(State { status: Status::Searching(None), device: None, settings: settings.clone() }),
            stats: watch::Sender::new(LiveStats::default()),
            frame: watch::Sender::new(None),
            calibration: watch::Sender::new(Arc::new(Calibration::default())),
            frame_timeout: watch::Sender::new(DEFAULT_FRAME_TIMEOUT),
        });
        let (_, rx) = mpsc::channel();
        Actor::new(shared, rx, settings, Source::Simulated)
    }

    #[test]
    fn full_resolution_capture_keeps_its_exposure_after_preview_restore() {
        use loupecam::protocol::sensor::ar1820;

        let settings = Settings {
            size_index: 2,
            bit_depth: 8,
            speed: 0,
            exposure_us: 12_300,
            auto_exposure: false,
            roi: Some(crate::settings::RoiSetting { x: 0, y: 0, width: 16, height: 16 }),
            anti_flicker: crate::settings::AntiFlicker::Off,
            ..Settings::default()
        };
        let mut actor = simulated_actor(settings.clone());
        actor.connect().unwrap();
        let preview_exposure = actor.live.as_ref().unwrap().cam.geometry().unwrap().exposure_us;
        let preview_config = actor.live.as_ref().unwrap().cam.config().unwrap().clone();
        let llp = ar1820::SIZES[0].line_length(settings.speed, true);
        let capture_exposure = ar1820::lines_to_us(ar1820::exposure_lines(settings.exposure_us, llp), llp);
        assert_ne!(preview_exposure, capture_exposure, "exercise different line quantisation");

        let mut starts = Vec::new();
        let captured = actor.capture_with_start(true, |cam, cfg| {
            starts.push(cfg.clone());
            if cfg.size_index == 0 {
                // Keep the real timing and receive path without rendering an 18 MP scene.
                // ROI changes image dimensions, not the simulator's exposure quantisation.
                let mut fixture = cfg.clone();
                fixture.roi = preview_config.roi;
                cam.start(&fixture)
            } else {
                cam.start(cfg)
            }
        }).unwrap();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0].size_index, 0);
        assert_eq!(starts[0].pixel_mode, PixelMode::Raw12);
        assert_eq!(starts[0].roi, None);
        assert_eq!(starts[0].exposure_us, settings.exposure_us);
        assert_eq!(starts[1], preview_config);
        assert_eq!(captured.exposure_us, capture_exposure);
        assert_eq!(captured.frame.size_index, 0);
        assert_eq!(captured.frame.raw.format, SampleFormat::U16 { bits: 12 });
        let restored = actor.live.as_ref().unwrap().cam.geometry().unwrap();
        assert_eq!(restored.exposure_us, preview_exposure);
        assert_eq!(restored.format, SampleFormat::U8);
        assert_eq!(actor.live.as_ref().unwrap().cam.config(), Some(&preview_config));
    }

    #[test]
    fn timing_changes_publish_before_frames_and_retain_in_flight_exposures() {
        let settings = Settings {
            size_index: 2,
            speed: 0,
            exposure_us: 1_000,
            auto_exposure: false,
            roi: Some(crate::settings::RoiSetting { x: 0, y: 0, width: 16, height: 16 }),
            ..Settings::default()
        };
        let mut actor = simulated_actor(settings);
        let mut timeout = actor.shared.frame_timeout.subscribe();
        actor.connect().unwrap();
        assert!(timeout.has_changed().unwrap(), "publish the stream start before its first frame");
        assert_eq!(*timeout.borrow_and_update(), DEFAULT_FRAME_TIMEOUT);
        assert!(actor.shared.frame.borrow().is_none());
        // Geometry setters still work with the simulator paused; no long sleeps
        // or hardware are needed to check publication and transition handling.
        actor.live.as_mut().unwrap().cam.stop().unwrap();

        let mut next = actor.settings.clone();
        next.exposure_us = 6_000_000;
        actor.apply(next).unwrap();
        let actual = actor.live.as_ref().unwrap().cam.geometry().unwrap();
        let long_timeout = actual.frame_timeout();
        assert!(long_timeout > DEFAULT_FRAME_TIMEOUT);
        assert!(long_timeout < Duration::from_secs(20), "use the clamped hardware exposure");
        assert_eq!(*timeout.borrow_and_update(), long_timeout);
        assert!(actor.shared.frame.borrow().is_none());

        let mut next = actor.settings.clone();
        next.exposure_us = 1_000;
        actor.apply(next).unwrap();
        assert_eq!(*timeout.borrow(), long_timeout, "the older long exposure may still be in flight");
        assert!(!timeout.has_changed().unwrap(), "identical budgets must not extend snapshot waits");
        actor.on_frame(raw(SampleFormat::U8, vec![32; 4]));
        assert_eq!(*timeout.borrow(), long_timeout, "a queued old frame is not a freshness boundary");
        let grace = actor.live.as_ref().unwrap().retain_timeout_until;
        let mut next = actor.settings.clone();
        next.gain = 2.0;
        actor.apply(next).unwrap();
        assert_eq!(actor.live.as_ref().unwrap().retain_timeout_until, grace, "unrelated edits must not prolong grace");
        actor.live.as_mut().unwrap().retain_timeout_until = Some(Instant::now());
        actor.on_frame(raw(SampleFormat::U8, vec![32; 4]));
        assert_eq!(*timeout.borrow_and_update(), DEFAULT_FRAME_TIMEOUT);

        actor.shared.publish_frame_timeout(long_timeout, false);
        let mut next = actor.settings.clone();
        next.size_index = 1;
        actor.apply(next).unwrap();
        assert_eq!(*timeout.borrow_and_update(), DEFAULT_FRAME_TIMEOUT, "a restart cancels the old exposure");
        assert!(actor.live.as_ref().unwrap().retain_timeout_until.is_none());
        actor.disconnect("test disconnect".into());
        assert_eq!(*timeout.borrow_and_update(), DEFAULT_FRAME_TIMEOUT);
        actor.connect().unwrap();
        assert!(timeout.has_changed().unwrap(), "reconnect refreshes the deadline even with the same budget");
    }

    fn raw(format: SampleFormat, data: Vec<u8>) -> RawFrame {
        RawFrame { width: 2, height: 2, format, data, trailer: Default::default() }
    }

    #[test]
    fn stills_and_calibration_respect_native_bit_depth() {
        assert_eq!(best_raw_mode(&MU1803), PixelMode::Raw8);
        assert_eq!(best_raw_mode(&MU1803_HS), PixelMode::Raw12);
    }

    #[test]
    fn raw8_calibration_retains_existing_units_and_clipping_detection() {
        let frame = raw(SampleFormat::U8, vec![0, 1, 128, 255]);
        let mut sum = vec![0.0; 4];
        accumulate_calibration(&mut sum, &frame).unwrap();
        assert_eq!(sum, [0.0, 16.0, 2048.0, 4080.0]);
        let measurement = Measurement {
            width: 2, height: 2, pattern: BayerPattern::Rggb,
            mean: sum, exposure_us: 1000.0, frames: 1,
        };
        assert_eq!(measurement.clipped(), 0.25);

        let frame12 = raw(SampleFormat::U16 { bits: 12 },
            [0u16, 16, 2048, 4080].into_iter().flat_map(u16::to_le_bytes).collect());
        let mut sum12 = vec![0.0; 4];
        accumulate_calibration(&mut sum12, &frame12).unwrap();
        assert_eq!(measurement.mean, sum12);
    }

    #[test]
    fn invalid_calibration_frame_does_not_partially_accumulate() {
        let frame = raw(SampleFormat::U8, vec![1, 2, 3]);
        let mut sum = vec![10.0; 4];
        assert!(accumulate_calibration(&mut sum, &frame).is_err());
        assert_eq!(sum, [10.0; 4]);
    }
}
