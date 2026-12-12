//! Manual uinput probe for Linux desktops.
//!
//! Creates one absolute pointer and one relative pointer, waits for the
//! compositor to notice them, then emits motion on each in turn. Run it inside
//! a build container that has `/dev/uinput` and observe the host cursor.
//!
//! ```text
//! cargo run -p oink-input --example linux_pointer_probe
//! ```

#[cfg(not(any(target_os = "macos", windows)))]
fn main() -> std::io::Result<()> {
    use evdev::{
        AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode, SynchronizationCode,
        UinputAbsSetup,
    };
    use std::time::Duration;

    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);

    let mut wheel = AttributeSet::<RelativeAxisCode>::new();
    wheel.insert(RelativeAxisCode::REL_WHEEL);

    let mut absolute = evdev::uinput::VirtualDevice::builder()?
        .name("Oink Probe Absolute")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0101, 1))
        .with_keys(&keys)?
        .with_relative_axes(&wheel)?
        .with_absolute_axis(&UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_X,
            AbsInfo::new(0, 0, 65_535, 0, 0, 0),
        ))?
        .with_absolute_axis(&UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_Y,
            AbsInfo::new(0, 0, 65_535, 0, 0, 0),
        ))?
        .build()?;

    let mut rel_axes = AttributeSet::<RelativeAxisCode>::new();
    rel_axes.insert(RelativeAxisCode::REL_X);
    rel_axes.insert(RelativeAxisCode::REL_Y);
    let mut relative = evdev::uinput::VirtualDevice::builder()?
        .name("Oink Probe Relative")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0102, 1))
        .with_keys(&keys)?
        .with_relative_axes(&rel_axes)?
        .build()?;

    println!("PROBE_READY");
    std::thread::sleep(Duration::from_secs(12));

    println!("PROBE_ABSOLUTE");
    absolute.emit(&[
        InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, 10_000),
        InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, 20_000),
        InputEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0),
    ])?;
    std::thread::sleep(Duration::from_secs(2));

    println!("PROBE_RELATIVE");
    relative.emit(&[
        InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 300),
        InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, 150),
        InputEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0),
    ])?;
    std::thread::sleep(Duration::from_secs(2));
    println!("PROBE_DONE");
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn main() {
    eprintln!("linux_pointer_probe only runs on Linux");
}
