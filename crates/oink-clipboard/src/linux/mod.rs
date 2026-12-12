//! Linux/Wayland clipboard backend.
//!
//! Wayland has no legacy global clipboard API, but compositors implement
//! `wlr-data-control-unstable-v1` (KWin and COSMIC both expose v2). The
//! `wl-clipboard-rs` crate wraps it with a selection watcher and a background
//! clipboard server, so this backend:
//!
//! - watches the regular selection, reads the portable MIME types, and keeps
//!   one immutable snapshot plus a monotonically increasing change counter;
//! - publishes remote content by serving one best representation (text, HTML,
//!   RTF, PNG, or a file URI list) through the same protocol.
//!
//! Wayland selections carry no change counter and no multi-item structure:
//! one selection is one item with several MIME representations. Rich text is
//! therefore published as a single representation (the alias set for text is
//! still offered), and files are exposed as `text/uri-list`.

use std::{
    collections::HashMap,
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use oink_foundation::{
    clipboard::{ClipData, ClipPlatform, ClipSnapshot, FileEntry, Sensitivity},
    content::{
        ClipId, ContentItem, ItemId, Medium, NativeFormat, NodeId, OfferId, Representation, RepresentationData,
        RepresentationId, StandardFormat,
    },
};
use tracing::{debug, info, warn};
use wl_clipboard_rs::watch::{ClipboardEvent, ClipboardType, Watcher};

use crate::{
    ClipboardBackend, ClipboardError, NativeSpec,
    content::{
        self, Provider, Translator,
        namespace::{Local, Namespace},
    },
    model::Inventory,
};

mod x11;

/// Chooses the session's native clipboard protocol. XWayland also exports a
/// `DISPLAY`; [`LinuxSession`](oink_foundation::desktop::LinuxSession) resolves
/// that ambiguity in favour of Wayland.
pub(crate) fn backend() -> Result<Box<dyn ClipboardBackend>, ClipboardError> {
    if matches!(
        oink_foundation::desktop::linux_session(),
        oink_foundation::desktop::LinuxSession::X11
    ) {
        x11::backend()
    } else {
        wayland_backend()
    }
}

/// Eager clipboard capture cap. Larger data stays on the source application's
/// side and is not advertised to peers.
pub(super) const MAX_CLIP_BYTES: u64 = 32 * 1024 * 1024;
/// A received file selection is downloaded before it can be published as
/// `text/uri-list`, because Wayland has no lazy clipboard-file API. Bound that
/// eager work per selection; anything larger stays unpublishable with a warning.
/// 8 GiB covers ordinary archives and disk images while still keeping a stray
/// huge copy from filling the cache disk.
pub(super) const MAX_RECEIVED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

const TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
const HTML_MIMES: &[&str] = &["text/html", "text/html;charset=utf-8"];
const RTF_MIMES: &[&str] = &["text/rtf", "application/rtf"];
const PNG_MIMES: &[&str] = &["image/png"];
const URI_MIMES: &[&str] = &["text/uri-list"];

struct State {
    snapshot: Mutex<ClipSnapshot>,
    key: Mutex<[u8; 32]>,
    change_count: AtomicU64,
    handlers: Mutex<Vec<crate::ChangeHandler>>,
    paused: AtomicBool,
    stop: AtomicBool,
    cancel: Mutex<Option<wl_clipboard_rs::watch::CancelHandle>>,
    /// Provider for the current snapshot, so capture() never re-reads Wayland.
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

pub(crate) struct Backend {
    state: Arc<State>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn wayland_backend() -> Result<Box<dyn ClipboardBackend>, ClipboardError> {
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
        stop: AtomicBool::new(false),
        cancel: Mutex::new(None),
        provider: Mutex::new(None),
    });
    let thread_state = Arc::clone(&state);
    let thread = std::thread::Builder::new()
        .name("oink-clipboard".into())
        .spawn(move || watch_thread(thread_state))
        .map_err(|error| ClipboardError::Platform(format!("clipboard thread: {error}")))?;
    Ok(Box::new(Backend {
        state,
        thread: Mutex::new(Some(thread)),
    }))
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(cancel) = self
            .state
            .cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            cancel.cancel();
        }
        if let Some(thread) = self.thread.lock().unwrap_or_else(|error| error.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

fn watch_thread(state: Arc<State>) {
    let mut watcher = match Watcher::new(ClipboardType::Regular, wl_clipboard_rs::paste::Seat::Unspecified) {
        Ok(watcher) => watcher,
        Err(error) => {
            warn!(%error, "Wayland clipboard watcher unavailable");
            return;
        }
    };
    *state.cancel.lock().unwrap_or_else(|error| error.into_inner()) = Some(watcher.cancel_handle());
    info!("Wayland clipboard watcher started");

    while !state.stop.load(Ordering::Acquire) {
        match watcher.next_event() {
            Ok(Some(ClipboardEvent::Changed {
                mime_types, mut offer, ..
            })) => {
                let (items, sensitivity, identity) = read_offer(&mime_types, &mut offer);
                let count = state.bump();
                let snapshot = ClipSnapshot {
                    items,
                    sensitivity,
                    change_count: count,
                };
                let provider = Arc::new(MemoryProvider::new(snapshot.items.clone()));
                *state.provider.lock().unwrap_or_else(|error| error.into_inner()) = Some(provider);
                *state.key.lock().unwrap_or_else(|error| error.into_inner()) = identity;
                *state.snapshot.lock().unwrap_or_else(|error| error.into_inner()) = snapshot;
                state.notify();
            }
            Ok(Some(ClipboardEvent::Cleared { .. })) => {
                let count = state.bump();
                *state.provider.lock().unwrap_or_else(|error| error.into_inner()) = None;
                *state.key.lock().unwrap_or_else(|error| error.into_inner()) = [0; 32];
                *state.snapshot.lock().unwrap_or_else(|error| error.into_inner()) = ClipSnapshot {
                    items: Vec::new(),
                    sensitivity: Sensitivity::Normal,
                    change_count: count,
                };
                state.notify();
            }
            Ok(None) => break,
            Err(error) => {
                warn!(%error, "Wayland clipboard watch failed");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    debug!("Wayland clipboard watcher stopped");
}

/// Reads the supported representations of one selection.
fn read_offer(
    mime_types: &[String],
    offer: &mut wl_clipboard_rs::watch::Offer<'_>,
) -> (Vec<ClipData>, Sensitivity, [u8; 32]) {
    let has = |candidates: &[&'static str]| {
        candidates
            .iter()
            .copied()
            .find(|mime| mime_types.iter().any(|offered| offered == mime))
    };
    let has_password_hint = mime_types.iter().any(|mime| {
        mime.eq_ignore_ascii_case("x-kde-passwordManagerHint") || mime.eq_ignore_ascii_case("x-gnome-privacy-hint")
    });
    let mut hash = blake3::Hasher::new();
    for mime in mime_types {
        hash.update(mime.as_bytes());
        hash.update(&[0]);
    }

    let mut items = Vec::new();
    for (candidates, kind) in [
        (TEXT_MIMES, Kind::Text),
        (HTML_MIMES, Kind::Html),
        (RTF_MIMES, Kind::Rtf),
        (PNG_MIMES, Kind::Png),
        (URI_MIMES, Kind::Uris),
    ] {
        let Some(mime) = has(candidates) else { continue };
        match read_mime(offer, mime) {
            Ok(bytes) => {
                hash.update(mime.as_bytes());
                hash.update(&bytes);
                match kind {
                    Kind::Text => match String::from_utf8(bytes) {
                        Ok(text) => items.push(ClipData::Text(text)),
                        Err(error) => debug!(%error, "clipboard text is not UTF-8"),
                    },
                    Kind::Html => match String::from_utf8(bytes) {
                        Ok(html) => items.push(ClipData::Html(html)),
                        Err(error) => debug!(%error, "clipboard HTML is not UTF-8"),
                    },
                    Kind::Rtf => items.push(ClipData::Rtf(bytes)),
                    Kind::Png => items.push(ClipData::Png(bytes)),
                    Kind::Uris => {
                        let entries = parse_uri_list(&bytes);
                        if !entries.is_empty() {
                            items.push(ClipData::Files(entries));
                        }
                    }
                }
            }
            Err(error) => debug!(%error, mime, "clipboard representation unavailable"),
        }
    }

    let sensitivity = if has_password_hint {
        Sensitivity::Concealed
    } else {
        Sensitivity::Normal
    };
    (items, sensitivity, *hash.finalize().as_bytes())
}

enum Kind {
    Text,
    Html,
    Rtf,
    Png,
    Uris,
}

fn read_mime(offer: &mut wl_clipboard_rs::watch::Offer<'_>, mime: &str) -> Result<Vec<u8>, String> {
    let reader = offer.receive(mime).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    reader
        .take(MAX_CLIP_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_CLIP_BYTES {
        return Err("clipboard representation exceeds the capture cap".into());
    }
    Ok(bytes)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(super) fn parse_uri_list(bytes: &[u8]) -> Vec<FileEntry> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(path) = line.strip_prefix("file://") else {
            continue;
        };
        let Some(path) = percent_decode(path) else { continue };
        let path = std::path::PathBuf::from(path);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        entries.push(FileEntry {
            path: name,
            is_dir: metadata.is_dir(),
            size: metadata.len(),
            modified_ms: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as i64),
            local_path: Some(path),
        });
    }
    entries
}

/// In-memory provider for the snapshot captured from Wayland.
pub(super) struct MemoryProvider {
    inventory: Inventory,
    bytes: HashMap<RepresentationId, Vec<u8>>,
    files: Option<Arc<Local>>,
}

fn wayland_inventory(items: &[ClipData]) -> Inventory {
    let mut representations = Vec::new();
    let mut bytes = HashMap::new();
    let mut next = 0u32;
    let mut push = |format: &str, standard: StandardFormat, data: Vec<u8>| {
        let id = RepresentationId(next);
        next += 1;
        representations.push(Representation {
            id,
            format: NativeFormat::Unknown(format!("wayland:{format}")),
            medium: Medium::Bytes,
            aspect: 1,
            index: -1,
            standard: Some(standard),
            data: RepresentationData::Inline(data.clone()),
        });
        bytes.insert(id, data);
    };
    let has_files = items.iter().any(|item| matches!(item, ClipData::Files(_)));
    // A file manager's image/png flavor for a copied PNG file is usually a
    // small thumbnail, not the image. Read the file itself first; that
    // representation must win the MIME dedupe on the receiving side.
    let mut has_png_file = false;
    for item in items {
        let ClipData::Files(entries) = item else { continue };
        for entry in entries {
            let Some(path) = entry.local_path.as_deref() else {
                continue;
            };
            if !path
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("png"))
            {
                continue;
            }
            has_png_file = true;
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_CLIP_BYTES {
                continue;
            }
            if let Ok(image) = std::fs::read(path) {
                push("image/png", StandardFormat::Png, image);
            }
        }
    }
    for item in items {
        match item {
            // File managers commonly offer the same selection as both
            // text/uri-list and a plain-text list of its source paths. The
            // plain-text flavor must not become a pasteable remote path when
            // the file namespace is present.
            ClipData::Text(text)
                if has_files
                    && text
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .all(|line| line.starts_with("file://")) =>
            {
                continue;
            }
            ClipData::Text(text) => push("text/plain", StandardFormat::Text, text.clone().into_bytes()),
            ClipData::Html(html) => push("text/html", StandardFormat::Html, html.clone().into_bytes()),
            ClipData::Rtf(rtf) => push("application/rtf", StandardFormat::Rtf, rtf.clone()),
            // A copied PNG file already contributed its own bytes above.
            ClipData::Png(_) if has_png_file => {}
            ClipData::Png(png) => push("image/png", StandardFormat::Png, png.clone()),
            // No text/uri-list: its file:// URLs name source-machine paths.
            // The provider's file namespace carries the actual files.
            ClipData::Files(_) => {}
            _ => {}
        }
    }
    Inventory {
        id: OfferId {
            clip: ClipId {
                origin: oink_foundation::DeviceId([0; 32]),
                seq: 0,
            },
            generation: 0,
        },
        platform: ClipPlatform::Unknown,
        items: if representations.is_empty() {
            Vec::new()
        } else {
            vec![ContentItem {
                id: ItemId(0),
                virtual_files: false,
                file: None,
                representations,
            }]
        },
        roots: Vec::new(),
    }
}

pub(super) fn uri_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

impl MemoryProvider {
    pub(super) fn new(items: Vec<ClipData>) -> Self {
        let mut inventory = wayland_inventory(&items);
        let mut roots = Vec::new();
        for item in &items {
            let ClipData::Files(entries) = item else { continue };
            for entry in entries {
                let Some(path) = entry.local_path.as_ref() else {
                    continue;
                };
                roots.push((NodeId(roots.len() as u64 + 1), path.clone()));
            }
        }
        let files = if roots.is_empty() {
            None
        } else {
            Local::clipboard(roots).ok()
        };
        if let Some(files) = files.as_ref() {
            let first = inventory
                .items
                .iter()
                .flat_map(|item| item.representations.iter())
                .map(|representation| representation.id.0 + 1)
                .max()
                .unwrap_or(0);
            for (offset, root) in files.roots().iter().enumerate() {
                let id = RepresentationId(first + offset as u32);
                inventory.items.push(ContentItem {
                    id: ItemId(inventory.items.len() as u32),
                    virtual_files: false,
                    file: Some(root.id),
                    representations: vec![Representation {
                        id,
                        format: NativeFormat::Unknown("wayland:file".into()),
                        medium: Medium::Bytes,
                        aspect: 1,
                        index: -1,
                        standard: None,
                        data: RepresentationData::File(root.id),
                    }],
                });
            }
            inventory = inventory.with_roots(files.roots());
        }
        let bytes = inventory
            .items
            .iter()
            .flat_map(|item| &item.representations)
            .filter_map(|rep| match &rep.data {
                RepresentationData::Inline(data) => Some((rep.id, data.clone())),
                _ => None,
            })
            .collect();
        Self {
            inventory,
            bytes,
            files,
        }
    }
}

impl Provider for MemoryProvider {
    fn inventory(&self) -> Inventory {
        self.inventory.clone()
    }

    fn open(&self, representation: RepresentationId) -> std::io::Result<crate::FileReader> {
        let bytes = self
            .bytes
            .get(&representation)
            .ok_or_else(|| content::unavailable(oink_foundation::content::Unavailable::NoSuchItem))?;
        Ok(Box::new(std::io::Cursor::new(bytes.clone())))
    }

    fn namespace(&self) -> Option<Arc<dyn Namespace>> {
        self.files.clone().map(|files| files as Arc<dyn Namespace>)
    }

    fn translator(&self) -> Arc<dyn Translator> {
        Arc::new(LinuxTranslator)
    }
}

struct LinuxTranslator;

impl Translator for LinuxTranslator {
    fn standard(&self, representation: &Representation, bytes: &[u8]) -> std::io::Result<Vec<ClipData>> {
        content::decode_standard(representation, bytes)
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

    fn write(&self, items: &[ClipData], sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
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
        self.publish_all(candidates, sensitivity == Sensitivity::Concealed)
    }

    fn write_native(&self, spec: NativeSpec) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, Arc::new(|| Ok(())), Arc::new(|| Ok(())))
    }

    fn write_native_guarded(
        &self,
        spec: NativeSpec,
        guard: crate::content::ReaderGuard,
    ) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, guard, Arc::new(|| Ok(())))
    }

    fn write_native_cancellable(
        &self,
        mut spec: NativeSpec,
        guard: crate::content::ReaderGuard,
        current: crate::content::ReaderGuard,
    ) -> Result<u64, ClipboardError> {
        // Wayland has no lazy file descriptor/clipboard-file API: a paste needs
        // real local paths. Materialize a received file selection once, then
        // publish those paths. Local copies already carry local_path.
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
        debug!(
            mimes = ?candidates.iter().map(|(mime, _)| mime.as_str()).collect::<Vec<_>>(),
            "publishing clipboard candidates"
        );
        guard_check(&guard)?;
        current_check(&current)?;
        self.publish_all(candidates, spec.sensitivity == Sensitivity::Concealed)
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

fn guard_check(guard: &crate::content::ReaderGuard) -> Result<(), ClipboardError> {
    guard().map_err(|_| ClipboardError::Busy)
}

fn current_check(current: &crate::content::ReaderGuard) -> Result<(), ClipboardError> {
    current().map_err(|_| ClipboardError::Busy)
}

pub(super) fn materialize_received_files(spec: &mut NativeSpec) {
    if spec.files.is_empty() {
        return;
    }
    let Some(contents) = spec.file_contents.clone() else {
        return;
    };
    let Ok(Some(entries)) = contents.descriptor_entries() else {
        return;
    };
    let Ok(Some(nodes)) = contents.descriptor_nodes() else {
        return;
    };
    debug!(
        entries = entries.len(),
        nodes = nodes.len(),
        roots = spec.files.len(),
        "materializing received clipboard files"
    );
    if entries.len() != nodes.len() {
        return;
    }
    let root = oink_foundation::paths::cache_dir()
        .join("clipboard-files")
        .join(format!("{}-{}", std::process::id(), crate::received::now()));
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    let mut total = 0_u64;
    let mut failed = false;
    for (index, entry) in entries.iter().enumerate() {
        let Some(relative) = safe_relative(&entry.path) else {
            warn!(path = %entry.path, "received clipboard file has an unsafe path");
            failed = true;
            break;
        };
        let dest = root.join(&relative);
        if entry.is_dir {
            if std::fs::create_dir_all(&dest).is_err() {
                failed = true;
                break;
            }
            continue;
        }
        let remaining = MAX_RECEIVED_BYTES.saturating_sub(total);
        if remaining == 0 {
            warn!(
                path = %entry.path,
                cap = MAX_RECEIVED_BYTES,
                "received clipboard selection exceeds the size cap"
            );
            failed = true;
            break;
        }
        let Some(parent) = dest.parent() else {
            failed = true;
            break;
        };
        if std::fs::create_dir_all(parent).is_err() {
            failed = true;
            break;
        }
        let reader = match contents.open(index) {
            Ok(reader) => reader,
            Err(error) => {
                warn!(index, path = %entry.path, %error, "received clipboard file open failed");
                failed = true;
                break;
            }
        };
        let Ok(mut file) = std::fs::File::create(&dest) else {
            failed = true;
            break;
        };
        let mut limited = reader.take(remaining + 1);
        match std::io::copy(&mut limited, &mut file) {
            Ok(written) if written <= remaining => total += written,
            Ok(written) => {
                warn!(
                    path = %entry.path,
                    written,
                    remaining,
                    "received clipboard file exceeds the size cap"
                );
                drop(file);
                let _ = std::fs::remove_file(&dest);
                failed = true;
                break;
            }
            Err(error) => {
                warn!(path = %entry.path, %error, "received clipboard file read failed");
                drop(file);
                let _ = std::fs::remove_file(&dest);
                failed = true;
                break;
            }
        }
    }
    // A partially written selection must never look like a complete paste:
    // publish either every selected file or none of them.
    if failed {
        let _ = std::fs::remove_dir_all(&root);
    }
    for entry in &mut spec.files {
        if entry.local_path.is_some() || entry.path.contains('/') {
            continue;
        }
        let dest = root.join(&entry.path);
        if dest.exists() {
            entry.local_path = Some(dest);
        }
    }
    let materialized = spec.files.iter().filter(|entry| entry.local_path.is_some()).count();
    if materialized == 0 {
        let _ = std::fs::remove_dir_all(&root);
        warn!(
            entries = entries.len(),
            "received clipboard files could not be materialized"
        );
    }
    debug!(
        failed,
        materialized, total, "received clipboard file materialization finished"
    );
}

fn safe_relative(path: &str) -> Option<std::path::PathBuf> {
    let mut out = std::path::PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\\') || part.contains('\0') {
            return None;
        }
        out.push(part);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

pub(super) fn file_uri_list(files: &[FileEntry]) -> Option<Vec<u8>> {
    let mut uris = Vec::new();
    for entry in files {
        if !entry.path.contains('/')
            && let Some(path) = entry.local_path.as_deref()
        {
            uris.push(format!("file://{}", uri_encode(&path.to_string_lossy())));
        }
    }
    if uris.is_empty() {
        None
    } else {
        Some((uris.join("\r\n") + "\r\n").into_bytes())
    }
}

/// Publishes an explicit file list as the regular selection. The result has
/// exactly the shape a file manager produces, so the capture thread forwards
/// it like any user copy; it never records a local owner that would suppress
/// that capture.
pub fn publish_files(paths: &[std::path::PathBuf]) -> Result<(), String> {
    if matches!(
        oink_foundation::desktop::linux_session(),
        oink_foundation::desktop::LinuxSession::X11
    ) {
        return x11::publish_files(paths);
    }
    wayland_publish_files(paths)
}

fn wayland_publish_files(paths: &[std::path::PathBuf]) -> Result<(), String> {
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
    let mut options = wl_clipboard_rs::copy::Options::new();
    options
        .clipboard(wl_clipboard_rs::copy::ClipboardType::Regular)
        .sensitive(false);
    options
        .copy_multi(vec![wl_clipboard_rs::copy::MimeSource {
            source: wl_clipboard_rs::copy::Source::Bytes((uris.join("\r\n") + "\r\n").into_bytes().into_boxed_slice()),
            mime_type: wl_clipboard_rs::copy::MimeType::Specific("text/uri-list".into()),
        }])
        .map_err(|error| error.to_string())
}

impl Backend {
    /// Publishes every usable representation as one selection. The first
    /// occurrence of each MIME type wins; total bytes stay bounded so a large
    /// image cannot pin the agent indefinitely.
    fn publish_all(&self, candidates: Vec<(String, Vec<u8>)>, sensitive: bool) -> Result<u64, ClipboardError> {
        let before = self.change_count();
        let mut seen = std::collections::HashSet::new();
        let mut total = 0u64;
        let mut sources = Vec::new();
        for (mime, bytes) in candidates {
            if !seen.insert(mime.clone()) {
                continue;
            }
            total += bytes.len() as u64;
            if total > MAX_CLIP_BYTES {
                warn!(mime, "clipboard publication exceeds the size cap");
                break;
            }
            let mime_type = if mime == "text/plain" {
                wl_clipboard_rs::copy::MimeType::Text
            } else {
                wl_clipboard_rs::copy::MimeType::Specific(mime)
            };
            sources.push(wl_clipboard_rs::copy::MimeSource {
                source: wl_clipboard_rs::copy::Source::Bytes(bytes.into_boxed_slice()),
                mime_type,
            });
        }
        if sources.is_empty() {
            return Err(ClipboardError::Unsupported);
        }
        let mut options = wl_clipboard_rs::copy::Options::new();
        options
            .clipboard(wl_clipboard_rs::copy::ClipboardType::Regular)
            .sensitive(sensitive);
        options
            .copy_multi(sources)
            .map_err(|error| ClipboardError::Platform(error.to_string()))?;
        // The watcher reports the new selection asynchronously; give it a
        // bounded window so the returned count names the actual clipboard.
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            let current = self.change_count();
            if current > before {
                return Ok(current);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        warn!("clipboard write did not produce a selection event in time");
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::Translator;
    use oink_foundation::content::{ContentSize, FileNode, NodeKind};

    struct NoTranslator;
    impl Translator for NoTranslator {
        fn standard(&self, _: &Representation, _: &[u8]) -> std::io::Result<Vec<ClipData>> {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "test"))
        }
    }
    struct NoContent;
    impl Provider for NoContent {
        fn inventory(&self) -> Inventory {
            Inventory {
                id: OfferId {
                    clip: ClipId {
                        origin: oink_foundation::DeviceId([0; 32]),
                        seq: 0,
                    },
                    generation: 0,
                },
                platform: ClipPlatform::Unknown,
                items: Vec::new(),
                roots: Vec::new(),
            }
        }
        fn open(&self, _: RepresentationId) -> std::io::Result<crate::FileReader> {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "test"))
        }
        fn translator(&self) -> Arc<dyn Translator> {
            Arc::new(NoTranslator)
        }
    }
    struct FakeFiles;
    impl crate::FileContents for FakeFiles {
        fn descriptor_entries(&self) -> std::io::Result<Option<Vec<FileEntry>>> {
            Ok(Some(vec![
                FileEntry {
                    path: "dir".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                    local_path: None,
                },
                FileEntry {
                    path: "dir/b.txt".into(),
                    is_dir: false,
                    size: 5,
                    modified_ms: None,
                    local_path: None,
                },
                FileEntry {
                    path: "a.txt".into(),
                    is_dir: false,
                    size: 5,
                    modified_ms: None,
                    local_path: None,
                },
            ]))
        }
        fn descriptor_nodes(&self) -> std::io::Result<Option<Vec<FileNode>>> {
            let node = |id, parent, name: &str, kind| FileNode {
                id,
                parent,
                name: name.into(),
                kind,
                size: ContentSize::Known(5),
                version: 1,
                modified_ms: None,
                exec_bits: None,
            };
            Ok(Some(vec![
                node(NodeId(1), None, "dir", NodeKind::Directory),
                node(NodeId(2), Some(NodeId(1)), "b.txt", NodeKind::File),
                node(NodeId(3), None, "a.txt", NodeKind::File),
            ]))
        }
        fn open(&self, index: usize) -> std::io::Result<Box<dyn std::io::Read + Send>> {
            if index == 1 || index == 2 {
                Ok(Box::new(std::io::Cursor::new(b"hello".to_vec())))
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "directory"))
            }
        }
    }

    #[test]
    fn materializes_received_file_roots_before_publishing_uris() {
        let entry = |path: &str, is_dir: bool| FileEntry {
            path: path.into(),
            is_dir,
            size: 0,
            modified_ms: None,
            local_path: None,
        };
        let mut spec = NativeSpec {
            inventory: NoContent.inventory(),
            contents: Arc::new(NoContent),
            files: vec![entry("dir", true), entry("a.txt", false)],
            file_contents: Some(Arc::new(FakeFiles)),
            sensitivity: Sensitivity::Normal,
        };
        materialize_received_files(&mut spec);
        let a = spec
            .files
            .iter()
            .find(|entry| entry.path == "a.txt")
            .and_then(|entry| entry.local_path.clone())
            .expect("file root materialized");
        let dir = spec
            .files
            .iter()
            .find(|entry| entry.path == "dir")
            .and_then(|entry| entry.local_path.clone())
            .expect("directory root materialized");
        assert_eq!(std::fs::read(&a).unwrap(), b"hello");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"hello");
        let uris = String::from_utf8(file_uri_list(&spec.files).unwrap()).unwrap();
        assert!(uris.contains("file:///"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// Live probe against an isolated compositor (a headless weston works):
    ///   WAYLAND_DISPLAY=oink-test OINK_CLIP_PUBLISH_TEST=1 \
    ///     cargo test -p oink-clipboard --lib publish_files_sets_a_uri_list_selection
    #[test]
    fn publish_files_sets_a_uri_list_selection() {
        if std::env::var_os("OINK_CLIP_PUBLISH_TEST").is_none() {
            return;
        }
        // An isolated compositor may still be starting; wait for its socket.
        if let Ok(display) = std::env::var("WAYLAND_DISPLAY") {
            let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap_or_default()).join(&display);
            for _ in 0..50 {
                if socket.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        let path = std::env::temp_dir().join("oink publish test.txt");
        std::fs::write(&path, b"x").unwrap();
        match publish_files(std::slice::from_ref(&path)) {
            Ok(()) => {}
            // Plain weston has no data-control protocol; only wlroots-based
            // or KWin compositors can host this probe.
            Err(error) if error.contains("data-control") => {
                eprintln!("compositor lacks data-control support; skipping: {error}");
                let _ = std::fs::remove_file(&path);
                return;
            }
            Err(error) => panic!("publish the file list: {error}"),
        }
        let (mut pipe, _mime) = wl_clipboard_rs::paste::get_contents(
            wl_clipboard_rs::paste::ClipboardType::Regular,
            wl_clipboard_rs::paste::Seat::Unspecified,
            wl_clipboard_rs::paste::MimeType::Specific("text/uri-list"),
        )
        .expect("read back the published selection");
        use std::io::Read;
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        assert!(text.contains("oink%20publish%20test.txt"), "{text}");
        let _ = std::fs::remove_file(&path);
    }
}
