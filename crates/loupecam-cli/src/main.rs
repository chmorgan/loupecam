use loupecam::{Camera, Gain, PixelMode, RawFrame, Roi, SampleFormat, StreamConfig};
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "loupecam", version, about = "Native tool for AmScope / ToupTek USB3 microscope cameras")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List connected cameras.
    List,
    /// Open the camera and print its identity.
    Info,
    /// Stream for a while and report frame statistics.
    Stream {
        #[command(flatten)]
        opts: StreamOpts,
        /// Minimum acquisition window in seconds; an in-progress frame may finish later.
        #[arg(long, default_value_t = 5.0)]
        seconds: f64,
    },
    /// Run the network service: HTTP/WebSocket API, MJPEG stream, optional web UI.
    Serve(ServeArgs),
    /// Show or change who may use `loupecam serve`. Edits the server's `auth.json`; a
    /// running server picks changes up within a second.
    Access {
        /// The server's config directory [default: LOUPECAM_CONFIG_DIR, or this user's,
        /// e.g. ~/.config/loupecam]. The Linux service's is
        /// /var/lib/loupecam/config/loupecam.
        #[arg(long, env = "LOUPECAM_CONFIG_DIR", global = true)]
        config_dir: Option<PathBuf>,
        #[command(subcommand)]
        cmd: AccessCmd,
    },
    /// Fullscreen touch UI for a server, on a display attached to this machine.
    #[cfg(feature = "kiosk")]
    Kiosk(KioskArgs),
    /// Find LoupeCam servers on the local network (mDNS / DNS-SD).
    Discover {
        /// Seconds to listen for answers.
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
    /// Check for a new release and install it (verified against the release signing key).
    Update {
        /// Only report whether an update is available.
        #[arg(long)]
        check: bool,
        /// Install without asking.
        #[arg(short, long)]
        yes: bool,
    },
    /// Capture frames: .png/.tif/.jpg are developed images; .pgm (or --raw) is undeveloped sensor data.
    Snap {
        #[command(flatten)]
        opts: StreamOpts,
        /// Output path. With --count > 1, `{n}` is replaced by the frame number.
        #[arg(short, long, default_value = "snap.pgm")]
        out: PathBuf,
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Frames to discard first (lets exposure settle).
        #[arg(long, default_value_t = 6)]
        skip: u32,
        #[command(flatten)]
        develop: DevelopOpts,
    },
}

#[cfg(feature = "kiosk")]
#[derive(Args, Debug)]
struct KioskArgs {
    /// The server to show.
    #[arg(long, env = "LOUPECAM_SERVER", default_value = "http://127.0.0.1:8080")]
    server: String,
    /// The key to use with the server: LOUPECAM_KIOSK_KEY (which `install.sh --kiosk`
    /// sets up), else LOUPECAM_TOKEN.
    #[arg(long, env = "LOUPECAM_KIOSK_KEY", hide_env_values = true)]
    token: Option<String>,
    /// The server's display token, if casting needs one. The browser showing casts only
    /// ever gets this one, never --token.
    #[arg(long, env = "LOUPECAM_DISPLAY_TOKEN", hide_env_values = true)]
    display_token: Option<String>,
    /// What the screen shows when nothing is cast: the native UI, or the full web UI in
    /// a browser (cage + Chromium).
    #[arg(long, env = "LOUPECAM_KIOSK_HOME", value_enum, default_value_t = KioskHome::Native)]
    home: KioskHome,
    /// Command for the browser, instead of `cage -d -- chromium --kiosk …`. `{url}` and
    /// `{profile}` are substituted.
    #[arg(long, env = "LOUPECAM_KIOSK_BROWSER")]
    browser_command: Option<String>,
    /// Profile directory for the home browser (--home browser).
    #[arg(long, env = "LOUPECAM_KIOSK_BROWSER_PROFILE")]
    browser_profile: Option<PathBuf>,
    /// Rotate the UI clockwise (0, 90, 180 or 270) to match how the display is mounted.
    #[arg(long, env = "LOUPECAM_KIOSK_ROTATE", default_value_t = 0)]
    rotate: u16,
    /// Turn the backlight off after this many minutes without a touch (0 = never).
    #[arg(long, env = "LOUPECAM_KIOSK_SLEEP", default_value_t = 0.0)]
    sleep_after: f64,
    /// Show the UI in a desktop window of this size (WIDTHxHEIGHT) instead of on the
    /// display hardware. For development; needs a build with `kiosk-window`.
    #[arg(long, value_name = "WxH", value_parser = parse_size, num_args = 0..=1, default_missing_value = "800x480")]
    window: Option<(u32, u32)>,
}

#[cfg(feature = "kiosk")]
#[derive(Debug, Clone, Copy, ValueEnum)]
enum KioskHome {
    Native,
    Browser,
}

#[cfg(feature = "kiosk")]
fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WIDTHxHEIGHT")?;
    Ok((w.trim().parse().map_err(|_| "bad width")?, h.trim().parse().map_err(|_| "bad height")?))
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// Address to listen on. Use 0.0.0.0:8080 to expose on the network.
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: std::net::SocketAddr,
    /// A key with full access (Bearer header, ?token=, or cookie). Usually unnecessary:
    /// a server on the network runs first-run setup in the browser, which chooses how
    /// it's secured (see `loupecam access`).
    #[arg(long, env = "LOUPECAM_TOKEN")]
    token: Option<String>,
    /// Make first-run setup ask for a code, so only someone who can see this server's
    /// output can do it. Give the code, or leave it out for a random one (printed at
    /// startup). Without this, the first browser to connect runs setup.
    #[arg(long, env = "LOUPECAM_SETUP_CODE", num_args = 0..=1, default_missing_value = "", value_name = "CODE")]
    setup_code: Option<String>,
    /// An operator key for the kiosk on this machine's display. It works at every
    /// access level, and doesn't replace setup the way --token does.
    #[arg(long, env = "LOUPECAM_KIOSK_KEY", hide_env_values = true)]
    kiosk_key: Option<String>,
    /// Require this token (or --token) to cast content to the display. Without it,
    /// anyone who can reach the server can cast (it grants nothing else).
    #[arg(long, env = "LOUPECAM_DISPLAY_TOKEN")]
    display_token: Option<String>,
    /// Serve the web UI: "embedded" (if built with the embed-ui feature) or a
    /// directory containing the built UI.
    #[arg(long)]
    web_ui: Option<String>,
    /// Directory for saved captures.
    #[arg(long)]
    captures: Option<PathBuf>,
    /// Where a USB stick for captures appears (the `storage.usb` setting chooses whether
    /// to use it) [default on Linux: /media/loupecam/usb, where the packaging automounts
    /// sticks]. `none` to disable.
    #[arg(long, env = "LOUPECAM_USB_DIR")]
    usb_dir: Option<String>,
    /// Don't load or save settings.
    #[arg(long)]
    no_persist: bool,
    /// Never check for updates (automatic installation is otherwise controlled by the
    /// `updates.autoInstall` setting, off by default).
    #[arg(long)]
    no_update_check: bool,
    /// Don't announce the server on the local network (mDNS / DNS-SD). Announcing
    /// only happens when listening beyond loopback.
    #[arg(long)]
    no_mdns: bool,
    /// Name to announce on the network [default: "LoupeCam on <hostname>"].
    #[arg(long)]
    mdns_name: Option<String>,
    /// Use a simulated camera (a synthetic moving specimen) instead of a USB one, for
    /// development without hardware.
    #[arg(long, hide = true)]
    simulate_camera: bool,
}

/// How to turn the mosaic into an image (for .png/.jpg/.tif outputs).
#[derive(Args, Clone)]
struct DevelopOpts {
    #[arg(long, value_enum, default_value_t = DemosaicArg::Mhc)]
    demosaic: DemosaicArg,
    /// White balance gains r,g,b. Default: the vendor's daylight preset.
    #[arg(long, value_parser = parse_f32x3, conflicts_with = "awb")]
    wb: Option<[f32; 3]>,
    /// Grey-world auto white balance (neutralises the scene's average colour).
    #[arg(long)]
    awb: bool,
    /// Skip colour correction (identity matrix).
    #[arg(long)]
    no_ccm: bool,
    /// Write 16 bits per channel (PNG/TIFF).
    #[arg(long)]
    sixteen: bool,
    /// Write the undeveloped mosaic as 16-bit greyscale TIFF instead.
    #[arg(long)]
    raw: bool,
    #[arg(long, default_value_t = 92)]
    jpeg_quality: u8,
}

#[derive(Copy, Clone, ValueEnum)]
enum DemosaicArg {
    Superpixel,
    Bilinear,
    Mhc,
}

fn parse_f32x3(s: &str) -> Result<[f32; 3], String> {
    let v: Vec<f32> = s.split(',').map(|p| p.trim().parse().map_err(|e| format!("{p}: {e}"))).collect::<Result<_, _>>()?;
    v.try_into().map_err(|_| "expected r,g,b".to_string())
}

#[derive(Args, Clone)]
struct StreamOpts {
    /// Resolution index (0 = largest).
    #[arg(short, long, default_value_t = 2)]
    size: usize,
    #[arg(short, long, value_enum, default_value_t = Mode::Raw8)]
    mode: Mode,
    /// Exposure in microseconds.
    #[arg(short, long, default_value_t = 20000)]
    exposure: u32,
    /// Total gain multiplier (1.0 = unity).
    #[arg(short, long, default_value_t = 1.0)]
    gain: f32,
    /// Readout speed 0 (slowest) ..= 3 (fastest).
    #[arg(long, default_value_t = 3)]
    speed: u8,
    #[arg(long)]
    binning: bool,
    /// Region of interest: x,y,width,height.
    #[arg(long, value_parser = parse_roi)]
    roi: Option<Roi>,
    /// FPGA test pattern (3, 5, 7, 9).
    #[arg(long, default_value_t = 0)]
    test_pattern: u8,
    /// Write a sensor register after starting, `ADDR=VALUE` (hex with 0x or decimal).
    /// Repeatable. For experimentation.
    #[arg(long = "sensor-reg", value_parser = parse_reg)]
    sensor_regs: Vec<(u16, u16)>,
    /// Write an FPGA register after starting, `ADDR=VALUE`. Repeatable.
    #[arg(long = "fpga-reg", value_parser = parse_reg)]
    fpga_regs: Vec<(u16, u16)>,
}

fn parse_num(s: &str) -> Result<u16, String> {
    let s = s.trim();
    match s.strip_prefix("0x") {
        Some(h) => u16::from_str_radix(h, 16),
        None => s.parse(),
    }
    .map_err(|e| format!("{s}: {e}"))
}

fn parse_reg(s: &str) -> Result<(u16, u16), String> {
    let (a, v) = s.split_once('=').ok_or("expected ADDR=VALUE")?;
    Ok((parse_num(a)?, parse_num(v)?))
}

/// Start streaming with `opts`, then apply any raw register writes.
fn start(cam: &mut Camera, opts: &StreamOpts) -> Result<loupecam::FrameReceiver> {
    let rx = cam.start(&opts.config()?)?;
    for &(a, v) in &opts.sensor_regs {
        cam.write_sensor(a, v)?;
    }
    for &(a, v) in &opts.fpga_regs {
        cam.write_fpga(u8::try_from(a).context("FPGA register must be < 0x100")?, v)?;
    }
    Ok(rx)
}

#[derive(Copy, Clone, ValueEnum)]
enum Mode {
    Raw8,
    Raw12,
    Processed8,
}

fn parse_roi(s: &str) -> Result<Roi, String> {
    let v: Vec<u16> = s.split(',').map(|p| p.trim().parse().map_err(|e| format!("{p}: {e}"))).collect::<Result<_, _>>()?;
    match v[..] {
        [x, y, width, height] => Ok(Roi { x, y, width, height }),
        _ => Err("expected x,y,width,height".into()),
    }
}

impl StreamOpts {
    fn config(&self) -> Result<StreamConfig> {
        let mode = match self.mode {
            Mode::Raw8 => PixelMode::Raw8,
            Mode::Raw12 => PixelMode::Raw12,
            Mode::Processed8 => PixelMode::Processed8,
        };
        let mut c = StreamConfig::new(self.size, mode);
        c.exposure_us = self.exposure;
        c.gain = Gain::for_multiplier(self.gain)?;
        c.speed = self.speed;
        c.binning = self.binning;
        c.roi = self.roi;
        c.test_pattern = self.test_pattern;
        Ok(c)
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,loupecam=info,loupecam_server=info,loupecam_kiosk=info".into()))
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().cmd {
        Cmd::List => {
            let devs = loupecam::list()?;
            if devs.is_empty() {
                println!("no supported cameras found");
            }
            for d in devs {
                println!("{}  bus {} port {:?}  ({})", d.model.name, d.bus, d.port_chain, d.id);
            }
        }
        Cmd::Info => {
            let cam = Camera::open_first()?;
            let i = cam.info();
            println!("model           {}", i.model.name);
            println!("serial          {}", i.serial);
            if let Some((y, m, d)) = i.production_date {
                println!("produced        {y:04}-{m:02}-{d:02}");
            }
            println!("firmware        {}", i.firmware_version);
            println!("hardware        {}", i.hardware_version);
            println!("fpga            {}.{}", i.fpga_version.0, i.fpga_version.1);
            println!("sensor id       {:#06x} ({:?})", i.sensor_id, i.model.sensor);
            println!("pixel size      {} µm", i.model.pixel_size_um);
            for (n, r) in i.model.resolutions.iter().enumerate() {
                println!("size {n}          {r}");
            }
            println!("factory data    {} bytes (header {:02x?})", i.factory.payload.len(), i.factory.header);
        }
        Cmd::Stream { opts, seconds } => {
            let mut cam = Camera::open_first()?;
            let rx = start(&mut cam, &opts)?;
            let geom = cam.geometry().unwrap();
            eprintln!(
                "streaming {} {:?}, exposure {:.1} µs, sensor max {:.1} fps",
                geom.resolution,
                geom.format,
                geom.exposure_us,
                geom.max_fps(0)
            );
            let t0 = Instant::now();
            let mut n = 0u32;
            let mut first = None;
            // Startup can discard partial frames; slow USB2 modes and long
            // exposures need more than a fixed two-second wait.
            let frame_wait = geom.frame_timeout();
            while t0.elapsed().as_secs_f64() < seconds {
                match rx.recv_timeout(frame_wait) {
                    Ok(f) => {
                        n += 1;
                        first.get_or_insert_with(|| t0.elapsed());
                        if n % 10 == 1 {
                            let mean = mean(&f);
                            eprintln!(
                                "frame seq {:>5}  mean {:7.2}  stats {:?}",
                                f.trailer.sequence, mean, f.trailer.stats[0]
                            );
                        }
                    }
                    Err(e) => bail!("{e} after {n} frames"),
                }
            }
            let elapsed = t0.elapsed();
            let st = cam.stats().unwrap();
            cam.stop()?;
            println!("{}", stream_summary(n, elapsed, first, &st));
        }
        Cmd::Serve(args) => serve(args)?,
        Cmd::Access { config_dir, cmd } => access(config_dir, cmd)?,
        #[cfg(feature = "kiosk")]
        Cmd::Kiosk(a) => loupecam_kiosk::run(loupecam_kiosk::Options {
            server: a.server,
            token: a.token.filter(|t| !t.is_empty()).or_else(|| std::env::var("LOUPECAM_TOKEN").ok().filter(|t| !t.is_empty())),
            display_token: a.display_token,
            home: match a.home {
                KioskHome::Native => loupecam_kiosk::Home::Native,
                KioskHome::Browser => loupecam_kiosk::Home::Browser,
            },
            browser_command: a.browser_command,
            browser_profile: a.browser_profile,
            rotation: a.rotate,
            window: a.window,
            sleep_after: (a.sleep_after > 0.0).then(|| Duration::from_secs_f64(a.sleep_after * 60.0)),
        })?,
        Cmd::Discover { seconds } => discover(Duration::from_secs_f64(seconds))?,
        Cmd::Update { check, yes } => update(check, yes)?,
        Cmd::Snap { opts, out, count, skip, develop } => {
            let mut cam = Camera::open_first()?;
            let rx = start(&mut cam, &opts)?;
            let frame_wait = cam.geometry().unwrap().frame_timeout();
            for _ in 0..skip {
                rx.recv_timeout(frame_wait)?;
            }
            for n in 0..count {
                let f = rx.recv_timeout(frame_wait)?;
                let path = if count > 1 {
                    PathBuf::from(out.to_string_lossy().replace("{n}", &n.to_string()))
                } else {
                    out.clone()
                };
                save(&path, &f, cam.model(), &develop).with_context(|| format!("writing {}", path.display()))?;
                println!("{} ({}x{}, seq {}, mean {:.2})", path.display(), f.width, f.height, f.trailer.sequence, mean(&f));
            }
            cam.stop()?;
        }
    }
    Ok(())
}

fn stream_summary(frames: u32, elapsed: Duration, first: Option<Duration>, stats: &loupecam::StreamStats) -> String {
    let seconds = elapsed.as_secs_f64();
    let megabytes_per_second = if elapsed.is_zero() { 0.0 } else { stats.bytes as f64 / seconds / 1e6 };
    format!(
        "{frames} frames in {seconds:.1} s (first after {:.0} ms); rate {:.1} fps; dropped {}, discarded {}, gaps {}, errors {}, {megabytes_per_second:.1} MB/s",
        first.unwrap_or_default().as_secs_f64() * 1e3,
        stats.fps,
        stats.dropped,
        stats.discarded,
        stats.sequence_gaps,
        stats.transfer_errors,
    )
}

fn mean(f: &RawFrame) -> f64 {
    match f.format {
        SampleFormat::U8 => f.data.iter().map(|&b| b as u64).sum::<u64>() as f64 / f.data.len() as f64,
        SampleFormat::U16 { .. } => {
            let n = f.data.len() / 2;
            f.data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]]) as u64).sum::<u64>() as f64 / n as f64
        }
    }
}

fn update(check_only: bool, yes: bool) -> Result<()> {
    println!("loupecam {} ({})", loupecam_update::current_version(), loupecam_update::TARGET);
    let Some(rel) = loupecam_update::check()? else {
        println!("up to date");
        return Ok(());
    };
    println!("version {} is available: {}", rel.version, rel.url);
    if check_only {
        return Ok(());
    }
    if !rel.installable {
        bail!("release {} has no build for {}", rel.version, loupecam_update::TARGET);
    }
    if !yes {
        eprint!("install it? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Ok(());
        }
    }
    loupecam_update::install(&rel)?;
    println!("updated to {}", rel.version);
    Ok(())
}

fn discover(timeout: Duration) -> Result<()> {
    let found = loupecam_server::mdns::discover(timeout)?;
    if found.is_empty() {
        println!("no LoupeCam servers found");
    }
    for f in found {
        let txt = |k: &str| f.txt.get(k).map(String::as_str);
        let camera = match (txt("model"), txt("serial")) {
            (Some(m), Some(s)) => format!("{m} (serial {s})"),
            (Some(m), None) => m.to_string(),
            _ => "no camera connected".into(),
        };
        println!("{}: {camera}", f.name);
        println!("  version {}, {}", txt("version").unwrap_or("?"), match txt("auth") {
                Some("none") => "open",
                Some("password") => "password required",
                Some("token") => "token required",
                Some("setup") => "first-run setup not done",
                _ => "access unknown",
            });
        for url in f.urls() {
            println!("  {url}");
        }
    }
    Ok(())
}

fn serve(a: ServeArgs) -> Result<()> {
    use loupecam_server::{Config, Server, WebUi};
    let web = match a.web_ui.as_deref() {
        None => WebUi::Disabled,
        #[cfg(feature = "embed-ui")]
        Some("embedded") => WebUi::Embedded,
        #[cfg(not(feature = "embed-ui"))]
        Some("embedded") => bail!("this build has no embedded UI; pass the UI directory instead"),
        Some(dir) => WebUi::Dir(PathBuf::from(dir)),
    };
    let setup_code = a.setup_code.map(|c| if c.trim().is_empty() { loupecam_server::auth::random_setup_code() } else { c });
    let cfg = Config {
        listen: a.listen,
        token: a.token,
        auth_file: if a.no_persist { None } else { Config::default_auth_file() },
        setup_code,
        kiosk_key: a.kiosk_key,
        display_token: a.display_token,
        web,
        captures_dir: a.captures.unwrap_or_else(Config::default_captures_dir),
        usb_dir: match a.usb_dir.as_deref() {
            None => Config::default_usb_dir(),
            Some("" | "none") => None,
            Some(d) => Some(PathBuf::from(d)),
        },
        settings_file: if a.no_persist { None } else { Config::default_settings_file() },
        self_update: !a.no_update_check,
        announce: (!a.no_mdns).then_some(loupecam_server::mdns::Announce { name: a.mdns_name }),
        simulate_camera: a.simulate_camera,
    };
    let rt = tokio::runtime::Runtime::new()?;
    let restart = rt.block_on(async move {
        let captures_dir = cfg.captures_dir.clone();
        let server = Server::start(cfg).await?;
        println!("loupecam serving on http://{} (captures in {})", server.addr, captures_dir.display());
        let restart = tokio::select! {
            r = tokio::signal::ctrl_c() => { r?; false }
            () = server.restart_requested() => true,
        };
        println!("{}", if restart { "update installed; restarting" } else { "shutting down" });
        server.stop().await?;
        anyhow::Ok(restart)
    })?;
    drop(rt);
    if restart {
        // Only returns on failure.
        return Err(loupecam_update::restart().into());
    }
    Ok(())
}

#[derive(Subcommand)]
enum AccessCmd {
    /// Show the access levels and API keys.
    Show,
    /// Forget all access settings, logins and API keys. The next browser to connect
    /// runs first-run setup again (the way back in after a lost password).
    Reset {
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Set the access levels, even when the configuration is locked. Asks for any
    /// password the levels need (Enter keeps the current one).
    Set {
        /// Who may view and operate the camera.
        #[arg(long, value_enum)]
        access: AccessArg,
        /// Who may change the configuration.
        #[arg(long, value_enum)]
        config: ConfigArg,
    },
    /// List API keys.
    Keys,
    /// Create an API key, for clients that can't log in (Home Assistant, scripts, a kiosk).
    CreateKey {
        #[arg(long)]
        name: String,
        #[arg(long, value_enum, default_value_t = RoleArg::Operate)]
        role: RoleArg,
    },
    /// Revoke an API key (by id, see `loupecam access keys`).
    DeleteKey { id: String },
}

#[derive(Copy, Clone, ValueEnum)]
enum AccessArg {
    /// Anyone who can reach the server.
    Open,
    /// Only with the access (or admin) password.
    Password,
}

#[derive(Copy, Clone, ValueEnum)]
enum ConfigArg {
    /// Anyone with access.
    Open,
    /// Only with the admin password.
    Password,
    /// Not over the network at all; only with `loupecam access` here.
    Locked,
}

#[derive(Copy, Clone, ValueEnum)]
enum RoleArg {
    View,
    Operate,
    Admin,
}

fn access(config_dir: Option<PathBuf>, cmd: AccessCmd) -> Result<()> {
    use loupecam_server::auth::{self, Auth};
    let dir = config_dir.or_else(loupecam_server::config_dir).context("no config directory; pass --config-dir")?;
    let file = dir.join("auth.json");
    let a = Auth::new(Some(file.clone()), true, None, None);
    match cmd {
        AccessCmd::Show => {
            let info = a.info(&a.resolve(&Default::default()));
            println!("{}", file.display());
            if info.setup == auth::SetupState::Required {
                println!("not set up: the next browser to connect runs first-run setup");
                return Ok(());
            }
            println!("access: {}", info.access);
            println!("config: {}", format!("{:?}", info.config).to_lowercase());
            print_keys(&a.keys());
        }
        AccessCmd::Reset { yes } => {
            if !file.exists() {
                println!("{} doesn't exist: nothing to reset", file.display());
                return Ok(());
            }
            if !yes && !confirm(&format!("Forget all access settings, logins and API keys in {}?", file.display()))? {
                return Ok(());
            }
            std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
            println!("Access reset. The next browser to connect to the server runs first-run setup.");
        }
        AccessCmd::Set { access, config } => {
            let current = a.info(&a.resolve(&Default::default()));
            let configured = current.setup == auth::SetupState::Done;
            let mut levels = auth::Levels {
                access: match access {
                    AccessArg::Open => auth::Access::Open,
                    AccessArg::Password => auth::Access::Password,
                },
                config: match config {
                    ConfigArg::Open => auth::ConfigLock::Open,
                    ConfigArg::Password => auth::ConfigLock::Password,
                    ConfigArg::Locked => auth::ConfigLock::Locked,
                },
                access_password: None,
                admin_password: None,
            };
            if levels.access == auth::Access::Password {
                levels.access_password = Some(rpassword::prompt_password(prompt("Access password", configured && current.access == "password"))?);
            }
            if levels.config == auth::ConfigLock::Password {
                levels.admin_password = Some(rpassword::prompt_password(prompt("Admin password", configured && current.config == auth::ConfigLock::Password))?);
            }
            a.change_local(levels)?;
            println!("Saved. A running server picks this up within a second; everyone has to log in again.");
        }
        AccessCmd::Keys => print_keys(&a.keys()),
        AccessCmd::CreateKey { name, role } => {
            let role = match role {
                RoleArg::View => auth::Role::View,
                RoleArg::Operate => auth::Role::Operate,
                RoleArg::Admin => auth::Role::Admin,
            };
            let (key, info) = a.create_key(&name, role)?;
            eprintln!("Created key {} ({:?}) \"{}\". It isn't shown again:", info.id, info.role, info.name);
            println!("{key}");
        }
        AccessCmd::DeleteKey { id } => {
            a.delete_key(&id)?;
            println!("Key {id} revoked.");
        }
    }
    Ok(())
}

fn prompt(what: &str, can_keep: bool) -> String {
    if can_keep { format!("{what} (Enter keeps the current one): ") } else { format!("{what}: ") }
}

fn print_keys(keys: &[loupecam_server::auth::KeyInfo]) {
    if keys.is_empty() {
        println!("no API keys");
    }
    for k in keys {
        let used = k.last_used.map_or("never used".to_string(), |t| format!("last used {}", timestamp(t)));
        println!("key {}  {:<8} {}  (created {}, {used})", k.id, format!("{:?}", k.role).to_lowercase(), k.name, timestamp(k.created));
    }
}

fn timestamp(unix: i64) -> String {
    jiff::Timestamp::from_second(unix).map_or_else(|_| unix.to_string(), |t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
}

fn confirm(question: &str) -> Result<bool> {
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// The vendor software's default white balance (colour temperature 6503 K, tint 1000).
fn save(path: &std::path::Path, f: &RawFrame, model: &loupecam::Model, d: &DevelopOpts) -> Result<()> {
    use loupecam_isp::encode::{self, Format};
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "pgm" {
        return write_pgm(path, f);
    }
    if d.raw {
        std::fs::write(path, encode::raw_tiff(f)?)?;
        return Ok(());
    }
    let format = match ext.as_str() {
        "png" => Format::Png,
        "tif" | "tiff" => Format::Tiff,
        "jpg" | "jpeg" => Format::Jpeg { quality: d.jpeg_quality },
        _ => bail!("unknown output extension {ext:?} (use .pgm, .png, .tif or .jpg)"),
    };
    let loupecam::ColorFilter::Bayer(pattern) = model.color else { bail!("monochrome sensors not supported yet") };
    let mut p = loupecam_isp::DevelopParams::for_model(model);
    p.demosaic = match d.demosaic {
        DemosaicArg::Superpixel => loupecam_isp::Demosaic::Superpixel,
        DemosaicArg::Bilinear => loupecam_isp::Demosaic::Bilinear,
        DemosaicArg::Mhc => loupecam_isp::Demosaic::Mhc,
    };
    if d.awb {
        p.wb = loupecam_isp::auto::grey_world(&loupecam_isp::stats::compute(f, pattern, None, 4, [1.0; 3]));
    } else if let Some(wb) = d.wb {
        p.wb = wb;
    }
    if d.no_ccm {
        p.ccm = loupecam_isp::IDENTITY;
    }
    let t = Instant::now();
    let bytes = if d.sixteen {
        let img = loupecam_isp::develop16(f, &p);
        let dt = t.elapsed();
        let b = encode::encode16(&img, format)?;
        eprintln!("developed in {:.0} ms, encoded in {:.0} ms (wb {:.2?})", dt.as_secs_f64() * 1e3, (t.elapsed() - dt).as_secs_f64() * 1e3, p.wb);
        b
    } else {
        let img = loupecam_isp::develop(f, &p);
        let dt = t.elapsed();
        let b = encode::encode8(&img, format)?;
        eprintln!("developed in {:.0} ms, encoded in {:.0} ms (wb {:.2?})", dt.as_secs_f64() * 1e3, (t.elapsed() - dt).as_secs_f64() * 1e3, p.wb);
        b
    };
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Netpbm greyscale: P5 with maxval 255 (8-bit) or 4095 (12-bit, big-endian samples).
fn write_pgm(path: &std::path::Path, f: &RawFrame) -> Result<()> {
    let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
    match f.format {
        SampleFormat::U8 => {
            write!(w, "P5\n{} {}\n255\n", f.width, f.height)?;
            w.write_all(&f.data)?;
        }
        SampleFormat::U16 { bits } => {
            write!(w, "P5\n{} {}\n{}\n", f.width, f.height, (1u32 << bits) - 1)?;
            let be: Vec<u8> = f.data.as_chunks::<2>().0.iter().flat_map(|c| [c[1], c[0]]).collect();
            w.write_all(&be)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_report_uses_elapsed_time_when_a_slow_frame_exceeds_the_window() {
        // A one-second acquisition window can finish at 2.2 seconds while
        // waiting for the first USB2 frame. The report must describe that wait.
        let stats = loupecam::StreamStats { bytes: 22_000_000, ..Default::default() };
        let report = stream_summary(1, Duration::from_millis(2200), Some(Duration::from_millis(2200)), &stats);
        assert!(report.starts_with("1 frames in 2.2 s (first after 2200 ms)"));
        assert!(report.ends_with("10.0 MB/s"));
    }

    #[test]
    fn empty_stream_report_has_finite_throughput() {
        let report = stream_summary(0, Duration::ZERO, None, &loupecam::StreamStats::default());
        assert!(report.ends_with("0.0 MB/s"));
    }
}
