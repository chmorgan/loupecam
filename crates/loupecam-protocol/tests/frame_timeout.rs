//! Frame deadlines follow actual sensor timing, including long USB2 exposures.

use loupecam_protocol::frame::SampleFormat;
use loupecam_protocol::model::Resolution;
use loupecam_protocol::session::StreamGeometry;
use std::time::Duration;

fn usb2_geometry() -> StreamGeometry {
    StreamGeometry {
        resolution: Resolution::new(4912, 3684),
        format: SampleFormat::U8,
        line_length_pck: 40_000,
        frame_length_lines: 3784,
        pixel_rate_hz: 133_500_000.0,
        exposure_us: 20_000.0,
    }
}

fn assert_seconds(actual: Duration, expected: f64) {
    assert!((actual.as_secs_f64() - expected).abs() <= 1e-9, "{actual:?} vs {expected}s");
}

#[test]
fn short_frames_keep_a_five_second_minimum() {
    let geom = StreamGeometry {
        resolution: Resolution::new(1228, 922),
        line_length_pck: 5650,
        frame_length_lines: 1022,
        ..usb2_geometry()
    };
    assert_eq!(geom.frame_timeout(), Duration::from_secs(5));
}

#[test]
fn six_second_usb2_exposure_allows_three_complete_frames_and_a_margin() {
    let mut geom = usb2_geometry();
    let lines = geom.exposure_lines(6_000_000);
    assert_eq!(lines, 20_025);
    geom.exposure_us = geom.lines_to_us(lines);
    assert_seconds(geom.frame_timeout(), 3.0 * 20_026.0 * 40_000.0 / 133_500_000.0 + 2.0);
    assert!(geom.frame_timeout() > Duration::from_secs(20));
}

#[test]
fn frame_period_accounts_for_the_slower_alternate_usb2_clock() {
    let normal = usb2_geometry();
    let alternate = StreamGeometry { pixel_rate_hz: 66_750_000.0, ..normal };
    assert_seconds(normal.frame_timeout(), 3.0 * 3784.0 * 40_000.0 / 133_500_000.0 + 2.0);
    assert_seconds(alternate.frame_timeout(), 3.0 * 3784.0 * 40_000.0 / 66_750_000.0 + 2.0);
    assert!(alternate.frame_timeout() > normal.frame_timeout());
}

#[test]
fn clamped_exposure_uses_the_programmed_integration_limit() {
    let mut geom = usb2_geometry();
    let lines = geom.exposure_lines(u32::MAX);
    assert_eq!(lines, u16::MAX);
    geom.exposure_us = geom.lines_to_us(lines);
    assert_seconds(geom.frame_timeout(), 3.0 * 65_536.0 * 40_000.0 / 133_500_000.0 + 2.0);
    assert!(geom.frame_timeout() < Duration::from_secs(61));
}
