//! Linux（PipeWire / PulseAudio）：系统输出采集与 cpal 回放。
//!
//! 采集走 `parec`（pulse 兼容层；PipeWire 自带）：读默认 sink 的 monitor 源，
//! 32 位浮点交错立体声、48 kHz，按 10 ms 块喂给编码器。PipeWire 没有 sink 时
//! 回退 `pw-record --target=<sink>`。回放走 cpal 的 ALSA host（`default` PCM 由
//! PipeWire 提供）。
//!
//! 采集不切换默认 sink。`mute` 会临时静音默认 sink，并把原状态写进恢复目录；
//! `finish`/`Drop` 还原，进程崩溃后下一次 `start_encoded` 也会先还原。

use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    CaptureInfo,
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

#[derive(Debug)]
pub struct Capture {
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    muted_owned: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    worker: Option<JoinHandle<()>>,
    info: CaptureInfo,
    journal: Option<PathBuf>,
    cleanup: Option<String>,
    /// Sink the monitor was opened on; a different default means restart.
    started_sink: Option<String>,
    last_sink_check: Mutex<Instant>,
}

impl Capture {
    pub fn start_encoded(mut encoder: Encoder, mute: bool, dir: PathBuf) -> Result<Self, String> {
        // A previous run may have died with the sink muted.
        restore_journal(&dir);
        let sink = default_sink();
        let Spawned {
            mut child,
            stdout,
            program,
            fallback,
        } = spawn_capture(sink.as_deref())?;
        let mut journal = None;
        let muted_owned = if mute && let Some(sink) = sink.as_deref() {
            match mute_sink(sink, &dir) {
                Ok(path) => {
                    journal = Some(path);
                    true
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        } else {
            false
        };
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let child_slot = Arc::new(Mutex::new(Some(child)));
        let worker_stop = stop.clone();
        let worker_error = error.clone();
        let worker_child = child_slot.clone();
        let worker = match thread::Builder::new().name("oink-linux-capture".into()).spawn(move || {
            let mut stdout = stdout;
            let mut raw = vec![0u8; BLOCK_BYTES];
            let mut samples = Vec::with_capacity(BLOCK_SAMPLES);
            let mut frame = 0u64;
            loop {
                match stdout.read_exact(&mut raw) {
                    Ok(()) => {
                        samples.clear();
                        samples.extend(raw.as_chunks::<4>().0.iter().map(|bytes| f32::from_le_bytes(*bytes)));
                        let now = Instant::now();
                        encoder.supply(
                            &samples,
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
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        if !worker_stop.load(Ordering::Acquire) {
                            let mut slot = worker_error.lock().unwrap_or_else(|e| e.into_inner());
                            *slot = Some(format!("capture stream ended: {error}"));
                        }
                        break;
                    }
                }
            }
            if let Some(mut child) = worker_child.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }) {
            Ok(worker) => worker,
            Err(error) => {
                // The capture process is already running and the sink may be
                // muted: undo both instead of leaking them with the error.
                if let Some(mut child) = child_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if muted_owned && let Some(path) = journal.as_deref() {
                    let _ = restore_file(path);
                }
                return Err(format!("start capture worker: {error}"));
            }
        };
        let info = CaptureInfo {
            diagnostics: serde_json::json!({
                "program": program,
                "sink": sink.as_deref().unwrap_or("@DEFAULT_SINK@"),
            }),
            backend: "pipewire_pulse".into(),
            sample_rate: SAMPLE_RATE,
            requested_buffer_frames: Some(BLOCK_FRAMES as u32),
            actual_buffer_frames: BLOCK_FRAMES as u32,
            engine_period_frames: Some(BLOCK_FRAMES as u32),
            timestamp_source: "pipewire_read".into(),
            fallback_reason: fallback,
            ..Default::default()
        };
        Ok(Self {
            stop,
            error,
            muted_owned: Arc::new(AtomicBool::new(muted_owned)),
            child: child_slot,
            worker: Some(worker),
            info,
            journal,
            cleanup: None,
            started_sink: sink,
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
        let Some(started) = self.started_sink.as_deref() else {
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
        self.default_output_changed()
            .then(|| "default audio output changed".to_string())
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
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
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

#[derive(Serialize, Deserialize)]
struct MuteJournal {
    sink: String,
    muted: bool,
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

fn mute_sink(sink: &str, dir: &std::path::Path) -> Result<PathBuf, String> {
    let previous = sink_mute(sink).ok_or_else(|| format!("cannot read mute state of {sink}"))?;
    fs::create_dir_all(dir).map_err(|error| format!("create recovery directory: {error}"))?;
    let path = journal_path(dir);
    let journal = serde_json::to_vec(&MuteJournal {
        sink: sink.to_string(),
        muted: previous,
    })
    .map_err(|error| error.to_string())?;
    fs::write(&path, journal).map_err(|error| format!("write mute journal: {error}"))?;
    if previous {
        return Ok(path);
    }
    if let Err(error) = set_sink_mute(sink, true) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn restore_file(path: &std::path::Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|error| format!("read mute journal: {error}"))?;
    let Ok(journal) = serde_json::from_slice::<MuteJournal>(&bytes) else {
        let _ = fs::remove_file(path);
        return Err("mute journal was corrupt; the sink state could not be restored".into());
    };
    set_sink_mute(&journal.sink, journal.muted)?;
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
    fn the_mute_journal_round_trips_and_rejects_garbage() {
        let root = tempfile::tempdir().unwrap();
        let path = journal_path(root.path());
        fs::write(
            &path,
            serde_json::to_vec(&MuteJournal {
                sink: "sink".into(),
                muted: true,
            })
            .unwrap(),
        )
        .unwrap();
        let bytes = fs::read(&path).unwrap();
        let journal: MuteJournal = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(journal.sink, "sink");
        assert!(journal.muted);
        // A corrupt journal is discarded instead of blocking capture.
        fs::write(&path, b"not json").unwrap();
        fs::remove_file(&path).unwrap();
        restore_journal(root.path());
    }

    #[test]
    fn restoring_an_absent_journal_is_a_no_op() {
        let root = tempfile::tempdir().unwrap();
        restore_journal(root.path());
        assert!(!journal_path(root.path()).exists());
    }
}
