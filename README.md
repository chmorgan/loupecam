# LoupeCam

An open, cross-platform driver and app for AmScope / ToupTek USB3 microscope
cameras. It needs **no vendor SDK and no driver installation**: it talks to the camera
directly over USB, so it runs anywhere Rust and USB do, including ARM Linux boards.

- **Libraries**: open the camera, stream raw frames, control every setting, and
  develop images. The Rust crates are on crates.io, and there are packages for Python
  and Node.js and a C API (see [Using it as a library](#using-it-as-a-library)).
- **Image pipeline**: demosaic (superpixel, bilinear, Malvar-He-Cutler), white balance,
  colour correction, tone curves, auto exposure and white balance, and PNG/TIFF/JPEG
  output.
- **Headless server** (`loupecam serve`): live MJPEG stream, a JSON + WebSocket API for
  all controls and captures, and an optional web UI. Run it on a small board and the
  camera becomes a network device that announces itself on the LAN (mDNS / DNS-SD).
- **Desktop app** (Tauri): the same UI in a native window, backed by the same server.

> Status: early. Supports **AmScope MU1803-HS** and **MU1803** cameras (18 MP,
> onsemi AR1820 family). Other ToupTek models use the same protocol family but need their
> sensor programming captured (see [Adding a camera](#adding-a-camera)).

## Supported cameras

| Model | USB ID | Sensor | Status |
| --- | --- | --- | --- |
| AmScope MU1803-HS | `0547:1142` | AR1820HS, 4912×3684, 1.25 µm | Working: all sizes, 8/12-bit, ROI, binning, speeds |
| AmScope MU1803 | `0547:3018` (USB 3), `0547:4018` (USB 2) | AR1820, 4912×3684, 1.25 µm | RAW8; modern FPGA (5.2 tested); software image processing |

The MU1803 uses slower sensor timings over USB 2. LoupeCam supports RAW8 and
host-side image processing on this model; 12-bit transport, hardware ISP and
hardware ROI are not enabled.
Full-resolution captures use its native 8-bit samples; saving a 16-bit image does
not add sensor precision.

## Install

Download from [Releases](https://github.com/cinderblock/loupecam/releases/latest):

- **Desktop app**: the Windows installer (`…-setup.exe` or `.msi`), the macOS `.dmg`
  (Apple silicon or Intel), or a Linux `.AppImage`/`.deb`/`.rpm`.
- **Command line / headless**: one self-contained binary per platform:
  `loupecam-x86_64-pc-windows-msvc.exe`, `loupecam-x86_64-unknown-linux-musl`,
  `loupecam-aarch64-unknown-linux-musl` (Raspberry Pi and other ARM64 boards),
  `loupecam-aarch64-apple-darwin`, `loupecam-x86_64-apple-darwin`. The web UI is
  built in (`loupecam serve --web-ui embedded`).

Every release is signed with LoupeCam's update key (which the built-in updaters
require) and includes `SHA256SUMS` and GitHub build-provenance attestations. The builds
are not yet OS code-signed (an EV certificate is planned), so SmartScreen and Gatekeeper
warn on first launch. See [docs/releasing.md](docs/releasing.md).

## Updates

Every build can update itself. Downloads are verified against LoupeCam's release
signing key, which is compiled into the app, before anything is installed.

- **CLI**: `loupecam update` (or `--check` to only look).
- **Headless server**: checks for new releases every 6 hours (`updates.checkIntervalHours`)
  and shows a banner in the web UI with **Update and restart**. Set
  `updates.autoInstall` (web UI → About & updates) to install automatically; the
  server then releases the camera and restarts itself. `--no-update-check` disables
  checking.
- **Desktop app**: checks at launch and every 6 hours and asks before installing.
  File → **Automatically Install Updates** makes it silent; File → **Check for Updates…**
  checks now.

## Building from source

### Quick start

Requirements: [Rust](https://rustup.rs) (stable) and, for the web UI and desktop app,
[Bun](https://bun.sh).

Recording tests enabled by `cargo test -p loupecam-server --features openh264`
also require FFmpeg's `ffmpeg` and `ffprobe` executables on `PATH`.

```sh
# Build the web UI once (served by `loupecam serve --web-ui`)
cd apps/web && bun install && bun run build && cd ../..

cargo run --release -p loupecam-cli -- list
cargo run --release -p loupecam-cli -- info
cargo run --release -p loupecam-cli -- snap --size 0 --mode raw8 -o photo.png
cargo run --release -p loupecam-cli -- serve --web-ui apps/web/dist
# then open http://127.0.0.1:8080
```

Close the AmScope app first: only one program can use the camera at a time.

### Windows

Nothing to install. The camera's firmware tells Windows to use its built-in WinUSB
driver.

### Linux

Allow non-root access with the udev rule:

```sh
sudo cp packaging/linux/99-loupecam.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger
```

### Local CI

Run the CI workflow with [act](https://nektosact.com/), Docker, and runner images
configured for the workflow's Linux platforms:

```sh
act pull_request -W .github/workflows/ci.yml
```

On macOS, add `-P macos-latest=-self-hosted` to run macOS jobs natively. You can
also put that flag in your personal `~/.actrc`.

Unmapped platforms are skipped. A successful exit therefore does not establish
that the full CI matrix passed; check which jobs actually ran.

## The `loupecam` command

| Command | |
| --- | --- |
| `loupecam list` | Connected cameras |
| `loupecam info` | Model, serial, production date, firmware/hardware/FPGA versions |
| `loupecam stream` | Stream for a while and report frame rate, drops and throughput |
| `loupecam snap -o file.{png,tif,jpg,pgm}` | Capture: `.pgm` and `--raw` are undeveloped sensor data; the rest are developed images |
| `loupecam serve` | The network service (below) |
| `loupecam discover` | Find LoupeCam servers on the local network |
| `loupecam update` | Install the latest release (signature-verified) |

Stream options: `--size` (0 = largest), `--mode raw8|raw12`, `-e/--exposure` µs,
`-g/--gain` (multiplier), `--speed 0..3`, `--binning`, `--roi x,y,w,h`. Develop options:
`--demosaic`, `--wb r,g,b` / `--awb`, `--sixteen`, `--no-ccm`. For experiments,
`--sensor-reg ADDR=VAL` and `--fpga-reg ADDR=VAL`.

## Using it as a library

The same driver and image pipeline, from your own code. Each package also has a
simulated camera, so code and tests can run without the hardware.

| Language | Install | Docs |
| --- | --- | --- |
| Rust | `cargo add loupecam loupecam-isp` | [crates/loupecam](crates/loupecam/README.md), [crates/loupecam-isp](crates/loupecam-isp/README.md) |
| Python 3.10+ | `pip install loupecam` | [bindings/python](bindings/python/README.md) (NumPy arrays, type stubs) |
| Node.js 22+ | `npm install loupecam` | [bindings/node](bindings/node/README.md) (Promises, TypeScript typings) |
| C, C++, C#, Go, … | `loupecam-c-<target>.zip` from [Releases](https://github.com/cinderblock/loupecam/releases/latest) | [bindings/c](bindings/c/README.md) (`loupecam.h`) |

```python
import loupecam

with loupecam.open() as cam:
    frame = cam.start(size=0, mode="raw8").read(timeout=5)
    frame.save("photo.png", white_balance="auto")
```

These examples use Raw8, which both supported models provide. MU1803-HS also
supports Raw12. Allow a longer frame timeout when using long exposures or slow
readout modes.

The develop options (demosaic, white balance, colour matrix, tone, orientation, bit
depth) have the same names and defaults in every language.

## Headless server

```sh
loupecam serve --listen 0.0.0.0:8080 --web-ui apps/web/dist
```

The server listens on `127.0.0.1` by default, and then needs no protection. When it
listens on the network, it starts **unconfigured**: the first browser to open it runs
a short setup that chooses how it's secured. Until then the API answers
`409 setup required`. To keep a stranger on the network from doing setup first, start
it with `--setup-code` (a random code, printed at startup) or `--setup-code CODE`;
setup then asks for the code.

### Access levels

| Level | Watch and use the camera | Change the configuration |
| --- | --- | --- |
| Open (not recommended) | anyone | anyone |
| Configuration protected | anyone | admin password |
| Configuration locked | anyone | only `loupecam access` on the server |
| Passworded | access or admin password | admin password, or locked |

"Configuration" covers access and security, updates, calibration, where files are saved,
and deleting captures. Everything else (exposure, white balance, ROI, captures,
recording) is "using the camera".

Browsers log in with a password and get a session cookie. Clients that can't log in
(Home Assistant, OctoPrint, scripts) use **API keys**, created by an admin under
*Access & security* (viewer, operator or admin). Send a key as
`Authorization: Bearer …`, or as `?token=…` where headers are impossible (`<img>`, a
stream URL, WebSocket). `--token` (or `LOUPECAM_TOKEN`) adds a full-access key from the
command line; on its own, it replaces setup, as in earlier versions.

On the server itself, `loupecam access` shows and changes all of this, even when the
configuration is locked:

```sh
loupecam access show
loupecam access set --access password --config locked   # asks for the password
loupecam access create-key --name "Home Assistant" --role view
loupecam access reset    # forget everything: the next browser runs setup again
```

They work on the current user's config directory; pass `--config-dir` (or set
`LOUPECAM_CONFIG_DIR`) for a server running as another user. A running server picks up
changes within a second. Passwords are stored as Argon2id hashes, and keys and sessions
as SHA-256 hashes, in `auth.json` next to the settings (readable only by its owner).
Over plain HTTP, passwords cross the network unencrypted; the setup page says so.

| Endpoint | |
| --- | --- |
| `GET /stream.mjpg` | Live MJPEG (browsers, VLC, Home Assistant, OctoPrint, …) |
| `GET /snapshot.jpg` | Latest preview frame |
| `GET /api/state` | Status, device, settings |
| `GET /api/stats` | fps, exposure, gain, channel means, histogram |
| `GET`/`PATCH /api/settings` | Read / change settings (JSON merge patch, e.g. `{"exposureUs": 50000, "autoExposure": false}`) |
| `POST /api/capture[?fullResolution=bool]` | Develop and save a still; returns its name |
| `GET /api/captures`, `GET`/`DELETE /api/captures/{name}` | Saved captures and recordings (range requests supported) |
| `GET /api/record` | Recording status, available encoders, and the presets |
| `POST /api/record/start` `[{"preset": "smooth" \| "detailed" \| "timelapse"}]`, `POST /api/record/stop` | Record video or a timelapse (below) |
| `POST /api/white-balance` `{"region": {x,y,width,height} \| null}` | One-shot white balance over a region of the displayed image (normalised 0..1) |
| `POST /api/roi` `{"region": … \| null}` | Set or clear the sensor ROI from a region of the displayed image |
| `WS /api/ws` | Pushes `state`, `stats`, `record` and `display` messages; send `{"type":"preview","enabled":true}` to also receive JPEG frames as binary messages |
| `PUT /api/display`, `DELETE /api/display` | Cast to the display / stop casting (see below) |
| `GET /api/display`, `/api/display/content`, `/api/display/events` | What is being cast, its content, and server-sent `display` events on every change |
| `GET /api/access` | Whether setup is needed, the access level, and your role (public) |
| `POST /api/setup` `{access, config, accessPassword?, adminPassword?, code?}` | First-run setup (once) |
| `POST /api/login` `{password}`, `POST /api/logout` | Log in (session cookie) / out |
| `PATCH /api/access`, `POST /api/access/logout-all` | Change the level or passwords; end every session (admin) |
| `GET`/`POST /api/keys`, `DELETE /api/keys/{id}` | API keys (admin) |

### Recording

Recordings are H.264 MP4 files saved with the captures, so any browser can play them
from the web UI. The `record` settings say how; three presets fill them in:

| Preset | |
| --- | --- |
| `smooth` | The stream as it is, up to 1280×960 at 30 fps |
| `detailed` | Switches to the next larger stream size while recording, up to 1920×1080 at 15 fps |
| `timelapse` | One frame every 10 s, played back at 30 fps; optionally every frame saved as a still too (`timelapseStills`) |

Files are written as fragmented MP4, so a recording cut short by a crash or power loss
still plays up to its last second or so.

Encoding needs an H.264 encoder. The Raspberry Pi 4's hardware encoder is used where
present (V4L2 memory-to-memory, `/dev/video11` on a Pi 4; the Pi 5 has none). Builds with the `openh264` feature (`cargo build --features
openh264`) encode in software anywhere; the release binaries don't include it. Without
an encoder, timelapses can still save stills.

### Casting to the display

A display attached to the server (the Raspberry Pi kiosk) shows what is cast to it, much
like a Chromecast. Cast an image (PNG, JPEG, GIF, WebP), SVG, PDF or HTML file by
sending it as the body, or a web page by its address. `DELETE` goes back to the camera.
Only the latest cast is kept, in memory, up to 64 MiB.

```sh
curl -T wiring.pdf http://scope-pi.local/api/display
curl -X PUT -H 'Content-Type: application/json' -d '{"url": "https://example.com"}' http://scope-pi.local/api/display
curl -X DELETE http://scope-pi.local/api/display
```

Casting is open to anyone who can reach the server, whatever the access level. Casting
grants nothing else: the camera, settings and captures stay protected. To restrict
casting too, set `--display-token` (or `LOUPECAM_DISPLAY_TOKEN`); then casting needs
it, or an operator's login or key. Cast HTML and SVG are served sandboxed, so their scripts can't use
the server's origin. `http://<server>/cast` shows the current cast in a browser.

### Running as a service (Raspberry Pi, Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/cinderblock/loupecam/master/packaging/linux/install.sh | sudo sh
```

This downloads the release binary for the machine (checked against `SHA256SUMS`) and
installs it as the systemd service `loupecam`, running as its own `loupecam` user on
port 80. It prints the URL: open it to run setup. To require a setup code, add
`--setup-code` (`… | sudo sh -s -- --setup-code`); the installer prints the code.
Settings are in `/etc/loupecam/loupecam.env` (listen address, setup code, extra `serve`
arguments; edit, then `sudo systemctl restart loupecam`). Captures, settings and access
settings go to `/var/lib/loupecam`. For `loupecam access`, use
`sudo loupecam access … --config-dir /var/lib/loupecam/config/loupecam`. Logs:
`journalctl -u loupecam -f`. Re-running the installer upgrades the binary and keeps your
settings; the server's own updater works under the service too. Options:
`--version vX.Y.Z`, `--binary ./loupecam` (a local build), and `--listen ADDR:PORT`
(used only on first install).

**Power:** the camera needs up to 800 mA from USB. A Raspberry Pi 5 allows only 600 mA
across all its USB ports unless its supply is the official 27 W (5 A) USB-C one. With
a lesser supply the camera trips over-current protection when it starts streaming, and
every USB device on the Pi resets (`dmesg`: `over-current change`). Use the 27 W supply
or a powered USB 3 hub. Alternatively, if the supply can genuinely deliver the current,
set `usb_max_current_enable=1` in `/boot/firmware/config.txt`.

### Touchscreen kiosk (Raspberry Pi display)

With a display attached (e.g. the official Raspberry Pi 7" touch display), the machine
running the server can show a fullscreen touch UI: the live view (drag to pan, pinch to
zoom, double-tap to fit), big **Snap** and **Record** buttons, the record mode
(Smooth / Detailed / Timelapse), auto exposure, white balance, and exposure and gain
sliders. Snapshots and recordings are saved with the server's captures, so they can be
fetched from the web UI on another device later.

```sh
curl -fsSL https://raw.githubusercontent.com/cinderblock/loupecam/master/packaging/linux/install.sh | sudo sh -s -- --kiosk
```

The kiosk draws straight to the display through DRM/KMS and reads the touchscreen
through evdev. There's no X server, Wayland compositor or desktop, so use Raspberry Pi
OS **Lite**. It starts at boot on tty1 in place of the console login. Settings are in
`/etc/loupecam/kiosk.env`:

| Variable | |
| --- | --- |
| `LOUPECAM_KIOSK_ROTATE` | `0`, `90`, `180` or `270`, for how the display is mounted (installer: `--rotate`) |
| `LOUPECAM_KIOSK_SLEEP` | Minutes without a touch before the backlight turns off (`0` = never); a touch wakes it |
| `LOUPECAM_KIOSK_HOME` | `native` (the touch UI), or `browser` to show the full web UI instead |

Images and SVGs cast to the display are shown natively, with pan and zoom. PDFs, HTML
and web pages open in Chromium under `cage`. The installer adds both unless you pass
`--no-browser`. The kiosk hands the screen over and takes it back when the cast ends;
**✕ Camera** on the page, or a three-finger tap, returns to the camera. That browser
never gets the kiosk's key, only the display token if one is set.

The kiosk talks to the server with its own operator key, `LOUPECAM_KIOSK_KEY` in
`/etc/loupecam/loupecam.env` (the installer generates it). It works at every access
level, so the touchscreen keeps working whichever level setup picks. Until setup is
done, the display says to finish it in a browser.

To develop the kiosk on a desktop, run it in a window. `--simulate-camera` gives the
server a synthetic moving specimen when no camera is attached:

```sh
cargo run -p loupecam-cli -- serve --simulate-camera &
cargo run -p loupecam-cli --features kiosk-window -- kiosk --window
```

### Saving to a USB stick

Captures and recordings can go to a USB stick instead of the server's own storage. The
**Save to** setting (web UI → Capture, or the kiosk's Settings; `storage.usb` in the API)
has three choices:

| Choice | `storage.usb` | |
| --- | --- | --- |
| This device | `off` | The captures directory (the default) |
| USB stick, when inserted | `whenAvailable` | The stick if one is in, else the captures directory |
| USB stick only | `always` | Only the stick. Without one, Snap/Capture and Record are greyed out under a "No USB stick" notice, which offers **Save on this device** until a stick is inserted |

API clients can override the setting per request: `POST /api/capture?location=internal`
or `POST /api/record/start` with `{"location": "internal"}` (or `"usb"`). Files go in a
`LoupeCam` folder on the stick. The gallery lists both places (USB files
are marked) and can download from either. A recording keeps the place it started in.

On Linux the service installer sets this up. A udev rule mounts FAT32 or exFAT sticks
at `/media/loupecam/usb` when needed, and unmounts them again after 2 s idle, so pulling
a stick out between captures is safe. Don't pull it during a recording. Elsewhere, point
`--usb-dir` (or `LOUPECAM_USB_DIR`) at the folder where the stick appears, e.g.
`E:\` on Windows. `--usb-dir none` turns the feature off.

### Finding cameras on the network

A server listening beyond loopback announces itself over mDNS / DNS-SD as
`_loupecam._tcp`, and also as `_http._tcp` when it serves the web UI, so it shows up in
generic Bonjour/Avahi browsers. It's reachable as `http://loupecam-<hostname>.local:<port>/`.

```sh
loupecam discover
# LoupeCam on scope-pi: MU1803-HS (serial TP2306…)
#   version 0.1.2, password required
#   http://loupecam-scope-pi.local:8080/
#   http://192.168.1.40:8080/
```

The TXT records carry `version`, `path`, `ui` (`1`/`0`), `auth` (what access needs: `none`,
`password`, `token`, or `setup` before first-run setup), `cast` (`open`/`token`), and the
connected camera's `model` and `serial`. No secret is ever announced. Set the
announced name with `--mdns-name`, or turn announcing off with `--no-mdns`. The default
name is "LoupeCam on <hostname>", so give each server a distinct name if one machine
runs several.

### Windows Firewall

The first time `loupecam serve` listens on the network, Windows asks whether to allow
it. The answer is remembered for that executable's path, so updates installed in place
(`loupecam update`) don't ask again. A copy run from somewhere else does. If the
dialog was dismissed, Windows silently blocks the program from then on. The server
detects that at startup and prints the PowerShell commands that allow it.

The `.msi` desktop installer adds an inbound rule for the app on domain and private
networks, and removes it on uninstall. The `-setup.exe` installer installs per user,
without the administrator rights that adding a rule needs.

Settings persist across restarts (in the OS config directory, e.g.
`%APPDATA%\loupecam\settings.json`). Captures go to `Pictures/LoupeCam` unless
`--captures` says otherwise.

## Calibration (optional)

LoupeCam works out of the box. The **Calibration** section of the web UI can measure
your particular camera and optics to improve on the defaults. Each step is
independent, takes under a minute, and can be switched off or forgotten:

| Step | What you do | What improves |
| --- | --- | --- |
| Black level & defective pixels | Cover the lens | Deeper blacks; hot pixels removed |
| Gain | Point at anything plain and evenly lit | Accurate gain steps |
| Flat field | Defocus on white paper, lit as you work | Even brightness and colour across the field (vignetting, dust) |
| Scale | Focus on a ruler/micrometer, or a screen grid | An exact scale bar, per zoom setting |
| Colour | A 24-patch colour chart | Accurate colour under your lighting |

Where a screen can be placed under the optics (low-power scopes), open
`http://<server>/target` on it, full screen. The wizard then uses it as an even light
source, and as a grid of known pitch for the scale step. Results are stored per camera
serial in the OS config directory (`loupecam/calibration/`).

## Desktop app

```sh
cd apps/desktop && bun install && bun run dev     # or: bun run build for an installer
```

For UI work, `cd apps/web && bun run dev` serves the UI with hot reload and proxies
the API to a running `loupecam serve` (override with `LOUPECAM_SERVER=http://host:port`).

## Releasing

Push a tag: `git tag -a v1.2.3 -m "LoupeCam 1.2.3" && git push origin v1.2.3`. The
version comes from the tag. The workflow also publishes the libraries to crates.io,
PyPI and npm, once each registry is set up. [docs/releasing.md](docs/releasing.md)
describes the registry setup and the signing: update signatures, checksums,
provenance, and Windows/macOS code signing once certificates are configured.

## Layout

```text
crates/loupecam-protocol  wire protocol, no I/O (session, registers, frame decoding)
crates/loupecam           USB driver over nusb (pure Rust)
crates/loupecam-isp       image pipeline and encoders
crates/loupecam-server    headless service: camera actor, preview, HTTP/WS API, calibration
crates/loupecam-cli       the `loupecam` binary
crates/loupecam-update    signed self-update from GitHub Releases
crates/loupecam-kiosk     touchscreen kiosk for the Pi display (`loupecam kiosk`)
bindings/python          Python package (PyO3, maturin)
bindings/node            Node.js package (napi-rs)
bindings/c               C API (cbindgen header, shared/static library)
bindings/common          what the bindings share: develop options and conversions
apps/web                 web UI (React, Vite, Bun)
apps/desktop             Tauri desktop shell
docs/protocol.md         the USB protocol, documented
re/                      reverse-engineering tools (capture, decode, correlate)
```

## How it was built

The protocol was worked out by driving the vendor SDK from a script while recording
USB traffic with USBPcap, then attributing each transfer to the SDK call that caused
it ([`re/`](re)). The camera turned out to use a lightly scrambled vendor protocol in
front of standard AR1820 sensor registers and a small FPGA image pipeline. The full
write-up is in [docs/protocol.md](docs/protocol.md). The library's tests check that it
produces the same control sequences as the vendor SDK.

No vendor code or binaries are included in this repository.

### Adding a camera

1. Install the vendor software, plug the camera in, and close the vendor app.
2. Run the sweeps: `re/capture.ps1 <name> re/sweeps/modes.json` (and the others in
   `re/sweeps`). This needs Windows, USBPcap, Python and an elevated shell.
3. Decode with `re/correlate.py` and `re/diff_modes.py`, add a `Model` (and a sensor
   module if it uses a new sensor) to `crates/loupecam-protocol`, and add fixtures with
   `re/make_fixture.py`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

AmScope and ToupTek are trademarks of their respective owners. This project is not
affiliated with either.
