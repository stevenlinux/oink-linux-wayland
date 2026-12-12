//! Manual libei/EIS pointer probe.
//!
//! Opens an xdg-desktop-portal RemoteDesktop session (one consent dialog),
//! connects libei, prints the advertised absolute regions, then moves the
//! pointer across the whole logical desktop.
//!
//! ```text
//! cargo run -p oink-input --example linux_eis_probe
//! ```

#[cfg(not(any(target_os = "macos", windows)))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use ashpd::desktop::{
        CreateSessionOptions, PersistMode,
        remote_desktop::{ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions},
    };
    use futures_util::StreamExt;
    use reis::ei;
    use reis::event::{DeviceCapability, EiEvent};

    let remote = RemoteDesktop::new().await?;
    println!(
        "portal version={} devices={:?}",
        remote.version(),
        remote.available_device_types().await?
    );
    let session = remote.create_session(CreateSessionOptions::default()).await?;
    remote
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::POINTER)
                .set_persist_mode(PersistMode::Application),
        )
        .await?;
    let started = remote.start(&session, None, StartOptions::default()).await?;
    let selected = started.response()?;
    println!("granted devices={:?}", selected.devices());
    let fd = remote.connect_to_eis(&session, ConnectToEISOptions::default()).await?;
    let context = ei::Context::new(UnixStream::from(fd))?;
    let (_connection, mut events) = context
        .handshake_tokio("oink-eis-probe", ei::handshake::ContextType::Sender)
        .await?;
    println!("EIS handshake complete");

    let mut pointer: Option<reis::event::Device> = None;
    let mut serial = 0u32;
    let mut sequence = 0u32;
    let mut ready = false;
    let started_at = Instant::now();
    let mut moves = [(100.0, 100.0), (2100.0, 1300.0), (3000.0, 700.0), (1000.0, 500.0)].into_iter();
    let mut next_move = started_at + Duration::from_secs(2);
    let mut moved = false;
    while started_at.elapsed() < Duration::from_secs(20) {
        if ready
            && let Some(device) = pointer.as_ref()
            && Instant::now() >= next_move
        {
            let Some(absolute) = device.interface::<ei::PointerAbsolute>() else {
                println!("no ei_pointer_absolute interface");
                break;
            };
            let Some((x, y)) = moves.next() else {
                println!("probe complete");
                break;
            };
            println!("motion_absolute({x}, {y})");
            absolute.motion_absolute(x, y);
            device.device().frame(serial, monotonic_us());
            let _ = context.flush();
            moved = true;
            next_move = Instant::now() + Duration::from_millis(700);
        }
        let wait = if moved && moves.len() == 0 {
            Duration::from_millis(100)
        } else {
            next_move
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(10))
        };
        let event = tokio::time::timeout(wait, events.next()).await;
        match event {
            Err(_) => continue,
            Ok(None) => break,
            Ok(Some(Err(error))) => return Err(error.into()),
            Ok(Some(Ok(event))) => match event {
                EiEvent::SeatAdded(event) => {
                    println!("seat {:?}", event.seat.name());
                    event.seat.bind_capabilities(
                        DeviceCapability::Pointer
                            | DeviceCapability::PointerAbsolute
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll,
                    );
                    let _ = context.flush();
                }
                EiEvent::DeviceAdded(event) => {
                    println!(
                        "device {:?} type={:?} regions={:?}",
                        event.device.name(),
                        event.device.device_type(),
                        event.device.regions()
                    );
                    if event.device.has_capability(DeviceCapability::PointerAbsolute) {
                        pointer = Some(event.device.clone());
                    }
                }
                EiEvent::DeviceResumed(event) => {
                    serial = event.serial;
                    if let Some(device) = pointer.clone() {
                        sequence = sequence.wrapping_add(1);
                        device.device().start_emulating(serial, sequence);
                        let _ = context.flush();
                        ready = true;
                        println!("emulating serial={serial} sequence={sequence}");
                    }
                }
                EiEvent::Disconnected(event) => {
                    println!("disconnected: {event:?}");
                    break;
                }
                _ => {}
            },
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn monotonic_us() -> u64 {
    let mut value = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: CLOCK_MONOTONIC reads a kernel-owned timespec.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value);
    }
    (value.tv_sec as u64) * 1_000_000 + (value.tv_nsec as u64) / 1_000
}

#[cfg(any(target_os = "macos", windows))]
fn main() {
    eprintln!("linux_eis_probe only runs on Linux");
}
