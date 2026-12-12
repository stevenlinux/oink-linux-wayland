//! Manual native-arrangement probe for the current session.
//!
//! `check_native` reads the baseline twice and applies the current origins
//! (a no-op read check). `check_native HEADLESS-2=1920,0 ...` moves the named
//! source outputs through the session's writer (KScreen, xrandr or wlr-randr).
use oink_display::arrangement::NativeOrigin;
use oink_display::platform_backend;
use oink_foundation::Point;
use std::collections::BTreeMap;

fn main() {
    let backend = platform_backend().expect("display backend");
    let first = backend.native_configuration().expect("native configuration");
    let second = backend.native_configuration().expect("native configuration");
    println!("{first:#?}");
    assert_eq!(first, second, "native configuration is not deterministic");

    let mut origins: BTreeMap<String, Point> = first
        .sources()
        .map(|display| (display.key.clone(), Point::new(display.bounds.x, display.bounds.y)))
        .collect();
    for argument in std::env::args().skip(1) {
        let (key, position) = argument
            .split_once('=')
            .unwrap_or_else(|| panic!("expected KEY=X,Y, got {argument}"));
        let (x, y) = position
            .split_once(',')
            .unwrap_or_else(|| panic!("expected KEY=X,Y, got {argument}"));
        let origin = origins
            .get_mut(key)
            .unwrap_or_else(|| panic!("unknown source output {key}"));
        *origin = Point::new(x.parse().expect("x"), y.parse().expect("y"));
    }
    let origins: Vec<NativeOrigin> = origins
        .into_iter()
        .map(|(key, origin)| NativeOrigin { key, origin })
        .collect();
    let observed = backend.apply_native_origins(&first, &origins).expect("apply origins");
    println!("applied: {observed:#?}");
}
