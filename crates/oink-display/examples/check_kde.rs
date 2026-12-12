//! Manual KDE/Wayland probe:
//! 1. reads the native layout baseline twice (stale-write fencing needs it stable);
//! 2. applies the current origins to exercise the kscreen-doctor write path.
//!    With one output the target equals the current configuration, so no
//!    compositor write is issued.
use oink_display::arrangement::NativeOrigin;
use oink_display::platform_backend;
use oink_foundation::Point;

fn main() {
    let backend = platform_backend().expect("display backend");
    let first = backend.native_configuration().expect("native configuration");
    let second = backend.native_configuration().expect("native configuration");
    println!("{first:#?}");
    assert_eq!(first, second, "native configuration is not deterministic");

    let origins: Vec<NativeOrigin> = first
        .sources()
        .map(|display| NativeOrigin {
            key: display.key.clone(),
            origin: Point::new(display.bounds.x, display.bounds.y),
        })
        .collect();
    let observed = backend
        .apply_native_origins(&first, &origins)
        .expect("apply current origins");
    println!("applied: {observed:#?}");
}
