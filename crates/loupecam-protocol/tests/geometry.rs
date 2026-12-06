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
        exposure_us: 20_000.0,
    }
}

#[test]
fn maximum_integration_time_does_not_overflow_the_frame_period() {
    let geom = geometry();
    let fps = geom.max_fps(u16::MAX);
    assert!(fps.is_finite() && fps > 0.0);
    assert!((fps - 534_000_000.0 / (65_536.0 * 40_000.0)).abs() < 1e-12);
}
