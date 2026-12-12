//! Absolute pointer injection through the RemoteDesktop portal and libei/EIS.
//!
//! A uinput absolute pointer is only mapped to one output by COSMIC (and
//! tablets in general), so it cannot address a second monitor. The compositor's
//! EIS implementation advertises every output as a region in *global logical*
//! coordinates; libei absolute motion therefore addresses the whole desktop.
//! KWin and COSMIC both implement this model.
//!
//! The portal session is created when input sharing starts, so the one-time
//! "allow remote control" dialog is tied to that action. Denial or an
//! unavailable portal leaves the uinput fallback in place.

use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ashpd::desktop::{
    CreateSessionOptions, PersistMode,
    remote_desktop::{ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions},
};
use futures_util::StreamExt;
use reis::{
    ei,
    event::{DeviceCapability, EiEvent},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Command {
    MoveTo { x: f64, y: f64 },
    Button { code: u16, pressed: bool },
    Scroll { dx: f64, dy: f64, pixels: bool },
}

/// Handle to the background EIS sender. Dropping it ends the portal session.
pub(crate) struct Injector {
    tx: mpsc::UnboundedSender<Command>,
    ready: Arc<AtomicBool>,
}

impl Injector {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let ready = Arc::new(AtomicBool::new(false));
        let thread_ready = Arc::clone(&ready);
        std::thread::Builder::new().name("oink-eis".into()).spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                warn!("could not create the EIS runtime");
                return;
            };
            if let Err(error) = runtime.block_on(run(rx, Arc::clone(&thread_ready))) {
                warn!(%error, "EIS absolute pointer unavailable; using uinput");
            }
            thread_ready.store(false, Ordering::Release);
        })?;
        Ok(Self { tx, ready })
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn send(&self, command: Command) -> bool {
        self.tx.send(command).is_ok()
    }
}

fn monotonic_us() -> u64 {
    let mut value = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: CLOCK_MONOTONIC writes one kernel-owned timespec.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value);
    }
    (value.tv_sec as u64) * 1_000_000 + (value.tv_nsec as u64) / 1_000
}

async fn run(
    mut rx: mpsc::UnboundedReceiver<Command>,
    ready: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let remote = RemoteDesktop::new().await?;
    if remote.version() < 2 {
        return Err("RemoteDesktop portal does not expose ConnectToEIS".into());
    }
    let session = remote.create_session(CreateSessionOptions::default()).await?;
    remote
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::POINTER)
                .set_persist_mode(PersistMode::Application),
        )
        .await?;
    // This is the one visible consent dialog. It is deliberately tied to the
    // moment sharing starts, not to application startup.
    let started = remote.start(&session, None, StartOptions::default()).await?;
    let selected = started.response()?;
    if !selected.devices().contains(DeviceType::POINTER) {
        return Err("portal did not grant pointer control".into());
    }
    let fd = remote.connect_to_eis(&session, ConnectToEISOptions::default()).await?;
    let context = ei::Context::new(UnixStream::from(fd))?;
    let (_connection, mut events) = context
        .handshake_tokio("oink", ei::handshake::ContextType::Sender)
        .await?;
    info!("EIS pointer session connected");

    let mut pointer: Option<reis::event::Device> = None;
    let mut serial = 0u32;
    let mut sequence = 0u32;
    let mut last_move: Option<(f64, f64)> = None;
    loop {
        tokio::select! {
            event = events.next() => {
                let Some(event) = event else { break };
                match event? {
                    EiEvent::SeatAdded(event) => {
                        event.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll,
                        );
                        let _ = context.flush();
                    }
                    EiEvent::DeviceAdded(event) => {
                        if event.device.has_capability(DeviceCapability::PointerAbsolute) {
                            info!(
                                regions = ?event.device.regions(),
                                "EIS absolute pointer device"
                            );
                            pointer = Some(event.device.clone());
                        }
                    }
                    EiEvent::DeviceResumed(event) => {
                        // A relative pointer resume must not drive the absolute
                        // device's serial or emulation state.
                        if !event.device.has_capability(DeviceCapability::PointerAbsolute) {
                            continue;
                        }
                        serial = event.serial;
                        if let Some(device) = pointer.as_ref() {
                            sequence = sequence.wrapping_add(1);
                            device.device().start_emulating(serial, sequence);
                            // Continue from the last requested position so a
                            // pause/resume does not leave the cursor stale.
                            if let Some((x, y)) = last_move
                                && let Some(absolute) = device.interface::<ei::PointerAbsolute>()
                            {
                                absolute.motion_absolute(x as f32, y as f32);
                                device.device().frame(serial, monotonic_us());
                            }
                            let _ = context.flush();
                            if !ready.swap(true, Ordering::AcqRel) {
                                info!("EIS absolute pointer ready");
                            }
                        }
                    }
                    EiEvent::DevicePaused(event) => {
                        if event.device.has_capability(DeviceCapability::PointerAbsolute) {
                            info!("EIS absolute pointer paused");
                            ready.store(false, Ordering::Release);
                        }
                    }
                    EiEvent::DeviceRemoved(event) => {
                        if event.device.has_capability(DeviceCapability::PointerAbsolute) {
                            info!("EIS absolute pointer removed");
                            ready.store(false, Ordering::Release);
                            pointer = None;
                        }
                    }
                    EiEvent::Disconnected(_) => {
                        info!("EIS disconnected");
                        break;
                    }
                    _ => {}
                }
            }
            command = rx.recv() => {
                let Some(command) = command else { break };
                if let Command::MoveTo { x, y } = command {
                    last_move = Some((x, y));
                }
                if !ready.load(Ordering::Acquire) {
                    continue;
                }
                let Some(device) = pointer.as_ref() else { continue };
                let Some(absolute) = device.interface::<ei::PointerAbsolute>() else { continue };
                debug!(?command, "EIS command");
                match command {
                    Command::MoveTo { x, y } => {
                        absolute.motion_absolute(x as f32, y as f32);
                    }
                    Command::Button { code, pressed } => {
                        if let Some(button) = device.interface::<ei::Button>() {
                            button.button(
                                u32::from(code),
                                if pressed {
                                    ei::button::ButtonState::Press
                                } else {
                                    ei::button::ButtonState::Released
                                },
                            );
                        }
                    }
                    Command::Scroll { dx, dy, pixels } => {
                        if let Some(scroll) = device.interface::<ei::Scroll>() {
                            // The view convention is inverted on both axes relative
                            // to EIS: positive EIS x scrolls right and positive y
                            // scrolls down, while positive dx/dy move the view left
                            // and up. Both axes must be forwarded or horizontal
                            // wheels and touchpad scrolling are lost.
                            if pixels {
                                scroll.scroll(-dx as f32, -dy as f32);
                            } else {
                                scroll.scroll_discrete(
                                    (-dx * 120.0).round() as i32,
                                    (-dy * 120.0).round() as i32,
                                );
                            }
                        }
                    }
                }
                device.device().frame(serial, monotonic_us());
                let _ = context.flush();
            }
        }
    }
    ready.store(false, Ordering::Release);
    Ok(())
}
