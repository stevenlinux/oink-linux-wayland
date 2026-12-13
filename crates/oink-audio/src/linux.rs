//! Linux（PipeWire / PulseAudio）：系统输出采集与 cpal 回放。
//!
//! 采集走 `parec`（pulse 兼容层；PipeWire 自带）：`default_output` 范围读默认
//! sink 的 monitor 源；`global` 范围给每个 sink 各开一个 monitor 源，在本进程
//! 内按 10 ms 块混音，因此不需要创建虚拟 sink、也不重路由用户音频。格式统一为
//! 32 位浮点交错立体声、48 kHz。PipeWire 没有 pulse 兼容层时回退
//! `pw-record --target=<sink>`。回放走 cpal 的 ALSA host（`default` PCM 由
//! PipeWire 提供）。
//!
//! 采集不切换默认 sink。`mute` 会临时静音被采集的 sink，并把原状态写进恢复
//! 目录；`finish`/`Drop` 还原，进程崩溃后下一次 `start_encoded` 也会先还原。

use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    CaptureInfo, CaptureScope,
    source::{Encoder, Stamp},
};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// 10 ms per read: short enough for the encoder's 5 ms framing, long enough to
/// keep wakeups cheap.
const BLOCK_FRAMES: usize = 480;
const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS;
const BLOCK_BYTES: usize = BLOCK_SAMPLES * std::mem::size_of::<f32>();

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// Per-source queue depth: 4 x 10 ms bounds latency when a monitor clock drifts
/// ahead of the mixing loop. The oldest block is dropped on overflow.
const SOURCE_QUEUE_BLOCKS: usize = 4;

#[derive(Debug)]
pub struct Capture {
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    muted_owned: Arc<AtomicBool>,
    children: Arc<Mutex<Vec<Child>>>,
    worker: Option<JoinHandle<()>>,
    info: CaptureInfo,
    journal: Option<PathBuf>,
    cleanup: Option<String>,
    /// Sinks captured by this session. A different default output (or, in
    /// global scope, a different sink set) means restart.
    started_sinks: Vec<String>,
    started_default: Option<String>,
    global: bool,
    last_sink_check: Mutex<Instant>,
}

impl Capture {
    pub fn start_encoded(mut encoder: Encoder, mute: bool, dir: PathBuf, scope: CaptureScope) -> Result<Self, String> {
        // A previous run may have died with a sink muted.
        restore_journal(&dir);
        let default = default_sink();
        let all = if scope == CaptureScope::Global {
            all_sinks()
        } else {
            None
        };
        let (sinks, global, scope_note) = choose_sinks(scope, default.clone(), all);

        let mut spawned = Vec::new();
        let mut failures = Vec::new();
        for sink in &sinks {
            match spawn_capture(Some(sink)) {
                Ok(source) => spawned.push((sink.clone(), source)),
                Err(error) => failures.push(format!("{sink}: {error}")),
            }
        }
        if spawned.is_empty() {
            // Keep the historical single-sink error when there is nothing to
            // open at all; otherwise report every sink that failed.
            if sinks.is_empty() {
                return Err(spawn_capture(None)
                    .err()
                    .unwrap_or_else(|| "no PipeWire capture backend".into()));
            }
            return Err(failures.join("; "));
        }

        let captured: Vec<String> = spawned.iter().map(|(name, _)| name.clone()).collect();
        // PulseAudio monitor sources follow the sink's mute; muting a sink
        // would then silence the forwarded capture. PipeWire hardware sinks
        // expose the raw monitor instead, but virtual sinks created through
        // the pulse layer can opt into following the sink volume. Only mute
        // when every captured sink is known to keep its monitor alive.
        let plan = if mute {
            mute_plan(&captured)
        } else {
            MutePlan::default()
        };
        let journal = if plan.targets.is_empty() {
            None
        } else {
            match mute_sinks(&plan.targets, &dir) {
                Ok(path) => path,
                Err(error) => {
                    kill_spawned(&mut spawned);
                    return Err(error);
                }
            }
        };
        let muted_owned = journal.is_some();

        let mut program_names = BTreeSet::new();
        let mut fallback_notes = Vec::new();
        for (name, source) in &spawned {
            program_names.insert(source.program);
            if let Some(fallback) = &source.fallback {
                fallback_notes.push(format!("{name}: {fallback}"));
            }
        }
        fallback_notes.extend(failures);
        if let Some(note) = scope_note {
            fallback_notes.push(note);
        }
        if let Some(note) = plan.note {
            fallback_notes.push(note);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let children = Arc::new(Mutex::new(Vec::new()));
        let mut sources = Vec::new();
        for (name, source) in spawned {
            let Spawned { child, stdout, .. } = source;
            children.lock().unwrap_or_else(|error| error.into_inner()).push(child);
            let queue = Arc::new((Mutex::new(VecDeque::with_capacity(SOURCE_QUEUE_BLOCKS)), Condvar::new()));
            let ended = Arc::new(AtomicBool::new(false));
            match start_reader(stdout, queue.clone(), ended.clone(), stop.clone()) {
                Ok(reader) => sources.push(Source { queue, ended, reader }),
                Err(error) => {
                    stop.store(true, Ordering::Release);
                    kill_children(&children);
                    for source in sources {
                        let _ = source.reader.join();
                    }
                    if muted_owned && let Some(path) = journal.as_deref() {
                        let _ = restore_file(path);
                    }
                    return Err(format!("start capture reader for {name}: {error}"));
                }
            }
        }

        let worker_stop = stop.clone();
        let worker_error = error.clone();
        let worker_children = children.clone();
        let worker = match thread::Builder::new().name("oink-linux-capture".into()).spawn(move || {
            let outcome = mix_loop(&sources, &worker_stop, &mut encoder);
            kill_children(&worker_children);
            for source in sources {
                let _ = source.reader.join();
            }
            if let Some(error) = outcome
                && !worker_stop.load(Ordering::Acquire)
            {
                let mut slot = worker_error.lock().unwrap_or_else(|error| error.into_inner());
                *slot = Some(error);
            }
        }) {
            Ok(worker) => worker,
            Err(error) => {
                // Capture processes are already running and the sinks may be
                // muted: undo both instead of leaking them with the error.
                stop.store(true, Ordering::Release);
                kill_children(&children);
                if muted_owned && let Some(path) = journal.as_deref() {
                    let _ = restore_file(path);
                }
                return Err(format!("start capture worker: {error}"));
            }
        };
        let program = program_names.into_iter().collect::<Vec<_>>().join("+");
        let info = CaptureInfo {
            diagnostics: serde_json::json!({
                "program": program,
                "scope": if global { "global" } else { "default_output" },
                "sink": default.as_deref().unwrap_or("@DEFAULT_SINK@"),
                "sinks": captured,
            }),
            backend: "pipewire_pulse".into(),
            sample_rate: SAMPLE_RATE,
            requested_buffer_frames: Some(BLOCK_FRAMES as u32),
            actual_buffer_frames: BLOCK_FRAMES as u32,
            engine_period_frames: Some(BLOCK_FRAMES as u32),
            timestamp_source: "pipewire_read".into(),
            fallback_reason: (!fallback_notes.is_empty()).then(|| fallback_notes.join("; ")),
            ..Default::default()
        };
        Ok(Self {
            stop,
            error,
            muted_owned: Arc::new(AtomicBool::new(muted_owned)),
            children,
            worker: Some(worker),
            info,
            journal,
            cleanup: None,
            started_sinks: captured,
            started_default: default,
            global,
            last_sink_check: Mutex::new(Instant::now()),
        })
    }

    pub fn info(&self) -> CaptureInfo {
        self.info.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn source_muted(&self) -> bool {
        self.muted_owned.load(Ordering::Acquire)
    }

    pub fn default_output_changed(&self) -> bool {
        // Global scope follows every sink, so a changed default alone needs no
        // restart; a changed sink set is reported by restart_reason instead.
        if self.global {
            return false;
        }
        let Some(started) = self.started_default.as_deref() else {
            return false;
        };
        let mut last = self.last_sink_check.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < Duration::from_secs(2) {
            return false;
        }
        *last = Instant::now();
        default_sink().is_some_and(|sink| sink != started)
    }

    pub fn local_controls_changed(&self) -> bool {
        false
    }

    pub fn restart_reason(&self) -> Option<String> {
        if self.global {
            self.sink_set_changed().then(|| "audio outputs changed".to_string())
        } else {
            self.default_output_changed()
                .then(|| "default audio output changed".to_string())
        }
    }

    fn sink_set_changed(&self) -> bool {
        let mut last = self.last_sink_check.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < Duration::from_secs(2) {
            return false;
        }
        *last = Instant::now();
        let Some(current) = all_sinks() else {
            return false;
        };
        !same_sink_set(&current, &self.started_sinks)
    }

    pub fn finish(&mut self) -> Option<String> {
        self.shutdown();
        self.cleanup_error()
    }

    fn cleanup_error(&self) -> Option<String> {
        self.cleanup.clone()
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        kill_children(&self.children);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if self.muted_owned.swap(false, Ordering::AcqRel)
            && let Some(path) = self.journal.take()
            && let Err(error) = restore_file(&path)
        {
            self.cleanup = Some(error);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Blocks the mixing loop until one 10 ms block (or shutdown) is available.
fn wait_block(source: &Source, stop: &AtomicBool) -> Option<[f32; BLOCK_SAMPLES]> {
    let (lock, ready) = &*source.queue;
    let mut pending = lock.lock().unwrap_or_else(|error| error.into_inner());
    loop {
        if let Some(block) = pending.pop_front() {
            return Some(block);
        }
        if source.ended.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
            return None;
        }
        let (guard, _) = ready
            .wait_timeout(pending, Duration::from_millis(100))
            .unwrap_or_else(|error| error.into_inner());
        pending = guard;
    }
}

fn take_now(source: &Source) -> Option<[f32; BLOCK_SAMPLES]> {
    source
        .queue
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .pop_front()
}

/// One mixer tick per primary-source block. Secondary monitors are summed when
/// a block is ready and treated as digital silence otherwise, so a sink that
/// stops delivering never stalls the stream. The primary is swapped when its
/// capture process ends, keeping the other sinks alive.
fn mix_loop(sources: &[Source], stop: &AtomicBool, encoder: &mut Encoder) -> Option<String> {
    let mut primary = 0usize;
    let mut frame = 0u64;
    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let Some(mut mixed) = wait_block(&sources[primary], stop) else {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(next) =
                (0..sources.len()).find(|&index| index != primary && !sources[index].ended.load(Ordering::Acquire))
            {
                primary = next;
                continue;
            }
            return Some("capture stream ended".into());
        };
        for (index, source) in sources.iter().enumerate() {
            if index == primary {
                continue;
            }
            if let Some(block) = take_now(source) {
                mix_into(&mut mixed, &block);
            }
        }
        clip(&mut mixed);
        let now = Instant::now();
        encoder.supply(
            &mixed,
            Stamp {
                first_sample_at: None,
                callback_at: None,
                delivered_at: now,
                source_frame_position: Some(frame),
                discontinuity: false,
            },
        );
        frame += BLOCK_FRAMES as u64;
        encoder.tick(now);
        if !encoder.active() {
            return None;
        }
    }
}

fn mix_into(primary: &mut [f32; BLOCK_SAMPLES], other: &[f32; BLOCK_SAMPLES]) {
    for (slot, value) in primary.iter_mut().zip(other.iter()) {
        *slot += *value;
    }
}

/// Summed full-scale sinks can exceed unity; clip instead of letting a
/// downstream converter wrap.
fn clip(mixed: &mut [f32; BLOCK_SAMPLES]) {
    for sample in mixed {
        *sample = sample.clamp(-1.0, 1.0);
    }
}

fn start_reader(
    mut stdout: std::process::ChildStdout,
    queue: SourceQueue,
    ended: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("oink-linux-capture-src".into())
        .spawn(move || {
            let mut raw = [0u8; BLOCK_BYTES];
            let mut samples = [0f32; BLOCK_SAMPLES];
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match stdout.read_exact(&mut raw) {
                    Ok(()) => {
                        for (sample, bytes) in samples.iter_mut().zip(raw.as_chunks::<4>().0) {
                            *sample = f32::from_le_bytes(*bytes);
                        }
                        let (lock, ready) = &*queue;
                        let mut pending = lock.lock().unwrap_or_else(|error| error.into_inner());
                        while pending.len() >= SOURCE_QUEUE_BLOCKS {
                            pending.pop_front();
                        }
                        pending.push_back(samples);
                        ready.notify_all();
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            ended.store(true, Ordering::Release);
            queue.1.notify_all();
        })
}

fn kill_children(children: &Mutex<Vec<Child>>) {
    for mut child in children.lock().unwrap_or_else(|error| error.into_inner()).drain(..) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn kill_spawned(spawned: &mut [(String, Spawned)]) {
    for (_, source) in spawned.iter_mut() {
        let _ = source.child.kill();
        let _ = source.child.wait();
    }
}

struct Source {
    queue: SourceQueue,
    ended: Arc<AtomicBool>,
    reader: JoinHandle<()>,
}

type SourceQueue = Arc<(Mutex<VecDeque<[f32; BLOCK_SAMPLES]>>, Condvar)>;

struct Spawned {
    child: Child,
    stdout: std::process::ChildStdout,
    program: &'static str,
    fallback: Option<String>,
}

fn spawn_capture(sink: Option<&str>) -> Result<Spawned, String> {
    let mut errors = Vec::new();
    if let Some(sink) = sink {
        let mut command = Command::new("parec");
        command
            .args(parec_arguments(sink))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(mut child) => {
                let stdout = child.stdout.take().ok_or("parec produced no stdout")?;
                return Ok(Spawned {
                    child,
                    stdout,
                    program: "parec",
                    fallback: None,
                });
            }
            Err(error) => errors.push(format!("parec: {error}")),
        }
        let mut command = Command::new("pw-record");
        command
            .arg("--target")
            .arg(sink)
            .args(["--format=f32", "--rate=48000", "--channels=2", "--latency=20ms", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(mut child) => {
                let stdout = child.stdout.take().ok_or("pw-record produced no stdout")?;
                return Ok(Spawned {
                    child,
                    stdout,
                    program: "pw-record",
                    fallback: Some(errors.join("; ")),
                });
            }
            Err(error) => errors.push(format!("pw-record: {error}")),
        }
    }
    Err(format!("no PipeWire capture backend: {}", errors.join("; ")))
}

fn parec_arguments(sink: &str) -> Vec<String> {
    vec![
        format!("--device={sink}.monitor"),
        "--format=float32le".into(),
        "--rate=48000".into(),
        "--channels=2".into(),
        "--raw".into(),
        "--latency-msec=20".into(),
    ]
}

// ---------------------------------------------------------------------------
// Sink mute with a crash-recovery journal
// ---------------------------------------------------------------------------

#[derive(Clone, Deserialize, Serialize)]
struct MuteEntry {
    sink: String,
    muted: bool,
}

/// The journal is written in the multi-sink form. The single-sink object is
/// still accepted so a crash from an older build can be repaired after an
/// upgrade.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum MuteJournal {
    Sinks { sinks: Vec<MuteEntry> },
    Single { sink: String, muted: bool },
}

impl MuteJournal {
    fn entries(&self) -> Vec<MuteEntry> {
        match self {
            Self::Sinks { sinks } => sinks.clone(),
            Self::Single { sink, muted } => vec![MuteEntry {
                sink: sink.clone(),
                muted: *muted,
            }],
        }
    }
}

fn journal_path(dir: &std::path::Path) -> PathBuf {
    dir.join("linux-source-mute.json")
}

fn muted_command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .env("LC_ALL", "C")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn default_sink() -> Option<String> {
    muted_command_output("pactl", &["get-default-sink"])
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .or_else(|| {
            muted_command_output("pactl", &["info"]).and_then(|text| {
                text.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("Default Sink:")
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                })
            })
        })
}

/// Every output sink visible to the PulseAudio compatibility layer. `None`
/// means the list could not be read (no pactl or no server), which makes the
/// global scope fall back to the default output instead of failing capture.
fn all_sinks() -> Option<Vec<String>> {
    let text = muted_command_output("pactl", &["list", "short", "sinks"])?;
    let sinks = parse_sink_list(&text);
    (!sinks.is_empty()).then_some(sinks)
}

/// `pactl list short sinks` prints index, name, driver, sample spec, state.
fn parse_sink_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

/// Resolve the capture scope against the live sink list. A global request
/// falls back to the default sink when outputs cannot be enumerated; the
/// returned note records why.
fn choose_sinks(
    scope: CaptureScope,
    default: Option<String>,
    all: Option<Vec<String>>,
) -> (Vec<String>, bool, Option<String>) {
    match scope {
        CaptureScope::Global => match all.filter(|sinks| !sinks.is_empty()) {
            Some(sinks) => (sinks, true, None),
            None => (
                default.into_iter().collect(),
                false,
                Some("audio outputs could not be listed; capturing the default output".into()),
            ),
        },
        CaptureScope::DefaultOutput => (default.into_iter().collect(), false, None),
    }
}

/// Whether PipeWire reports that a sink's monitor follows the sink volume.
/// `None` means the sink is absent from the dump, so its behavior is unknown.
fn monitor_follows_sink(dump: &serde_json::Value, sink: &str) -> Option<bool> {
    dump.as_array()?.iter().find_map(|node| {
        let props = node.get("info")?.get("props")?;
        (props.get("node.name")?.as_str()? == sink).then(|| {
            props
                .get("monitor.channel-volumes")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
    })
}

/// Which captured sinks can be muted without silencing their monitor.
/// PulseAudio monitors follow the sink, and PipeWire virtual sinks created by
/// the pulse layer can opt into the same behavior; those sinks stay audible
/// locally so their monitor keeps feeding the forwarded mix. Sinks whose
/// relationship cannot be verified are treated the same way.
#[derive(Default)]
struct MutePlan {
    targets: Vec<String>,
    note: Option<String>,
}

fn mute_plan(sinks: &[String]) -> MutePlan {
    let Some(dump) = muted_command_output("pw-dump", &[]) else {
        return MutePlan {
            targets: Vec::new(),
            note: Some("local playback stays audible: the monitor/mute relationship could not be verified".into()),
        };
    };
    let Ok(dump) = serde_json::from_str::<serde_json::Value>(&dump) else {
        return MutePlan {
            targets: Vec::new(),
            note: Some("local playback stays audible: the PipeWire node dump could not be parsed".into()),
        };
    };
    mute_plan_from(&dump, sinks)
}

fn mute_plan_from(dump: &serde_json::Value, sinks: &[String]) -> MutePlan {
    let mut targets = Vec::new();
    let mut kept = Vec::new();
    for sink in sinks {
        match monitor_follows_sink(dump, sink) {
            Some(false) => targets.push(sink.clone()),
            Some(true) | None => kept.push(sink.clone()),
        }
    }
    MutePlan {
        note: (!kept.is_empty()).then(|| {
            format!(
                "local playback stays audible for {}: muting may also silence the monitor",
                kept.join(", ")
            )
        }),
        targets,
    }
}

/// Sink order and duplicates are not meaningful: only membership changes
/// require reopening a global capture.
fn same_sink_set(left: &[String], right: &[String]) -> bool {
    let mut left: Vec<&str> = left.iter().map(String::as_str).collect();
    left.sort_unstable();
    left.dedup();
    let mut right: Vec<&str> = right.iter().map(String::as_str).collect();
    right.sort_unstable();
    right.dedup();
    left == right
}

fn sink_mute(sink: &str) -> Option<bool> {
    let text = muted_command_output("pactl", &["get-sink-mute", sink])?;
    text.lines()
        .find_map(|line| line.trim().strip_prefix("Mute:"))
        .map(|value| value.trim() == "yes")
}

fn set_sink_mute(sink: &str, muted: bool) -> Result<(), String> {
    let status = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-sink-mute", sink, if muted { "1" } else { "0" }])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("pactl set-sink-mute: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("pactl set-sink-mute exited with {status}"))
    }
}

/// Mute every captured sink and journal the previous state. A failure while
/// muting restores the sinks already changed; if even that restore fails the
/// journal is kept for the next start.
fn mute_sinks(sinks: &[String], dir: &Path) -> Result<Option<PathBuf>, String> {
    if sinks.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::with_capacity(sinks.len());
    for sink in sinks {
        let muted = sink_mute(sink).ok_or_else(|| format!("cannot read mute state of {sink}"))?;
        entries.push(MuteEntry {
            sink: sink.clone(),
            muted,
        });
    }
    fs::create_dir_all(dir).map_err(|error| format!("create recovery directory: {error}"))?;
    let path = journal_path(dir);
    let journal =
        serde_json::to_vec(&MuteJournal::Sinks { sinks: entries.clone() }).map_err(|error| error.to_string())?;
    fs::write(&path, journal).map_err(|error| format!("write mute journal: {error}"))?;

    let mut changed: Vec<String> = Vec::new();
    for entry in &entries {
        if entry.muted {
            continue;
        }
        if let Err(error) = set_sink_mute(&entry.sink, true) {
            let mut restored = true;
            for sink in &changed {
                restored &= set_sink_mute(sink, false).is_ok();
            }
            if restored {
                let _ = fs::remove_file(&path);
            }
            return Err(error);
        }
        changed.push(entry.sink.clone());
    }
    Ok(Some(path))
}

fn restore_file(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|error| format!("read mute journal: {error}"))?;
    let Ok(journal) = serde_json::from_slice::<MuteJournal>(&bytes) else {
        let _ = fs::remove_file(path);
        return Err("mute journal was corrupt; the sink state could not be restored".into());
    };
    let mut first_error = None;
    for entry in journal.entries() {
        if let Err(error) = set_sink_mute(&entry.sink, entry.muted)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    let _ = fs::remove_file(path);
    Ok(())
}

/// Restores a mute left behind by a crashed run. Best effort: the journal is
/// kept when pactl fails so a later start can try again.
fn restore_journal(dir: &std::path::Path) {
    let path = journal_path(dir);
    if path.exists() {
        let _ = restore_file(&path);
    }
}

// ---------------------------------------------------------------------------
// Native playback through cpal's ALSA host
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeOutputTiming {
    pub period_frames: u32,
    pub native_gap_frames: Option<u64>,
    pub callback_at: Instant,
    pub playback_at: Option<Instant>,
    pub sample_rate: u32,
    pub channels: u16,
    pub padding_frames: u32,
    pub buffer_frames: u32,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct NativeOutputInfo {
    pub backend: String,
    pub device: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub requested_buffer_frames: Option<u32>,
    pub actual_buffer_frames: u32,
    pub stream_latency_ms: f64,
    pub timestamp_source: String,
}

type RenderCallback = Box<dyn crate::playback::NativeRender>;
type ErrorSink = Arc<Mutex<Box<dyn FnMut(String) + Send>>>;

pub(crate) struct NativePlayback {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    info: NativeOutputInfo,
}

impl std::fmt::Debug for NativePlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativePlayback")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl NativePlayback {
    pub fn start(
        id: &str,
        requested: Option<u32>,
        callback: RenderCallback,
        on_error: Box<dyn FnMut(String) + Send>,
    ) -> Result<Self, String> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let device_id = id.to_string();
        let worker = thread::Builder::new()
            .name("oink-alsa-output".into())
            .spawn(move || match build_stream(&device_id, requested, callback, on_error) {
                Ok((stream, info)) => {
                    let _ = ready_tx.send(Ok(info));
                    while !worker_stop.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            })
            .map_err(|error| format!("start ALSA output thread: {error}"))?;
        let info = match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
            Err(error) => {
                stop.store(true, Ordering::Release);
                return Err(format!("ALSA output did not start: {error}"));
            }
        };
        Ok(Self {
            stop,
            worker: Some(worker),
            info,
        })
    }

    pub fn shutdown(&mut self) -> bool {
        self.stop.store(true, Ordering::Release);
        self.worker.take().map(|worker| worker.join().is_ok()).unwrap_or(true)
    }

    pub fn info(&self) -> NativeOutputInfo {
        self.info.clone()
    }
}

impl Drop for NativePlayback {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_stream(
    id: &str,
    requested: Option<u32>,
    callback: RenderCallback,
    on_error: Box<dyn FnMut(String) + Send>,
) -> Result<(cpal::Stream, NativeOutputInfo), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = match id.parse::<cpal::DeviceId>() {
        Ok(parsed) => host.device_by_id(&parsed),
        Err(_) => None,
    }
    .or_else(|| {
        host.output_devices().ok().and_then(|mut devices| {
            devices.find(|device| {
                device
                    .id()
                    .map(|device_id| device_id.to_string() == id)
                    .unwrap_or(false)
            })
        })
    })
    .or_else(|| host.default_output_device())
    .ok_or_else(|| format!("output device {id} is unavailable"))?;

    let mut configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|error| error.to_string())?
        .filter(|config| config.channels() as usize == CHANNELS)
        .collect();
    configs.sort_by_key(|config| {
        (
            config.sample_format() != cpal::SampleFormat::F32,
            u8::from(config.max_sample_rate() < SAMPLE_RATE),
        )
    });
    let supported = configs
        .into_iter()
        .next()
        .ok_or("output device exposes no stereo configuration")?;
    let sample_format = supported.sample_format();
    let sample_rate = SAMPLE_RATE.clamp(supported.min_sample_rate(), supported.max_sample_rate());
    let mut config = cpal::StreamConfig {
        channels: CHANNELS as u16,
        sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    if let Some(frames) = requested.filter(|frames| *frames > 0)
        && let cpal::SupportedBufferSize::Range { min, max } = *supported.buffer_size()
    {
        config.buffer_size = cpal::BufferSize::Fixed(frames.clamp(min, max));
    }
    let channels = CHANNELS;
    let error_sink: ErrorSink = Arc::new(Mutex::new(on_error));
    let stream = build_typed(&device, &config, sample_format, channels, callback, error_sink)?;
    stream.play().map_err(|error| error.to_string())?;
    let actual_buffer_frames = match config.buffer_size {
        cpal::BufferSize::Fixed(frames) => frames,
        cpal::BufferSize::Default => 0,
    };
    let info = NativeOutputInfo {
        backend: format!("cpal_alsa_{}", format!("{sample_format:?}").to_lowercase()),
        device: id.to_string(),
        sample_rate,
        channels: channels as u16,
        requested_buffer_frames: requested,
        actual_buffer_frames,
        stream_latency_ms: if actual_buffer_frames > 0 {
            f64::from(actual_buffer_frames) * 1000.0 / f64::from(sample_rate)
        } else {
            0.0
        },
        timestamp_source: "alsa_callback".into(),
    };
    Ok((stream, info))
}

fn build_typed(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    channels: usize,
    callback: RenderCallback,
    error_sink: ErrorSink,
) -> Result<cpal::Stream, String> {
    use cpal::traits::DeviceTrait;

    macro_rules! build {
        ($sample:ty) => {{
            let mut scratch = vec![0.0f32; 4096];
            let mut callback = callback;
            let error_sink = error_sink.clone();
            let sample_rate = config.sample_rate;
            device
                .build_output_stream::<$sample, _, _>(
                    config,
                    move |data: &mut [$sample], info: &cpal::OutputCallbackInfo| {
                        if scratch.len() < data.len() {
                            scratch.resize(data.len(), 0.0);
                        }
                        let buffer = &mut scratch[..data.len()];
                        let frames = data.len() / channels;
                        let timing = timing_from(info, frames, sample_rate, channels);
                        let started = Instant::now();
                        callback.fill(buffer, timing);
                        for (slot, value) in data.iter_mut().zip(buffer.iter()) {
                            *slot = <$sample as cpal::Sample>::from_sample(*value);
                        }
                        callback.complete(started.elapsed());
                    },
                    move |error| {
                        if let Ok(mut sink) = error_sink.lock() {
                            sink(error.to_string());
                        }
                    },
                    None,
                )
                .map_err(|error| error.to_string())
        }};
    }

    match sample_format {
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::U16 => build!(u16),
        cpal::SampleFormat::I32 => build!(i32),
        cpal::SampleFormat::F64 => build!(f64),
        other => Err(format!("unsupported ALSA sample format {other:?}")),
    }
}

fn timing_from(
    info: &cpal::OutputCallbackInfo,
    frames: usize,
    sample_rate: u32,
    channels: usize,
) -> NativeOutputTiming {
    let now = Instant::now();
    let timestamp = info.timestamp();
    let playback_at = timestamp
        .playback
        .duration_since(&timestamp.callback)
        .map(|delta| now + delta);
    NativeOutputTiming {
        period_frames: frames as u32,
        native_gap_frames: None,
        callback_at: now,
        playback_at,
        sample_rate,
        channels: channels as u16,
        padding_frames: 0,
        buffer_frames: frames as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parec_targets_the_default_sink_monitor() {
        let arguments = parec_arguments("alsa_output.pci-0000_00_1f.3.hdmi-stereo");
        assert!(arguments.contains(&"--device=alsa_output.pci-0000_00_1f.3.hdmi-stereo.monitor".to_string()));
        assert!(arguments.contains(&"--format=float32le".to_string()));
        assert!(arguments.contains(&"--rate=48000".to_string()));
    }

    #[test]
    fn pactl_sink_lists_are_parsed() {
        let text = "\
51\talsa_output.pci-0000_00_1f.3.hdmi-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
52\talsa_output.usb-headset\tPipeWire\ts32le 2ch 48000Hz\tIDLE
";
        assert_eq!(
            parse_sink_list(text),
            vec![
                "alsa_output.pci-0000_00_1f.3.hdmi-stereo".to_string(),
                "alsa_output.usb-headset".to_string(),
            ]
        );
        assert!(parse_sink_list("").is_empty());
    }

    #[test]
    fn global_scope_uses_every_sink_and_falls_back_to_the_default() {
        let (sinks, global, note) = choose_sinks(
            CaptureScope::Global,
            Some("default".into()),
            Some(vec!["a".into(), "b".into()]),
        );
        assert_eq!(sinks, vec!["a".to_string(), "b".to_string()]);
        assert!(global);
        assert!(note.is_none());

        let (sinks, global, note) = choose_sinks(CaptureScope::Global, Some("default".into()), None);
        assert_eq!(sinks, vec!["default".to_string()]);
        assert!(!global);
        assert!(note.is_some());

        let (sinks, global, _) = choose_sinks(
            CaptureScope::DefaultOutput,
            Some("default".into()),
            Some(vec!["a".into()]),
        );
        assert_eq!(sinks, vec!["default".to_string()]);
        assert!(!global);
    }

    #[test]
    fn monitor_volume_following_is_read_from_the_dump() {
        let dump = serde_json::json!([
            {"info": {"props": {"node.name": "hw", "media.class": "Audio/Sink"}}},
            {"info": {"props": {"node.name": "null", "monitor.channel-volumes": true}}},
            {"info": {"props": {"node.name": "raw", "monitor.channel-volumes": false}}}
        ]);
        assert_eq!(monitor_follows_sink(&dump, "hw"), Some(false));
        assert_eq!(monitor_follows_sink(&dump, "null"), Some(true));
        assert_eq!(monitor_follows_sink(&dump, "raw"), Some(false));
        assert_eq!(monitor_follows_sink(&dump, "missing"), None);
        assert_eq!(monitor_follows_sink(&serde_json::json!({}), "hw"), None);
    }

    #[test]
    fn mute_plan_only_targets_sinks_with_a_raw_monitor() {
        let dump = serde_json::json!([
            {"info": {"props": {"node.name": "hw"}}},
            {"info": {"props": {"node.name": "null", "monitor.channel-volumes": true}}}
        ]);
        let plan = mute_plan_from(&dump, &["hw".into(), "null".into(), "missing".into()]);
        assert_eq!(plan.targets, vec!["hw".to_string()]);
        let note = plan.note.expect("kept sinks note");
        assert!(note.contains("null"));
        assert!(note.contains("missing"));
    }

    #[test]
    fn sink_sets_ignore_order_and_duplicates() {
        assert!(same_sink_set(
            &["a".to_string(), "b".to_string()],
            &["b".to_string(), "a".to_string(), "a".to_string()]
        ));
        assert!(!same_sink_set(&["a".to_string(), "b".to_string()], &["a".to_string()]));
        assert!(same_sink_set(&[], &[]));
    }

    #[test]
    fn summed_sinks_are_clipped() {
        let mut primary = [0.6f32; BLOCK_SAMPLES];
        let second = [0.6f32; BLOCK_SAMPLES];
        mix_into(&mut primary, &second);
        clip(&mut primary);
        assert!(primary.iter().all(|sample| (*sample - 1.0).abs() < 1e-6));

        let mut primary = [-0.25f32; BLOCK_SAMPLES];
        let second = [0.5f32; BLOCK_SAMPLES];
        mix_into(&mut primary, &second);
        clip(&mut primary);
        assert!(primary.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn the_mute_journal_round_trips_and_accepts_the_legacy_shape() {
        let journal = MuteJournal::Sinks {
            sinks: vec![
                MuteEntry {
                    sink: "a".into(),
                    muted: true,
                },
                MuteEntry {
                    sink: "b".into(),
                    muted: false,
                },
            ],
        };
        let bytes = serde_json::to_vec(&journal).unwrap();
        let decoded: MuteJournal = serde_json::from_slice(&bytes).unwrap();
        let entries = decoded.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sink, "a");
        assert!(entries[0].muted);
        assert!(!entries[1].muted);

        let legacy: MuteJournal = serde_json::from_str(r#"{"sink":"old","muted":true}"#).unwrap();
        let entries = legacy.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].sink, "old");
        assert!(entries[0].muted);
    }

    #[test]
    fn a_corrupt_journal_is_discarded() {
        let root = tempfile::tempdir().unwrap();
        let path = journal_path(root.path());
        fs::write(&path, b"not json").unwrap();
        restore_journal(root.path());
        assert!(!path.exists());
    }

    #[test]
    fn restoring_an_absent_journal_is_a_no_op() {
        let root = tempfile::tempdir().unwrap();
        restore_journal(root.path());
        assert!(!journal_path(root.path()).exists());
    }

    /// Live probe; run against a PipeWire/PulseAudio session while a tone plays
    /// on a sink other than the default:
    ///   OINK_EXPECT_AUDIO=1 cargo test -p oink-audio --lib live_global_capture -- --ignored --nocapture
    #[test]
    #[ignore = "requires a live PipeWire/PulseAudio session"]
    fn live_global_capture_hears_every_sink() {
        let (encoder, mut output) = crate::source::channel(crate::dsp::Config::low_latency_pcm(), 100, false).unwrap();
        let root = tempfile::tempdir().unwrap();
        let capture = Capture::start_encoded(encoder, false, root.path().to_path_buf(), CaptureScope::Global)
            .expect("start global capture");
        std::thread::sleep(Duration::from_millis(1500));
        let info = capture.info();
        println!("capture diagnostics: {}", info.diagnostics);
        assert!(output.frames() > 0, "capture produced no frames");
        if std::env::var_os("OINK_EXPECT_AUDIO").is_some() {
            let levels = output.levels().expect("capture levels");
            let after = levels.after_gain.expect("measured levels");
            println!("captured peak: {} dBFS", after.peak_dbfs.unwrap_or(f64::NEG_INFINITY));
            assert!(
                after.peak_dbfs.is_some_and(|db| db > -60.0),
                "expected audible capture, got {after:?}"
            );
        }
    }

    /// Counterpart of the global probe: with a tone playing on a non-default
    /// sink, the default scope must hear only the default sink (silence).
    ///   OINK_EXPECT_SILENCE=1 cargo test -p oink-audio --lib live_default_scope -- --ignored --nocapture
    #[test]
    #[ignore = "requires a live PipeWire/PulseAudio session"]
    fn live_default_scope_stays_on_the_default_sink() {
        if std::env::var_os("OINK_EXPECT_SILENCE").is_none() {
            return;
        }
        let (encoder, mut output) = crate::source::channel(crate::dsp::Config::low_latency_pcm(), 100, false).unwrap();
        let root = tempfile::tempdir().unwrap();
        let capture = Capture::start_encoded(encoder, false, root.path().to_path_buf(), CaptureScope::DefaultOutput)
            .expect("start default capture");
        std::thread::sleep(Duration::from_millis(1500));
        println!("capture diagnostics: {}", capture.info().diagnostics);
        assert!(output.frames() > 0, "capture produced no frames");
        let levels = output.levels().expect("capture levels");
        let after = levels.after_gain.expect("measured levels");
        println!(
            "default-scope peak: {} dBFS",
            after.peak_dbfs.unwrap_or(f64::NEG_INFINITY)
        );
        assert!(
            after.peak_dbfs.is_none_or(|db| db <= -90.0),
            "default scope must not hear other sinks, got {after:?}"
        );
    }

    /// Live end-to-end mute probe: while a tone plays on the default sink, start
    /// a muted default-scope capture and prove the forwarded signal stays audible.
    /// The test restores the sink even if an assertion fails.
    ///   OINK_EXPECT_MUTE_AUDIO=1 cargo test -p oink-audio --lib live_mute_keeps -- --ignored --nocapture
    #[test]
    #[ignore = "requires a live PipeWire/PulseAudio session and a tone on the default sink"]
    fn live_mute_keeps_the_monitor_audible() {
        if std::env::var_os("OINK_EXPECT_MUTE_AUDIO").is_none() {
            return;
        }
        let sink = default_sink().expect("default sink");
        let before = sink_mute(&sink);
        if before != Some(false) {
            println!("default sink is already muted; skipping the live mute probe");
            return;
        }
        let (encoder, mut output) = crate::source::channel(crate::dsp::Config::low_latency_pcm(), 100, false).unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut capture = Capture::start_encoded(encoder, true, root.path().to_path_buf(), CaptureScope::DefaultOutput)
            .expect("start muted capture");
        std::thread::sleep(Duration::from_millis(1200));
        println!("capture diagnostics: {}", capture.info().diagnostics);
        println!("fallback: {:?}", capture.info().fallback_reason);
        assert!(output.frames() > 0, "capture produced no frames");
        let levels = output.levels().expect("capture levels");
        let after = levels.after_gain.expect("measured levels");
        println!(
            "muted capture peak: {} dBFS",
            after.peak_dbfs.unwrap_or(f64::NEG_INFINITY)
        );
        assert!(
            after.peak_dbfs.is_some_and(|db| db > -60.0),
            "muting the sink silenced the capture: {after:?}"
        );
        if capture.source_muted() {
            assert_eq!(sink_mute(&sink), Some(true), "source_muted without a muted sink");
        }
        assert_eq!(capture.finish(), None);
        assert_eq!(sink_mute(&sink), before, "mute state was not restored");
    }

    /// Live guard probe: a pulse null sink follows the sink volume, so muting it
    /// must be refused. Point OINK_MUTE_SINK at a `module-null-sink`:
    ///   OINK_EXPECT_REFUSE_MUTE=1 OINK_MUTE_SINK=oink_test_sink cargo test -p oink-audio --lib live_null_sink -- --ignored --nocapture
    #[test]
    #[ignore = "requires a live PipeWire session, OINK_MUTE_SINK and OINK_EXPECT_REFUSE_MUTE"]
    fn live_null_sink_refuses_mute() {
        if std::env::var_os("OINK_EXPECT_REFUSE_MUTE").is_none() {
            return;
        }
        let Some(sink) = std::env::var("OINK_MUTE_SINK").ok().filter(|sink| !sink.is_empty()) else {
            return;
        };
        let plan = mute_plan(std::slice::from_ref(&sink));
        println!("mute targets: {:?} note: {:?}", plan.targets, plan.note);
        assert!(plan.targets.is_empty(), "expected {sink} not to be muted");
        assert!(plan.note.is_some(), "expected a fallback note for {sink}");
    }

    /// Live journal probe; only touches the sink named by OINK_MUTE_SINK:
    ///   OINK_MUTE_SINK=oink_test_sink cargo test -p oink-audio --lib live_mute_journal -- --ignored --nocapture
    #[test]
    #[ignore = "requires a live PipeWire/PulseAudio session and OINK_MUTE_SINK"]
    fn live_mute_journal_mutes_and_restores_a_sink() {
        let Some(sink) = std::env::var("OINK_MUTE_SINK").ok().filter(|sink| !sink.is_empty()) else {
            return;
        };
        let before = sink_mute(&sink).expect("read mute state");
        let root = tempfile::tempdir().unwrap();
        let path = mute_sinks(std::slice::from_ref(&sink), root.path())
            .expect("mute sink")
            .expect("journal path");
        assert_eq!(sink_mute(&sink), Some(true));
        restore_file(&path).expect("restore sink");
        assert_eq!(sink_mute(&sink), Some(before));
        assert!(!path.exists());
    }
}
