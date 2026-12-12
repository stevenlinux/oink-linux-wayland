//! Emits one relative pointer delta from a temporary virtual mouse.
//!
//! Used to verify that Oink's capture → absolute injection path still moves
//! the compositor cursor. Wait for `READY`, then the program sleeps six
//! seconds (Oink rescans and grabs new devices) before emitting +200 px in X.
//!
//! ```text
//! cargo run -p oink-input --example linux_relative_probe
//! ```

#[cfg(not(any(target_os = "macos", windows)))]
fn main() -> std::io::Result<()> {
    use std::time::Duration;

    use evdev::{
        AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode, SynchronizationCode, uinput::VirtualDevice,
    };

    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);
    let mut axes = AttributeSet::<RelativeAxisCode>::new();
    axes.insert(RelativeAxisCode::REL_X);
    axes.insert(RelativeAxisCode::REL_Y);
    let mut device = VirtualDevice::builder()?
        .name("Oink Probe Mouse")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0103, 1))
        .with_keys(&keys)?
        .with_relative_axes(&axes)?
        .build()?;
    println!("PROBE_READY");
    std::thread::sleep(Duration::from_secs(6));
    device.emit(&[
        InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 200),
        InputEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0),
    ])?;
    println!("PROBE_SENT");
    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn main() {
    eprintln!("linux_relative_probe only runs on Linux");
}
