//! Linux/X11 clipboard backend.
//!
//! X11 has no clipboard daemon API: a client publishes by becoming the owner of
//! the `CLIPBOARD` selection and answering `SelectionRequest` events, and it
//! observes changes through the XFixes selection events (with ownership
//! polling as a fallback). XFixes does not report a second copy by the same
//! owner window, so the worker also probes the selection TIMESTAMP once per
//! second. One worker thread owns the connection so serving, watching and
//! incremental transfers share a single event stream; publication commands
//! arrive over a channel.
//!
//! The worker deliberately mirrors the Wayland backend's contract: a change is
//! counted only after the new selection has been read back, so the counter a
//! write returns names the exact observation that saw it.
//!
//! Large payloads use ICCCM INCR transfers in both directions. Desktop-sized
//! text and PNG copies routinely exceed the single-request property limit, and
//! refusing them would make cross-machine paste subtly lossy.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use oink_foundation::{
    clipboard::{ClipData, ClipSnapshot, Sensitivity},
    content::{RepresentationData, StandardFormat},
};
use tracing::{debug, info, warn};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT,
    connection::Connection,
    protocol::{
        Event, xfixes,
        xfixes::ConnectionExt as _,
        xproto::ConnectionExt as _,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, CreateWindowAux, EventMask, PropMode, Property,
            SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as WrapperConnection,
};

use super::{MAX_CLIP_BYTES, MemoryProvider, file_uri_list, materialize_received_files, parse_uri_list, uri_encode};
use crate::{
    ClipboardBackend, ClipboardError, NativeSpec,
    content::{self, Provider, ReaderGuard},
};

const IDLE: Duration = Duration::from_millis(5);
const TARGETS_TIMEOUT: Duration = Duration::from_secs(2);
const TARGET_TIMEOUT: Duration = Duration::from_secs(1);
const INCR_TIMEOUT: Duration = Duration::from_secs(2);
const PUBLISH_TIMEOUT: Duration = Duration::from_millis(800);
const OWNER_POLL: Duration = Duration::from_millis(200);
/// XFixes reports owner changes, not another copy by the same owner window.
/// Ask the owner for its TIMESTAMP this often to catch that case.
const PROBE_INTERVAL: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_millis(100);
const SERVER_TIME_TIMEOUT: Duration = Duration::from_millis(300);
/// Above this the selection server switches to an INCR transfer.
const INCR_THRESHOLD: usize = 128 * 1024;
const INCR_CHUNK: usize = 64 * 1024;
const MAX_PROPERTY_LONGS: u32 = 0x1FFF_FFFF;

type Reply = mpsc::Sender<std::result::Result<u64, String>>;

fn platform(error: impl std::fmt::Display) -> ClipboardError {
    ClipboardError::Platform(error.to_string())
}

fn guard_check(guard: &ReaderGuard) -> Result<(), ClipboardError> {
    guard().map_err(|_| ClipboardError::Busy)
}

fn current_check(current: &ReaderGuard) -> Result<(), ClipboardError> {
    current().map_err(|_| ClipboardError::Busy)
}

struct State {
    snapshot: Mutex<ClipSnapshot>,
    key: Mutex<[u8; 32]>,
    change_count: AtomicU64,
    handlers: Mutex<Vec<crate::ChangeHandler>>,
    paused: AtomicBool,
    provider: Mutex<Option<Arc<MemoryProvider>>>,
}
impl State {
    fn bump(&self) -> u64 {
        self.change_count.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn notify(&self) {
        if self.paused.load(Ordering::Acquire) {
            return;
        }
        let handlers = self.handlers.lock().unwrap_or_else(|error| error.into_inner()).clone();
        for handler in handlers {
            handler();
        }
    }
}

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8_string: Atom,
    text_charset: Atom,
    text_plain: Atom,
    string: Atom,
    html: Atom,
    rtf: Atom,
    app_rtf: Atom,
    png: Atom,
    uri_list: Atom,
    password_hint: Atom,
    selection_properties: [Atom; 8],
    time_property: Atom,
    probe_property: Atom,
}
impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, ClipboardError> {
        let atom = |name: &[u8]| -> Result<Atom, ClipboardError> {
            conn.intern_atom(false, name)
                .map_err(platform)?
                .reply()
                .map_err(platform)
                .map(|reply| reply.atom)
        };
        Ok(Self {
            clipboard: atom(b"CLIPBOARD")?,
            targets: atom(b"TARGETS")?,
            timestamp: atom(b"TIMESTAMP")?,
            incr: atom(b"INCR")?,
            utf8_string: atom(b"UTF8_STRING")?,
            text_charset: atom(b"text/plain;charset=utf-8")?,
            text_plain: atom(b"text/plain")?,
            string: atom(b"STRING")?,
            html: atom(b"text/html")?,
            rtf: atom(b"text/rtf")?,
            app_rtf: atom(b"application/rtf")?,
            png: atom(b"image/png")?,
            uri_list: atom(b"text/uri-list")?,
            password_hint: atom(b"x-kde-passwordManagerHint")?,
            selection_properties: [
                atom(b"OINK_SELECTION0")?,
                atom(b"OINK_SELECTION1")?,
                atom(b"OINK_SELECTION2")?,
                atom(b"OINK_SELECTION3")?,
                atom(b"OINK_SELECTION4")?,
                atom(b"OINK_SELECTION5")?,
                atom(b"OINK_SELECTION6")?,
                atom(b"OINK_SELECTION7")?,
            ],
            time_property: atom(b"OINK_TIME")?,
            probe_property: atom(b"OINK_CLIP_TIME")?,
        })
    }

    /// The X11 targets that carry one Oink MIME representation. Text is offered
    /// under the aliases every toolkit looks for, all serving the same bytes.
    fn mime_atoms(&self, mime: &str) -> Vec<Atom> {
        match mime {
            "text/plain" => vec![self.utf8_string, self.text_charset, self.text_plain],
            "text/html" => vec![self.html],
            "application/rtf" | "text/rtf" => vec![self.rtf, self.app_rtf],
            "image/png" => vec![self.png],
            "text/uri-list" => vec![self.uri_list],
            _ => Vec::new(),
        }
    }
}

#[derive(Default)]
struct Server {
    served: Option<Served>,
    incr: HashMap<(Window, Atom), IncrWrite>,
}
struct Served {
    data: Vec<(Atom, Arc<[u8]>)>,
    targets: Vec<Atom>,
    timestamp: Timestamp,
}
struct IncrWrite {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Arc<[u8]>,
    offset: usize,
}

impl Server {
    fn serve(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        event: SelectionRequestEvent,
    ) -> Result<(), ClipboardError> {
        if event.selection != atoms.clipboard {
            return Ok(());
        }
        let Some(served) = self.served.as_ref() else {
            return Ok(());
        };
        let property = if event.property != 0 {
            event.property
        } else {
            event.target
        };
        let mut reply_property = property;
        let mut started = None;
        if event.target == atoms.targets {
            let values: Vec<u32> = served
                .targets
                .iter()
                .copied()
                .chain([atoms.targets, atoms.timestamp])
                .collect();
            conn.change_property32(PropMode::REPLACE, event.requestor, property, AtomEnum::ATOM, &values)
                .map_err(platform)?;
        } else if event.target == atoms.timestamp {
            conn.change_property32(
                PropMode::REPLACE,
                event.requestor,
                property,
                AtomEnum::INTEGER,
                &[served.timestamp],
            )
            .map_err(platform)?;
        } else if let Some((_, data)) = served.data.iter().find(|(atom, _)| *atom == event.target) {
            if data.len() > INCR_THRESHOLD {
                conn.change_property32(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    atoms.incr,
                    &[data.len() as u32],
                )
                .map_err(platform)?;
                conn.change_window_attributes(
                    event.requestor,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
                )
                .map_err(platform)?;
                started = Some(IncrWrite {
                    requestor: event.requestor,
                    property,
                    target: event.target,
                    data: Arc::clone(data),
                    offset: 0,
                });
            } else {
                conn.change_property8(PropMode::REPLACE, event.requestor, property, event.target, data)
                    .map_err(platform)?;
            }
        } else {
            reply_property = 0;
        }
        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: event.time,
            requestor: event.requestor,
            selection: event.selection,
            target: event.target,
            property: reply_property,
        };
        conn.send_event(false, event.requestor, EventMask::NO_EVENT, notify)
            .map_err(platform)?;
        if let Some(write) = started {
            self.incr.insert((event.requestor, property), write);
        }
        Ok(())
    }

    /// The requestor deleted a chunk property; send the next INCR chunk, or
    /// the terminating zero-length property after the last one.
    fn property_deleted(&mut self, conn: &RustConnection, window: Window, atom: Atom) -> Result<(), ClipboardError> {
        let Some((requestor, property, target, offset, len, data)) = self.incr.get(&(window, atom)).map(|write| {
            (
                write.requestor,
                write.property,
                write.target,
                write.offset,
                write.data.len(),
                Arc::clone(&write.data),
            )
        }) else {
            return Ok(());
        };
        if offset >= len {
            conn.change_property8(PropMode::REPLACE, requestor, property, target, &[])
                .map_err(platform)?;
            self.incr.remove(&(window, atom));
            return Ok(());
        }
        let end = (offset + INCR_CHUNK).min(len);
        conn.change_property8(PropMode::REPLACE, requestor, property, target, &data[offset..end])
            .map_err(platform)?;
        if let Some(write) = self.incr.get_mut(&(window, atom)) {
            write.offset = end;
        }
        Ok(())
    }
}

enum ReadPhase {
    AwaitNotify,
    Incremental,
}
struct TargetRead {
    target: Atom,
    /// Per-conversion property atom. A cancelled conversion's late
    /// SelectionNotify must not be mistaken for the next conversion's reply,
    /// so each conversion uses a different atom from a small ring.
    property: Atom,
    phase: ReadPhase,
    buffer: Vec<u8>,
    deadline: Instant,
}
struct ReadState {
    owner: Window,
    owner_timestamp: Timestamp,
    queue: Vec<Atom>,
    index: usize,
    current: Option<TargetRead>,
    results: HashMap<Atom, Vec<u8>>,
    advertised: Vec<Atom>,
}

enum Command {
    Publish {
        candidates: Vec<(String, Vec<u8>)>,
        reply: Reply,
    },
}

pub(crate) struct Backend {
    state: Arc<State>,
    commands: mpsc::Sender<Command>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

pub(crate) fn backend() -> Result<Box<dyn ClipboardBackend>, ClipboardError> {
    let (commands, receiver) = mpsc::channel();
    let state = Arc::new(State {
        snapshot: Mutex::new(ClipSnapshot {
            items: Vec::new(),
            sensitivity: Sensitivity::Normal,
            change_count: 0,
        }),
        key: Mutex::new([0; 32]),
        change_count: AtomicU64::new(0),
        handlers: Mutex::new(Vec::new()),
        paused: AtomicBool::new(false),
        provider: Mutex::new(None),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let thread_state = Arc::clone(&state);
    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("oink-x11-clipboard".into())
        .spawn(move || match Worker::start(receiver, thread_state, thread_stop) {
            Ok(mut worker) => worker.run(),
            Err(error) => warn!(%error, "X11 clipboard worker unavailable"),
        })
        .map_err(|error| ClipboardError::Platform(format!("clipboard thread: {error}")))?;
    Ok(Box::new(Backend {
        state,
        commands,
        stop,
        thread: Mutex::new(Some(thread)),
    }))
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.lock().unwrap_or_else(|error| error.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

fn query_xfixes(conn: &RustConnection) -> Result<(), String> {
    conn.xfixes_query_version(5, 0)
        .map_err(|error| error.to_string())?
        .reply()
        .map_err(|error| error.to_string())?;
    Ok(())
}

struct Worker {
    conn: RustConnection,
    atoms: Atoms,
    window: Window,
    state: Arc<State>,
    commands: mpsc::Receiver<Command>,
    stop: Arc<AtomicBool>,
    server: Server,
    read: Option<ReadState>,
    pending_publish: Option<Reply>,
    xfixes: bool,
    last_owner: Window,
    last_timestamp: Timestamp,
    next_poll: Instant,
    next_probe: Instant,
    property_serial: u64,
}

impl Worker {
    fn start(
        commands: mpsc::Receiver<Command>,
        state: Arc<State>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, ClipboardError> {
        let (conn, screen_num) = x11rb::connect(None).map_err(platform)?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = Atoms::intern(&conn)?;
        let window = conn.generate_id().map_err(platform)?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(platform)?
        .check()
        .map_err(platform)?;
        // XFixes rejects requests until the client has negotiated a version.
        let xfixes = if oink_foundation::debug_env!(os "OINK_X11_NO_XFIXES").is_some() {
            info!("XFixes disabled by OINK_X11_NO_XFIXES; polling the X11 clipboard owner");
            false
        } else {
            match query_xfixes(&conn) {
                Ok(()) => match conn
                    .xfixes_select_selection_input(
                        root,
                        atoms.clipboard,
                        xfixes::SelectionEventMask::SET_SELECTION_OWNER,
                    )
                    .map_err(|error| error.to_string())
                    .and_then(|cookie| cookie.check().map_err(|error| error.to_string()))
                {
                    Ok(()) => true,
                    Err(error) => {
                        info!(%error, "XFixes unavailable; polling the X11 clipboard owner");
                        false
                    }
                },
                Err(error) => {
                    info!(%error, "XFixes unavailable; polling the X11 clipboard owner");
                    false
                }
            }
        };
        let mut worker = Self {
            conn,
            atoms,
            window,
            state,
            commands,
            stop,
            server: Server::default(),
            read: None,
            pending_publish: None,
            xfixes,
            last_owner: 0,
            last_timestamp: 0,
            next_poll: Instant::now(),
            next_probe: Instant::now() + PROBE_INTERVAL,
            property_serial: 0,
        };
        // Observe whatever the user copied before Oink started.
        worker.poll_owner_initial()?;
        info!("X11 clipboard worker started");
        Ok(worker)
    }

    fn run(&mut self) {
        while !self.stop.load(Ordering::Acquire) {
            while let Ok(command) = self.commands.try_recv() {
                let Command::Publish { candidates, reply } = command;
                self.publish(candidates, reply);
            }
            let mut idle = true;
            loop {
                let event = match self.conn.poll_for_event() {
                    Ok(event) => event,
                    Err(error) => {
                        warn!(%error, "X11 clipboard connection failed");
                        std::thread::sleep(Duration::from_millis(500));
                        break;
                    }
                };
                let Some(event) = event else { break };
                idle = false;
                if let Err(error) = self.handle_event(event) {
                    debug!(%error, "X11 clipboard event failed");
                }
            }
            self.drive_read();
            if let Err(error) = self.poll_owner() {
                debug!(%error, "X11 clipboard owner poll failed");
            }
            if let Err(error) = self.probe_selection_timestamp() {
                debug!(%error, "X11 clipboard timestamp probe failed");
            }
            if idle {
                std::thread::sleep(IDLE);
            }
        }
        info!("X11 clipboard worker stopped");
    }

    fn handle_event(&mut self, event: Event) -> Result<(), ClipboardError> {
        let result = match event {
            Event::SelectionRequest(event) => self.server.serve(&self.conn, &self.atoms, event),
            Event::SelectionNotify(event) => self.selection_notify(event),
            Event::PropertyNotify(event) => match event.state {
                Property::NEW_VALUE => self.property_new_value(&event),
                Property::DELETE => self.server.property_deleted(&self.conn, event.window, event.atom),
                _ => Ok(()),
            },
            Event::SelectionClear(event) => {
                if event.selection == self.atoms.clipboard {
                    self.server.served = None;
                    self.server.incr.clear();
                }
                Ok(())
            }
            Event::DestroyNotify(event) => {
                self.server.incr.retain(|(window, _), _| *window != event.window);
                Ok(())
            }
            Event::XfixesSelectionNotify(event) => self.owner_changed(event),
            Event::Error(error) => {
                debug!(?error, "X11 clipboard protocol error");
                Ok(())
            }
            _ => Ok(()),
        };
        // Requests are buffered; the next event we need may be a reply or a
        // server-generated notify, so push them out before polling again.
        let _ = self.conn.flush();
        result
    }

    fn owner_changed(&mut self, event: xfixes::SelectionNotifyEvent) -> Result<(), ClipboardError> {
        if event.selection != self.atoms.clipboard {
            return Ok(());
        }
        debug!(
            owner = event.owner,
            selection_timestamp = event.selection_timestamp,
            timestamp = event.timestamp,
            ours = self.server.served.as_ref().map(|served| served.timestamp),
            "X11 selection owner event"
        );
        if event.owner == 0 {
            self.clear_snapshot();
            self.last_owner = 0;
            self.last_timestamp = 0;
            return Ok(());
        }
        if event.owner == self.window
            && let Some(served) = self.server.served.as_ref()
            && event.selection_timestamp == served.timestamp
        {
            // Our own publication; publish() already started the read-back.
            return Ok(());
        }
        self.last_owner = event.owner;
        let timestamp = if event.selection_timestamp != 0 {
            event.selection_timestamp
        } else {
            event.timestamp
        };
        self.last_timestamp = timestamp;
        self.begin_read(event.owner, timestamp);
        Ok(())
    }

    fn poll_owner_initial(&mut self) -> Result<(), ClipboardError> {
        let owner = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(platform)?
            .reply()
            .map_err(platform)?
            .owner;
        self.last_owner = owner;
        if owner != 0 && self.read.is_none() {
            // Learn the timestamp first so the periodic probe knows which
            // revision the initial read captured.
            let timestamp = self.fetch_selection_timestamp()?.unwrap_or(0);
            self.last_timestamp = timestamp;
            self.begin_read(owner, timestamp);
        }
        Ok(())
    }

    /// Fallback for servers without the XFixes extension.
    fn poll_owner(&mut self) -> Result<(), ClipboardError> {
        if self.xfixes || Instant::now() < self.next_poll {
            return Ok(());
        }
        self.next_poll = Instant::now() + OWNER_POLL;
        let owner = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(platform)?
            .reply()
            .map_err(platform)?
            .owner;
        if owner == self.last_owner {
            return Ok(());
        }
        self.last_owner = owner;
        if owner == 0 {
            self.last_timestamp = 0;
            self.clear_snapshot();
        } else {
            let timestamp = self.fetch_selection_timestamp()?.unwrap_or(0);
            self.last_timestamp = timestamp;
            self.begin_read(owner, timestamp);
        }
        Ok(())
    }

    /// XFixes reports ownership changes but not a second copy by the same
    /// owner window; poll the selection TIMESTAMP so such a copy still reaches
    /// the peer. Skipped while a read is in flight or while Oink itself owns
    /// the selection.
    fn probe_selection_timestamp(&mut self) -> Result<(), ClipboardError> {
        if Instant::now() < self.next_probe {
            return Ok(());
        }
        self.next_probe = Instant::now() + PROBE_INTERVAL;
        if self.read.is_some() {
            return Ok(());
        }
        let owner = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(platform)?
            .reply()
            .map_err(platform)?
            .owner;
        if owner == 0 || owner == self.window || owner != self.last_owner {
            return Ok(());
        }
        let Some(timestamp) = self.fetch_selection_timestamp()? else {
            return Ok(());
        };
        if self.last_timestamp == 0 {
            self.last_timestamp = timestamp;
        } else if timestamp != self.last_timestamp && owner == self.last_owner && self.read.is_none() {
            debug!(
                timestamp,
                previous = self.last_timestamp,
                "X11 clipboard timestamp changed under the same owner"
            );
            self.last_timestamp = timestamp;
            self.begin_read(owner, timestamp);
        }
        Ok(())
    }

    /// Ask the current owner for its selection TIMESTAMP. Returns `None` when
    /// the owner refuses the conversion or does not answer in time.
    fn fetch_selection_timestamp(&mut self) -> Result<Option<Timestamp>, ClipboardError> {
        let property = self.atoms.probe_property;
        let _ = self.conn.delete_property(self.window, property);
        if let Err(error) =
            self.conn
                .convert_selection(self.window, self.atoms.clipboard, self.atoms.timestamp, property, 0u32)
        {
            debug!(%error, "X11 clipboard timestamp conversion failed");
            return Ok(None);
        }
        let _ = self.conn.flush();
        let deadline = Instant::now() + PROBE_TIMEOUT;
        while Instant::now() < deadline {
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                if let Event::SelectionNotify(notify) = &event
                    && notify.requestor == self.window
                    && notify.selection == self.atoms.clipboard
                    && notify.target == self.atoms.timestamp
                {
                    if notify.property == 0 {
                        return Ok(None);
                    }
                    let reply = self
                        .conn
                        .get_property(true, self.window, notify.property, AtomEnum::ANY, 0, 1)
                        .map_err(platform)?
                        .reply()
                        .map_err(platform)?;
                    return Ok(reply
                        .value32()
                        .and_then(|mut values| values.next())
                        .filter(|timestamp| *timestamp != 0));
                }
                if let Err(error) = self.handle_event(event) {
                    debug!(%error, "X11 clipboard event during timestamp probe");
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = self.conn.delete_property(self.window, property);
        Ok(None)
    }

    fn begin_read(&mut self, owner: Window, owner_timestamp: Timestamp) {
        debug!(owner, owner_timestamp, "begin X11 clipboard read");
        // An in-flight read describes the previous selection and is stale.
        if self.read.take().is_some()
            && let Some(reply) = self.pending_publish.take()
        {
            let _ = reply.send(Ok(self.state.change_count.load(Ordering::Acquire)));
        }
        self.read = Some(ReadState {
            owner,
            owner_timestamp,
            queue: vec![self.atoms.targets],
            index: 0,
            current: None,
            results: HashMap::new(),
            advertised: Vec::new(),
        });
        self.start_conversion();
    }

    fn start_conversion(&mut self) {
        let Some((target, deadline)) = self.next_target() else {
            self.finish_read();
            return;
        };
        debug!(target, "convert X11 clipboard target");
        let property = self.next_property();
        // A refused conversion must not leave the previous target's bytes in
        // the property, where the notify would read them as this target's.
        let _ = self.conn.delete_property(self.window, property);
        // `.err()` drops the cookie (and its connection borrow) before the
        // failure path needs `&mut self` for the next target.
        let error = self
            .conn
            .convert_selection(self.window, self.atoms.clipboard, target, property, 0u32)
            .err();
        let _ = self.conn.flush();
        match error {
            Some(error) => {
                debug!(%error, "X11 convert_selection failed");
                if let Some(read) = self.read.as_mut() {
                    read.index += 1;
                }
                self.start_conversion();
            }
            None => {
                if let Some(read) = self.read.as_mut() {
                    read.current = Some(TargetRead {
                        target,
                        property,
                        phase: ReadPhase::AwaitNotify,
                        buffer: Vec::new(),
                        deadline,
                    });
                }
            }
        }
    }

    fn next_property(&mut self) -> Atom {
        let property = self.atoms.selection_properties[(self.property_serial % 8) as usize];
        self.property_serial = self.property_serial.wrapping_add(1);
        property
    }

    fn next_target(&self) -> Option<(Atom, Instant)> {
        let read = self.read.as_ref()?;
        let target = *read.queue.get(read.index)?;
        let timeout = if target == self.atoms.targets {
            TARGETS_TIMEOUT
        } else {
            TARGET_TIMEOUT
        };
        Some((target, Instant::now() + timeout))
    }

    fn drive_read(&mut self) {
        if self.read.is_none() {
            return;
        }
        let timed_out = self
            .read
            .as_ref()
            .and_then(|read| read.current.as_ref())
            .is_some_and(|current| Instant::now() >= current.deadline);
        if timed_out {
            debug!("X11 clipboard conversion timed out");
            self.advance_target();
        }
    }

    fn selection_notify(&mut self, event: SelectionNotifyEvent) -> Result<(), ClipboardError> {
        if event.requestor != self.window || event.selection != self.atoms.clipboard {
            return Ok(());
        }
        let Some((target, property)) = self
            .read
            .as_ref()
            .and_then(|read| read.current.as_ref())
            .map(|current| (current.target, current.property))
        else {
            return Ok(());
        };
        if event.target != target {
            return Ok(());
        }
        if event.property == 0 {
            self.advance_target();
            return Ok(());
        }
        if event.property != property {
            return Ok(());
        }
        let reply = self
            .conn
            .get_property(true, self.window, property, AtomEnum::ANY, 0, MAX_PROPERTY_LONGS)
            .map_err(platform)?
            .reply()
            .map_err(platform)?;
        if reply.type_ == self.atoms.incr {
            if let Some(read) = self.read.as_mut()
                && let Some(current) = read.current.as_mut()
            {
                current.phase = ReadPhase::Incremental;
                current.buffer.clear();
                current.deadline = Instant::now() + INCR_TIMEOUT;
            }
        } else if reply.value.len() as u64 > MAX_CLIP_BYTES {
            debug!(
                bytes = reply.value.len(),
                "X11 clipboard representation exceeds the capture cap"
            );
            self.advance_target();
        } else {
            self.complete_target(reply.value);
        }
        Ok(())
    }

    fn property_new_value(
        &mut self,
        event: &x11rb::protocol::xproto::PropertyNotifyEvent,
    ) -> Result<(), ClipboardError> {
        if event.window != self.window {
            return Ok(());
        }
        let Some(property) = self
            .read
            .as_ref()
            .and_then(|read| read.current.as_ref())
            .filter(|current| matches!(current.phase, ReadPhase::Incremental))
            .map(|current| current.property)
        else {
            return Ok(());
        };
        if event.atom != property {
            return Ok(());
        }
        let reply = self
            .conn
            .get_property(true, self.window, property, AtomEnum::ANY, 0, MAX_PROPERTY_LONGS)
            .map_err(platform)?
            .reply()
            .map_err(platform)?;
        if reply.value.is_empty() {
            let buffer = self
                .read
                .as_ref()
                .and_then(|read| read.current.as_ref())
                .map(|current| current.buffer.clone())
                .unwrap_or_default();
            self.complete_target(buffer);
            return Ok(());
        }
        let over = self
            .read
            .as_ref()
            .and_then(|read| read.current.as_ref())
            .is_some_and(|current| current.buffer.len() + reply.value.len() > MAX_CLIP_BYTES as usize);
        if over {
            debug!("X11 INCR clipboard representation exceeds the capture cap");
            self.advance_target();
            return Ok(());
        }
        if let Some(read) = self.read.as_mut()
            && let Some(current) = read.current.as_mut()
        {
            current.buffer.extend_from_slice(&reply.value);
            current.deadline = Instant::now() + INCR_TIMEOUT;
        }
        Ok(())
    }

    fn advance_target(&mut self) {
        if let Some(read) = self.read.as_mut() {
            read.index += 1;
            read.current = None;
        }
        self.start_conversion();
    }

    fn complete_target(&mut self, bytes: Vec<u8>) {
        let Some(target) = self
            .read
            .as_ref()
            .and_then(|read| read.current.as_ref())
            .map(|current| current.target)
        else {
            return;
        };
        debug!(target, bytes = bytes.len(), "completed X11 clipboard target");
        if target == self.atoms.targets {
            let advertised = parse_atoms(&bytes);
            let queue = self.supported_targets(&advertised);
            if let Some(read) = self.read.as_mut() {
                read.advertised = advertised;
                read.queue = queue;
                read.index = 0;
                read.current = None;
            }
        } else if let Some(read) = self.read.as_mut() {
            read.results.insert(target, bytes);
            read.index += 1;
            read.current = None;
        }
        self.start_conversion();
    }

    fn supported_targets(&self, advertised: &[Atom]) -> Vec<Atom> {
        let mut queue = Vec::new();
        for candidates in [
            &[
                self.atoms.utf8_string,
                self.atoms.text_charset,
                self.atoms.text_plain,
                self.atoms.string,
            ][..],
            &[self.atoms.html][..],
            &[self.atoms.rtf, self.atoms.app_rtf][..],
            &[self.atoms.png][..],
            &[self.atoms.uri_list][..],
        ] {
            if let Some(atom) = candidates.iter().find(|atom| advertised.contains(atom)) {
                queue.push(*atom);
            }
        }
        queue
    }

    fn finish_read(&mut self) {
        let Some(read) = self.read.take() else {
            return;
        };
        let items = read_items(&self.atoms, &read.results);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&read.owner.to_le_bytes());
        hasher.update(&read.owner_timestamp.to_le_bytes());
        for atom in &read.advertised {
            hasher.update(&atom.to_le_bytes());
        }
        for atom in &read.queue {
            if let Some(bytes) = read.results.get(atom) {
                hasher.update(&atom.to_le_bytes());
                hasher.update(bytes);
            }
        }
        debug!(items = items.len(), "finish X11 clipboard read");
        let key = *hasher.finalize().as_bytes();
        let sensitivity = if read.advertised.contains(&self.atoms.password_hint) {
            Sensitivity::Concealed
        } else {
            Sensitivity::Normal
        };
        let count = self.state.bump();
        let snapshot = ClipSnapshot {
            items,
            sensitivity,
            change_count: count,
        };
        let provider = Arc::new(MemoryProvider::new(snapshot.items.clone()));
        *self.state.provider.lock().unwrap_or_else(|error| error.into_inner()) = Some(provider);
        *self.state.key.lock().unwrap_or_else(|error| error.into_inner()) = key;
        *self.state.snapshot.lock().unwrap_or_else(|error| error.into_inner()) = snapshot;
        self.state.notify();
        if let Some(reply) = self.pending_publish.take() {
            let _ = reply.send(Ok(count));
        }
    }

    fn clear_snapshot(&mut self) {
        self.read = None;
        let count = self.state.bump();
        *self.state.provider.lock().unwrap_or_else(|error| error.into_inner()) = None;
        *self.state.key.lock().unwrap_or_else(|error| error.into_inner()) = [0; 32];
        *self.state.snapshot.lock().unwrap_or_else(|error| error.into_inner()) = ClipSnapshot {
            items: Vec::new(),
            sensitivity: Sensitivity::Normal,
            change_count: count,
        };
        self.state.notify();
        if let Some(reply) = self.pending_publish.take() {
            let _ = reply.send(Ok(count));
        }
    }

    fn publish(&mut self, candidates: Vec<(String, Vec<u8>)>, reply: Reply) {
        let mut data: Vec<(Atom, Arc<[u8]>)> = Vec::new();
        let mut targets: Vec<Atom> = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0usize;
        for (mime, bytes) in candidates {
            if total + bytes.len() > MAX_CLIP_BYTES as usize {
                warn!(mime, "X11 clipboard publication exceeds the size cap");
                break;
            }
            total += bytes.len();
            let bytes: Arc<[u8]> = bytes.into();
            for atom in self.atoms.mime_atoms(&mime) {
                if seen.insert(atom) {
                    targets.push(atom);
                    data.push((atom, Arc::clone(&bytes)));
                }
            }
        }
        if targets.is_empty() {
            let _ = reply.send(Err("clipboard write has no usable representations".into()));
            return;
        }
        let timestamp = self.server_time();
        if let Err(error) = self.set_owner(timestamp) {
            let _ = reply.send(Err(error.to_string()));
            return;
        }
        self.server.served = Some(Served {
            data,
            targets,
            timestamp,
        });
        self.server.incr.clear();
        self.read = None;
        self.last_owner = self.window;
        debug!(timestamp, "X11 clipboard ownership taken");
        self.pending_publish = Some(reply);
        self.begin_read(self.window, timestamp);
    }

    fn set_owner(&mut self, timestamp: Timestamp) -> Result<(), ClipboardError> {
        self.conn
            .set_selection_owner(self.window, self.atoms.clipboard, timestamp)
            .map_err(platform)?
            .check()
            .map_err(platform)?;
        let owner = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(platform)?
            .reply()
            .map_err(platform)?
            .owner;
        if owner != self.window {
            return Err(ClipboardError::Platform("another client took the clipboard".into()));
        }
        Ok(())
    }

    /// A real server timestamp, required by ICCCM for ownership and transfers.
    fn server_time(&mut self) -> Timestamp {
        let _ = self.conn.change_property8(
            PropMode::APPEND,
            self.window,
            self.atoms.time_property,
            AtomEnum::STRING,
            &[],
        );
        let _ = self.conn.flush();
        let deadline = Instant::now() + SERVER_TIME_TIMEOUT;
        while Instant::now() < deadline {
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                if let Event::PropertyNotify(notify) = &event
                    && notify.window == self.window
                    && notify.atom == self.atoms.time_property
                {
                    return notify.time;
                }
                if let Err(error) = self.handle_event(event) {
                    debug!(%error, "X11 event during timestamp query");
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        0
    }
}

fn parse_atoms(bytes: &[u8]) -> Vec<Atom> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_ne_bytes(*chunk))
        .collect()
}

fn read_items(atoms: &Atoms, results: &HashMap<Atom, Vec<u8>>) -> Vec<ClipData> {
    let mut items = Vec::new();
    for atom in [atoms.utf8_string, atoms.text_charset, atoms.text_plain, atoms.string] {
        let Some(bytes) = results.get(&atom) else { continue };
        match String::from_utf8(bytes.clone()) {
            Ok(text) => {
                items.push(ClipData::Text(text));
                break;
            }
            Err(error) => debug!(%error, "X11 clipboard text is not UTF-8"),
        }
    }
    if let Some(bytes) = results.get(&atoms.html)
        && let Ok(html) = String::from_utf8(bytes.clone())
    {
        items.push(ClipData::Html(html));
    }
    if let Some(bytes) = results.get(&atoms.rtf).or_else(|| results.get(&atoms.app_rtf)) {
        items.push(ClipData::Rtf(bytes.clone()));
    }
    if let Some(bytes) = results.get(&atoms.png) {
        items.push(ClipData::Png(bytes.clone()));
    }
    if let Some(bytes) = results.get(&atoms.uri_list) {
        let entries = parse_uri_list(bytes);
        if !entries.is_empty() {
            items.push(ClipData::Files(entries));
        }
    }
    items
}

impl Backend {
    fn publish_all(&self, candidates: Vec<(String, Vec<u8>)>) -> Result<u64, ClipboardError> {
        let (reply, response) = mpsc::channel();
        self.commands
            .send(Command::Publish { candidates, reply })
            .map_err(|_| ClipboardError::Platform("X11 clipboard worker stopped".into()))?;
        match response.recv_timeout(PUBLISH_TIMEOUT) {
            Ok(Ok(count)) => Ok(count),
            Ok(Err(error)) => Err(ClipboardError::Platform(error)),
            Err(_) => {
                warn!("X11 clipboard write did not produce a selection event in time");
                Ok(self.change_count())
            }
        }
    }
}

impl ClipboardBackend for Backend {
    fn change_count(&self) -> u64 {
        self.state.change_count.load(Ordering::Acquire)
    }

    fn clipboard_key(&self) -> std::io::Result<[u8; 32]> {
        Ok(*self.state.key.lock().unwrap_or_else(|error| error.into_inner()))
    }

    fn read(&self) -> Result<ClipSnapshot, ClipboardError> {
        Ok(self
            .state
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone())
    }

    fn capture(&self, _data: &std::path::Path) -> Result<crate::CapturedClipboard, ClipboardError> {
        let snapshot = self.read()?;
        let provider = self
            .state
            .provider
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(crate::CapturedClipboard {
            snapshot,
            content: provider.map(|provider| provider as Arc<dyn Provider>),
        })
    }

    fn write(&self, items: &[ClipData], _sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
        let mut candidates = Vec::new();
        for item in items {
            match item {
                ClipData::Text(text) => candidates.push(("text/plain".to_string(), text.clone().into_bytes())),
                ClipData::Html(html) => candidates.push(("text/html".to_string(), html.clone().into_bytes())),
                ClipData::Rtf(rtf) => candidates.push(("application/rtf".to_string(), rtf.clone())),
                ClipData::Png(png) => candidates.push(("image/png".to_string(), png.clone())),
                ClipData::Files(files) => {
                    if let Some(uris) = file_uri_list(files) {
                        candidates.push(("text/uri-list".to_string(), uris));
                    }
                }
                _ => {}
            }
        }
        self.publish_all(candidates)
    }

    fn write_native(&self, spec: NativeSpec) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, Arc::new(|| Ok(())), Arc::new(|| Ok(())))
    }

    fn write_native_guarded(&self, spec: NativeSpec, guard: ReaderGuard) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, guard, Arc::new(|| Ok(())))
    }

    fn write_native_cancellable(
        &self,
        mut spec: NativeSpec,
        guard: ReaderGuard,
        current: ReaderGuard,
    ) -> Result<u64, ClipboardError> {
        // X11 has no lazy clipboard-file API either: a paste needs real local
        // paths, so materialize received files once before publishing them.
        if spec.files.iter().any(|entry| entry.local_path.is_none()) {
            materialize_received_files(&mut spec);
        }
        let mut candidates: Vec<(String, Vec<u8>)> = Vec::new();
        if let Some(uris) = file_uri_list(&spec.files) {
            candidates.push(("text/uri-list".to_string(), uris));
        }
        for item in &spec.inventory.items {
            for rep in &item.representations {
                let Some(standard) = rep.standard else { continue };
                let mime = match standard {
                    StandardFormat::Text => "text/plain",
                    StandardFormat::Html => "text/html",
                    StandardFormat::Rtf => "application/rtf",
                    StandardFormat::Png => "image/png",
                    _ => continue,
                };
                let bytes = match &rep.data {
                    RepresentationData::Inline(bytes) => bytes.clone(),
                    RepresentationData::Reader { .. } => {
                        current_check(&current)?;
                        let mut reader = spec
                            .contents
                            .open(rep.id)
                            .map_err(|error| ClipboardError::ContentUnavailable(content::reason(&error)))?;
                        content::read_all(&mut reader)
                            .map_err(|error| ClipboardError::ContentUnavailable(content::reason(&error)))?
                    }
                    _ => continue,
                };
                candidates.push((mime.to_string(), bytes));
            }
        }
        if candidates.is_empty() {
            warn!("clipboard write has no usable representations");
            return Err(ClipboardError::Unsupported);
        }
        guard_check(&guard)?;
        current_check(&current)?;
        self.publish_all(candidates)
    }

    fn watch(&self, on_change: crate::ChangeHandler) -> Result<(), ClipboardError> {
        self.state
            .handlers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(on_change);
        Ok(())
    }

    fn set_watch_paused(&self, paused: bool) -> Result<(), ClipboardError> {
        self.state.paused.store(paused, Ordering::Release);
        Ok(())
    }
}

/// Publishes an explicit file list as the regular selection, then keeps serving
/// it from a detached thread until another client takes the selection. The UI
/// process performs this directly, exactly like the Wayland `wl-copy` server.
pub(crate) fn publish_files(paths: &[std::path::PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("no files selected".into());
    }
    let mut uris = Vec::with_capacity(paths.len());
    for path in paths {
        if !path.is_absolute() {
            return Err(format!("not an absolute path: {}", path.display()));
        }
        uris.push(format!("file://{}", uri_encode(&path.to_string_lossy())));
    }
    let data: Arc<[u8]> = (uris.join("\r\n") + "\r\n").into_bytes().into();
    let (conn, screen_num) = x11rb::connect(None).map_err(|error| error.to_string())?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms::intern(&conn).map_err(|error| error.to_string())?;
    let window = conn.generate_id().map_err(|error| error.to_string())?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
    )
    .map_err(|error| error.to_string())?
    .check()
    .map_err(|error| error.to_string())?;
    let timestamp = server_time_once(&conn, window, atoms.time_property);
    conn.set_selection_owner(window, atoms.clipboard, timestamp)
        .map_err(|error| error.to_string())?
        .check()
        .map_err(|error| error.to_string())?;
    let owner = conn
        .get_selection_owner(atoms.clipboard)
        .map_err(|error| error.to_string())?
        .reply()
        .map_err(|error| error.to_string())?
        .owner;
    if owner != window {
        return Err("another client took the clipboard".into());
    }
    let mut server = Server {
        served: Some(Served {
            data: vec![(atoms.uri_list, data)],
            targets: vec![atoms.uri_list],
            timestamp,
        }),
        ..Default::default()
    };
    std::thread::Builder::new()
        .name("oink-x11-publish".into())
        .spawn(move || {
            loop {
                let mut idle = true;
                loop {
                    let event = match conn.poll_for_event() {
                        Ok(event) => event,
                        Err(_) => return,
                    };
                    let Some(event) = event else { break };
                    idle = false;
                    match event {
                        Event::SelectionRequest(event) => {
                            let _ = server.serve(&conn, &atoms, event);
                        }
                        Event::PropertyNotify(event) if event.state == Property::DELETE => {
                            let _ = server.property_deleted(&conn, event.window, event.atom);
                        }
                        Event::SelectionClear(event) if event.selection == atoms.clipboard => return,
                        Event::DestroyNotify(event) => {
                            server.incr.retain(|(window, _), _| *window != event.window);
                        }
                        _ => {}
                    }
                }
                let _ = conn.flush();
                if idle {
                    std::thread::sleep(IDLE);
                }
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn server_time_once(conn: &RustConnection, window: Window, atom: Atom) -> Timestamp {
    let _ = conn.change_property8(PropMode::APPEND, window, atom, AtomEnum::STRING, &[]);
    let _ = conn.flush();
    let deadline = Instant::now() + SERVER_TIME_TIMEOUT;
    while Instant::now() < deadline {
        while let Ok(Some(event)) = conn.poll_for_event() {
            if let Event::PropertyNotify(notify) = event
                && notify.window == window
                && notify.atom == atom
            {
                return notify.time;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_logs() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();
    }

    #[test]
    fn parses_target_atom_lists() {
        let bytes = [97, 0, 0, 0, 98, 0, 0, 0];
        assert_eq!(parse_atoms(&bytes), vec![97, 98]);
        assert!(parse_atoms(&[1, 2, 3]).is_empty());
    }

    /// Live probe against an X server:
    ///   DISPLAY=:99 OINK_X11_CLIP_TEST=1 \
    ///     cargo test -p oink-clipboard x11_
    #[test]
    fn x11_roundtrip_when_requested() {
        if std::env::var_os("OINK_X11_CLIP_TEST").is_none() || std::env::var_os("DISPLAY").is_none() {
            return;
        }
        init_logs();
        let backend = backend().expect("X11 clipboard backend");
        let text = "oink x11 roundtrip";
        let count = backend
            .write(&[ClipData::Text(text.into())], Sensitivity::Normal)
            .expect("write the X11 selection");
        assert!(count > 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = backend.read().expect("read snapshot");
            if snapshot
                .items
                .iter()
                .any(|item| matches!(item, ClipData::Text(value) if value == text))
            {
                break;
            }
            assert!(Instant::now() < deadline, "selection read back in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn x11_large_roundtrip_uses_incr_when_requested() {
        if std::env::var_os("OINK_X11_CLIP_TEST").is_none() || std::env::var_os("DISPLAY").is_none() {
            return;
        }
        init_logs();
        let backend = backend().expect("X11 clipboard backend");
        let text = "x".repeat(300 * 1024);
        backend
            .write(&[ClipData::Text(text.clone())], Sensitivity::Normal)
            .expect("write the large X11 selection");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = backend.read().expect("read snapshot");
            if let Some(ClipData::Text(value)) = snapshot.items.first()
                && value.len() == text.len()
            {
                assert!(value == &text);
                break;
            }
            assert!(Instant::now() < deadline, "large selection read back in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Same-owner re-copy: XFixes does not report it, so the worker probes the
    /// selection TIMESTAMP. `OINK_X11_NO_XFIXES=1` additionally forces the
    /// owner-polling fallback path.
    #[test]
    fn x11_same_owner_recopy_is_detected_when_requested() {
        if std::env::var_os("OINK_X11_CLIP_TEST").is_none() || std::env::var_os("DISPLAY").is_none() {
            return;
        }
        init_logs();
        let backend = backend().expect("X11 clipboard backend");
        let first = b"oink same-owner first".to_vec();
        let second = b"oink same-owner second".to_vec();
        let (updates, update_rx) = mpsc::channel::<(Vec<u8>, Timestamp)>();
        let (ready, owner_ready) = mpsc::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let first_for_thread = first.clone();
        let thread = std::thread::Builder::new()
            .name("oink-x11-owner-test".into())
            .spawn(move || {
                let Ok((conn, screen_num)) = x11rb::connect(None) else {
                    return;
                };
                let root = conn.setup().roots[screen_num].root;
                let Ok(atoms) = Atoms::intern(&conn) else {
                    return;
                };
                let Ok(window) = conn.generate_id() else {
                    return;
                };
                if conn
                    .create_window(
                        COPY_DEPTH_FROM_PARENT,
                        window,
                        root,
                        0,
                        0,
                        1,
                        1,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        COPY_FROM_PARENT,
                        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
                    )
                    .is_err()
                {
                    return;
                }
                let timestamp = server_time_once(&conn, window, atoms.time_property);
                if conn.set_selection_owner(window, atoms.clipboard, timestamp).is_err() {
                    return;
                }
                let _ = conn.flush();
                let mut server = Server {
                    served: Some(Served {
                        data: vec![(atoms.utf8_string, Arc::from(first_for_thread))],
                        targets: vec![atoms.utf8_string],
                        timestamp,
                    }),
                    incr: HashMap::new(),
                };
                let _ = ready.send(());
                while !thread_stop.load(Ordering::Acquire) {
                    while let Ok((text, timestamp)) = update_rx.try_recv() {
                        server.served = Some(Served {
                            data: vec![(atoms.utf8_string, Arc::from(text))],
                            targets: vec![atoms.utf8_string],
                            timestamp,
                        });
                        let _ = conn.set_selection_owner(window, atoms.clipboard, timestamp);
                        let _ = conn.flush();
                    }
                    while let Ok(Some(event)) = conn.poll_for_event() {
                        match event {
                            Event::SelectionRequest(event) => {
                                let _ = server.serve(&conn, &atoms, event);
                            }
                            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                                let _ = server.property_deleted(&conn, event.window, event.atom);
                            }
                            Event::SelectionClear(event) if event.selection == atoms.clipboard => {
                                return;
                            }
                            _ => {}
                        }
                    }
                    let _ = conn.flush();
                    std::thread::sleep(IDLE);
                }
            })
            .expect("owner thread");
        owner_ready.recv_timeout(Duration::from_secs(2)).expect("owner ready");
        let wait_for = |expected: &str, seconds: u64| {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            loop {
                let snapshot = backend.read().expect("read snapshot");
                if snapshot
                    .items
                    .iter()
                    .any(|item| matches!(item, ClipData::Text(value) if value == expected))
                {
                    return;
                }
                assert!(Instant::now() < deadline, "selection did not become {expected:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for(std::str::from_utf8(&first).unwrap(), 3);

        let (timestamp_conn, timestamp_screen) = x11rb::connect(None).expect("timestamp connection");
        let timestamp_window = timestamp_conn.generate_id().expect("timestamp window");
        timestamp_conn
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                timestamp_window,
                timestamp_conn.setup().roots[timestamp_screen].root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .expect("create timestamp window");
        let atoms = Atoms::intern(&timestamp_conn).expect("timestamp atoms");
        let timestamp = server_time_once(&timestamp_conn, timestamp_window, atoms.time_property);
        assert_ne!(timestamp, 0, "server timestamp");
        updates.send((second.clone(), timestamp)).expect("send update");
        wait_for(std::str::from_utf8(&second).unwrap(), 6);
        stop.store(true, Ordering::Release);
        let _ = thread.join();
    }

    #[test]
    fn x11_publishes_files_when_requested() {
        if std::env::var_os("OINK_X11_CLIP_TEST").is_none() || std::env::var_os("DISPLAY").is_none() {
            return;
        }
        init_logs();
        let backend = backend().expect("X11 clipboard backend");
        let path = std::env::temp_dir().join(format!("oink-x11-publish-{}.txt", std::process::id()));
        std::fs::write(&path, b"oink").unwrap();
        publish_files(std::slice::from_ref(&path)).expect("publish the file list");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = backend.read().expect("read snapshot");
            let found = snapshot.items.iter().any(|item| {
                matches!(item, ClipData::Files(entries) if entries.iter().any(|entry| entry.local_path.as_deref() == Some(path.as_path())))
            });
            if found {
                break;
            }
            assert!(Instant::now() < deadline, "file selection read back in time");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&path);
    }
}
