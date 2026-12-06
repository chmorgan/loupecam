//! Sensor timing arithmetic independent of USB transport and live hardware.

use loupecam_protocol::frame::SampleFormat;
use loupecam_protocol::model::Resolution;
use loupecam_protocol::session::StreamGeometry;

fn geometry() -> StreamGeometry {
    StreamGeometry {
        resolution: Resolution::new(4912, 3684),
        format: SampleFormat::U8,
        line_length_pck: 40_000,
        frame_length_lines: 3784,
        pixel_rate_hz: 133_500_000.0,
        exposure_us: 20_000.0,
    }
}

#[test]
fn maximum_integration_time_does_not_overflow_the_frame_period() {
    let geom = geometry();
    let fps = geom.max_fps(u16::MAX);
    assert!(fps.is_finite() && fps > 0.0);
    assert!((fps - geom.pixel_rate_hz / (65_536.0 * 40_000.0)).abs() < 1e-12);
}

#[test]
fn exposure_conversion_uses_the_selected_pixel_clock_and_clamps_sensor_limits() {
    for (pixel_rate_hz, expected_lines) in [
        (534_000_000.0, 267),
        (267_000_000.0, 134),
        (133_500_000.0, 67),
        (66_750_000.0, 33),
    ] {
        let geom = StreamGeometry { pixel_rate_hz, ..geometry() };
        assert_eq!(geom.exposure_lines(20_000), expected_lines);
        let actual = f64::from(expected_lines) * 40_000.0 / pixel_rate_hz * 1e6;
        assert!((geom.lines_to_us(expected_lines) - actual).abs() < 1e-9);
        assert_eq!(geom.exposure_lines(0), 1);
        assert_eq!(geom.exposure_lines(u32::MAX), u16::MAX);
    }
}
