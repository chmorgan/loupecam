//! Supported camera models.
//!
//! Each model is a USB VID/PID pair plus the sensor that sits behind the camera's
//! FPGA. Adding a model means capturing its traffic (see `re/` in the repository) and,
//! if it uses a new sensor, adding a module under [`crate::sensor`].

use crate::isp::{ColorMatrix, WbGains};
use crate::sensor::SensorKind;

/// An output size the camera can stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorFilter {
    Mono,
    /// Bayer mosaic. The value names the top-left 2×2 cell in reading order.
    Bayer(BayerPattern),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BayerPattern {
    Rggb,
    Grbg,
    Gbrg,
    Bggr,
}

impl BayerPattern {
    /// The top-left 2×2 cell in reading order, e.g. `"RGGB"`.
    pub fn name(self) -> &'static str {
        match self {
            BayerPattern::Rggb => "RGGB",
            BayerPattern::Grbg => "GRBG",
            BayerPattern::Gbrg => "GBRG",
            BayerPattern::Bggr => "BGGR",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub name: &'static str,
    pub vendor_id: u16,
    pub product_id: u16,
    pub sensor: SensorKind,
    /// Camera-board protocol and timing, independent of the sensor family.
    pub profile: CameraProfile,
    /// USB mode associated with this model's enumerated product ID.
    pub usb_mode: UsbMode,
    /// Streamable sizes, largest first. Index = the "size index" used throughout.
    pub resolutions: &'static [Resolution],
    /// Pixel pitch in micrometres.
    pub pixel_size_um: f32,
    pub color: ColorFilter,
    /// Bits per sample delivered in 16-bit transport mode.
    pub max_bit_depth: u8,
    /// Frames arrive bottom-up relative to the vendor software's (upright) image. Raw
    /// frames are delivered as the sensor sends them; developers should flip rows.
    pub rows_bottom_up: bool,
    /// Size indices whose last row is corrupt (the vendor SDK's frames show it too).
    /// The driver replaces it with the same-colour row two above.
    pub bad_last_row: &'static [usize],
    /// The vendor's colour matrix for this sensor (camera RGB to sRGB primaries).
    pub ccm: ColorMatrix,
    /// The vendor's default (daylight) white-balance gains.
    pub daylight_wb: WbGains,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraProfile {
    Mu1803Hs,
    Mu1803,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbMode {
    SuperSpeed,
    HighSpeed,
}

/// AmScope MU1803-HS: 18 MP, onsemi AR1820HS, USB 3.0.
pub const MU1803_HS: Model = Model {
    name: "MU1803-HS",
    vendor_id: 0x0547,
    product_id: 0x1142,
    sensor: SensorKind::Ar1820,
    profile: CameraProfile::Mu1803Hs,
    usb_mode: UsbMode::SuperSpeed,
    resolutions: &[
        Resolution::new(4912, 3684),
        Resolution::new(2456, 1842),
        Resolution::new(1228, 922),
    ],
    pixel_size_um: 1.25,
    // Verified with the sensor's colour-bar test pattern (register 0x0600 = 2) at
    // full resolution: the red bar lights only (0,0), the blue bar only (1,1).
    color: ColorFilter::Bayer(BayerPattern::Rggb),
    max_bit_depth: 12,
    // Verified against an image saved by the vendor app: ours matches it vertically
    // flipped (correlation 0.999).
    rows_bottom_up: true,
    bad_last_row: &[2],
    // The vendor's defaults (hue 0, saturation 128; its daylight preset).
    ccm: ColorMatrix::from_registers([1219, -242, 46, -461, 1533, -49, -164, -527, 1714]),
    daylight_wb: WbGains { r: 1.53, g: 1.0, b: 1.71 },
};

/// AmScope MU1803 on USB 3. Its older board uses a different control protocol.
/// Only the captured RAW8 transport is supported.
pub const MU1803: Model = Model {
    name: "MU1803",
    product_id: 0x3018,
    profile: CameraProfile::Mu1803,
    max_bit_depth: 8,
    // Native and vendor-processed colour-bar captures confirm the MU1803 phase.
    color: ColorFilter::Bayer(BayerPattern::Grbg),
    // SDK RAW matches wire order, but its RGB output vertically flips those rows.
    rows_bottom_up: true,
    bad_last_row: &[],
    ..MU1803_HS
};

/// The same MU1803 enumerates with a separate ID and slower timings on USB 2.
pub const MU1803_USB2: Model = Model {
    product_id: 0x4018,
    usb_mode: UsbMode::HighSpeed,
    ..MU1803
};

/// All models this crate knows how to drive.
pub const MODELS: &[Model] = &[MU1803_HS, MU1803, MU1803_USB2];

/// Look up a model by USB IDs.
pub fn find(vendor_id: u16, product_id: u16) -> Option<&'static Model> {
    MODELS
        .iter()
        .find(|m| m.vendor_id == vendor_id && m.product_id == product_id)
}
