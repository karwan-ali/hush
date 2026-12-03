//! Recording a meeting: your microphone and the computer's sound, mixed.
//!
//! Two sources, either of which may be left out:
//!
//! * mic: normally the engine's cleaned signal (`MicTap`), so the recording
//!   sounds like what the others heard. When the engine is not running, the
//!   microphone is opened directly instead.
//! * speaker: a playback device, recorded through WASAPI loopback - everyone
//!   you hear in Teams, Zoom or a browser.
//!
//! The device callbacks only mix down to mono and drop the block in a ring.
//! A writer thread drains the rings, resamples to 16 kHz, lines the two up
//! with `Mixer` and writes the file, so a slow disk can never make an audio
//! driver drop samples.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};

use super::date::DateTime;
use super::library::{Library, Recording};
use super::wav::{self, Mixer, Resampler, WavWriter, TARGET_RATE};
use crate::devices::{self, Kind};
use crate::engine::MicTap;
use crate::ring::AudioRing;
use crate::{log_info, log_warn};

/// How often the WAV header is brought up to date, i.e. the most audio a
/// crash can cost.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// No microphone audio for this long means the device went away. The
/// computer's sound has no such check: it is silent whenever nothing plays.
const STALL: Duration = Duration::from_secs(5);
/// A meter falls to zero when its source has sent nothing for this long.
const METER_HOLD_MS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub enum RecError {
    AlreadyRecording,
    NoSource,
    NoMic,
    NoSpeaker,
    MicOpen(String),
    SpeakerOpen(String),
    Library(String),
    DeviceLost,
    DiskWrite,
}

pub enum MicSource {
    /// The engine's processed signal.
    Engine(MicTap),
    /// A device opened directly, by name.
    Device(String),
    None,
}

#[derive(Default)]
struct Level {
    peak: AtomicU32,       // f32 bits
    last_ms: AtomicU64,    // since the recording started
}

struct Shared {
    started: Instant,
    stop: AtomicBool,
    failed: Mutex<Option<RecError>>,
    mic: Level,
    speaker: Level,
    mic_ring: Mutex<AudioRing>,
    speaker_ring: Mutex<AudioRing>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    fn fail(&self, e: RecError) {
        let mut f = lock(&self.failed);
        if f.is_none() {
            *f = Some(e);
        }
    }
}

impl Level {
    fn set(&self, block: &[f32], now_ms: u64) {
        let peak = block.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        self.peak.store(peak.to_bits(), Ordering::Relaxed);
        self.last_ms.store(now_ms, Ordering::Relaxed);
    }
}

struct Active {
    rec: Recording,
    shared: Arc<Shared>,
    streams: Vec<cpal::Stream>,
    writer: Option<JoinHandle<f64>>,
    tap: Option<MicTap>,
    has_mic: bool,
}

#[derive(Default)]
pub struct Recorder {
    active: Option<Active>,
}

impl Recorder {
    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    pub fn recording(&self) -> Option<&Recording> {
        self.active.as_ref().map(|a| &a.rec)
    }

    pub fn elapsed(&self) -> Duration {
        self.active.as_ref().map(|a| a.shared.started.elapsed()).unwrap_or_default()
    }

    /// Peaks of the latest blocks, 0..1: (microphone, computer sound).
    pub fn levels(&self) -> (f32, f32) {
        let Some(a) = &self.active else { return (0.0, 0.0) };
        let now = a.shared.now_ms();
        let get = |l: &Level| {
            if now.saturating_sub(l.last_ms.load(Ordering::Relaxed)) > METER_HOLD_MS {
                0.0
            } else {
                f32::from_bits(l.peak.load(Ordering::Relaxed))
            }
        };
        (get(&a.shared.mic), get(&a.shared.speaker))
    }

    /// Start recording into a new library entry. `speaker` is the playback
    /// device to record through loopback, if any.
    pub fn start(&mut self, lib: &Library, mic: MicSource, mic_label: &str, speaker: Option<&str>, label: &str) -> Result<Recording, RecError> {
        if self.active.is_some() {
            return Err(RecError::AlreadyRecording);
        }
        if matches!(mic, MicSource::None) && speaker.is_none() {
            return Err(RecError::NoSource);
        }

        let speaker_dev = match speaker {
            Some(name) => Some(devices::find_by_name(Kind::Output, name).ok_or(RecError::NoSpeaker)?),
            None => None,
        };
        let mic_dev = match &mic {
            MicSource::Device(name) => Some(devices::find_by_name(Kind::Input, name).ok_or(RecError::NoMic)?),
            _ => None,
        };

        let names: Vec<&str> = [(!matches!(mic, MicSource::None)).then_some(mic_label), speaker_dev.as_ref().map(|d| d.0.as_str())]
            .into_iter()
            .flatten()
            .collect();
        let rec = lib.create(label, &names.join(" + "), DateTime::now()).map_err(RecError::Library)?;

        let shared = Arc::new(Shared {
            started: Instant::now(),
            stop: AtomicBool::new(false),
            failed: Mutex::new(None),
            mic: Level::default(),
            speaker: Level::default(),
            mic_ring: Mutex::new(AudioRing::new(1)),
            speaker_ring: Mutex::new(AudioRing::new(1)),
        });

        let opened = (|| {
            let mut streams = Vec::new();
            let mut mic_rate = MicTap::RATE;
            if let Some((name, dev)) = &mic_dev {
                let (stream, rate) = open_capture(dev, Source::Mic, shared.clone()).map_err(|e| {
                    log_warn!("Could not open {name} for recording: {e}");
                    RecError::MicOpen(e)
                })?;
                streams.push(stream);
                mic_rate = rate;
            }
            let mut speaker_rate = None;
            if let Some((name, dev)) = &speaker_dev {
                let (stream, rate) = open_capture(dev, Source::Speaker, shared.clone()).map_err(|e| {
                    log_warn!("Could not open {name} for loopback recording: {e}");
                    RecError::SpeakerOpen(e)
                })?;
                streams.push(stream);
                speaker_rate = Some(rate);
            }
            let writer = WavWriter::create(&rec.audio_path()).map_err(|_| RecError::DiskWrite)?;
            Ok((streams, mic_rate, speaker_rate, writer))
        })();
        let (streams, mic_rate, speaker_rate, writer) = match opened {
            Ok(v) => v,
            Err(e) => {
                let _ = lib.delete(rec.id);
                return Err(e);
            }
        };

        let tap = match mic {
            MicSource::Engine(tap) => {
                tap.start();
                Some(tap)
            }
            _ => None,
        };
        let has_mic = tap.is_some() || mic_dev.is_some();
        let w_shared = shared.clone();
        let w_tap = tap.clone();
        let handle = std::thread::Builder::new()
            .name("meeting-writer".into())
            .spawn(move || write_loop(writer, w_shared, w_tap, has_mic.then_some(mic_rate), speaker_rate))
            .map_err(|e| RecError::Library(e.to_string()))?;

        for s in &streams {
            if let Err(e) = s.play() {
                log_warn!("Starting a recording stream failed: {e}");
                shared.fail(RecError::DeviceLost);
            }
        }
        log_info!("Recording {} from {:?} (mic at {} Hz, speaker at {:?} Hz)", rec.folder, names, mic_rate, speaker_rate);
        self.active = Some(Active { rec: rec.clone(), shared, streams, writer: Some(handle), tap, has_mic });
        Ok(rec)
    }

    /// Stop and save. Returns the finished recording, or None if idle.
    pub fn stop(&mut self, lib: &Library) -> Option<Recording> {
        let mut a = self.active.take()?;
        a.streams.clear(); // dropping a cpal stream stops it
        a.shared.stop.store(true, Ordering::Release);
        let duration = a.writer.take().and_then(|h| h.join().ok()).unwrap_or(0.0);
        if let Some(tap) = &a.tap {
            tap.stop();
        }
        if let Err(e) = lib.finish(a.rec.id, duration, duration > 0.0) {
            log_warn!("Could not mark {} as finished: {e}", a.rec.folder);
        }
        log_info!("Stopped {} after {duration:.1} s", a.rec.folder);
        lib.get(a.rec.id).ok().flatten()
    }

    /// Poll from the UI. An error means the recording must be stopped.
    pub fn check(&self) -> Option<RecError> {
        let a = self.active.as_ref()?;
        if let Some(e) = lock(&a.shared.failed).clone() {
            return Some(e);
        }
        let now = a.shared.now_ms();
        let last = a.shared.mic.last_ms.load(Ordering::Relaxed);
        if a.has_mic && now.saturating_sub(last) > STALL.as_millis() as u64 {
            return Some(RecError::DeviceLost);
        }
        None
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(a) = &mut self.active {
            a.streams.clear();
            a.shared.stop.store(true, Ordering::Release);
            if let Some(h) = a.writer.take() {
                let _ = h.join();
            }
        }
    }
}

fn write_loop(mut writer: WavWriter, shared: Arc<Shared>, tap: Option<MicTap>, mic_rate: Option<u32>, speaker_rate: Option<u32>) -> f64 {
    let mut mixer = Mixer::new(TARGET_RATE, 0.5, 0.15);
    let mut mic_rs = mic_rate.map(|r| Resampler::new(r, TARGET_RATE));
    let mut spk_rs = speaker_rate.map(|r| Resampler::new(r, TARGET_RATE));
    // Without a microphone, time itself is the master clock.
    let wall_clock = mic_rate.is_none();
    let (mut raw, mut resampled, mut out) = (Vec::new(), Vec::new(), Vec::new());
    let mut last_sync = Instant::now();
    let mut failed = false;
    loop {
        let stopping = shared.stop.load(Ordering::Acquire);
        if let Some(rs) = &mut mic_rs {
            raw.clear();
            match &tap {
                Some(t) => {
                    t.drain(&mut raw);
                    if !raw.is_empty() {
                        shared.mic.set(&raw, shared.now_ms());
                    }
                }
                None => lock(&shared.mic_ring).drain_into(&mut raw),
            }
            resampled.clear();
            rs.process(&raw, &mut resampled);
            mixer.add_master(&resampled);
        }
        let now_clock = || (shared.started.elapsed().as_secs_f64() * TARGET_RATE as f64) as u64;
        if wall_clock {
            mixer.advance_to(now_clock());
        }
        if let Some(rs) = &mut spk_rs {
            raw.clear();
            lock(&shared.speaker_ring).drain_into(&mut raw);
            if !raw.is_empty() {
                resampled.clear();
                rs.process(&raw, &mut resampled);
                mixer.add_second(&resampled);
            }
        }
        out.clear();
        mixer.flush(stopping, &mut out);
        if !failed && !out.is_empty() && writer.write(&out).is_err() {
            failed = true;
            shared.fail(RecError::DiskWrite);
        }
        if stopping {
            break;
        }
        if !failed && last_sync.elapsed() >= SYNC_EVERY {
            if writer.sync().is_err() {
                failed = true;
                shared.fail(RecError::DiskWrite);
            }
            last_sync = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if mixer.resyncs > 0 {
        log_info!("Computer sound was realigned {} times", mixer.resyncs);
    }
    let path = writer.path.clone();
    match writer.close() {
        Ok(d) => d,
        Err(e) => {
            log_warn!("Closing {} failed: {e}", path.display());
            wav::repair(&path).unwrap_or(0.0)
        }
    }
}

#[derive(Clone, Copy)]
enum Source {
    Mic,
    Speaker,
}

/// Open a capture stream on `dev`. On a playback device WASAPI records what
/// it plays (loopback). Returns the stream, not yet started, and its rate.
fn open_capture(dev: &cpal::Device, source: Source, shared: Arc<Shared>) -> Result<(cpal::Stream, u32), String> {
    let def = match source {
        Source::Mic => dev.default_input_config(),
        Source::Speaker => dev.default_output_config(),
    }
    .map_err(|e| e.to_string())?;
    let config = StreamConfig { channels: def.channels(), sample_rate: def.sample_rate(), buffer_size: cpal::BufferSize::Default };
    let rate = config.sample_rate;
    let channels = config.channels.max(1) as usize;
    *match source {
        Source::Mic => lock(&shared.mic_ring),
        Source::Speaker => lock(&shared.speaker_ring),
    } = AudioRing::new(rate as usize * 4);

    fn build<T>(dev: &cpal::Device, config: StreamConfig, channels: usize, source: Source, shared: Arc<Shared>) -> Result<cpal::Stream, cpal::Error>
    where
        T: SizedSample + Send + 'static,
        f32: FromSample<T>,
    {
        let mut mono: Vec<f32> = Vec::with_capacity(config.sample_rate as usize / 5);
        let err_shared = shared.clone();
        dev.build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                mono.clear();
                let scale = 1.0 / channels as f32;
                mono.extend(data.chunks_exact(channels).map(|f| f.iter().map(|s| f32::from_sample(*s)).sum::<f32>() * scale));
                let (level, ring) = match source {
                    Source::Mic => (&shared.mic, &shared.mic_ring),
                    Source::Speaker => (&shared.speaker, &shared.speaker_ring),
                };
                level.set(&mono, shared.now_ms());
                lock(ring).write(&mono);
            },
            move |e: cpal::Error| {
                if e.kind() == cpal::ErrorKind::DeviceChanged {
                    return;
                }
                log_warn!("Recording stream error: {e}");
                err_shared.fail(RecError::DeviceLost);
            },
            None,
        )
    }

    match def.sample_format() {
        SampleFormat::F32 => build::<f32>(dev, config, channels, source, shared),
        SampleFormat::I16 => build::<i16>(dev, config, channels, source, shared),
        SampleFormat::I32 => build::<i32>(dev, config, channels, source, shared),
        SampleFormat::U8 => build::<u8>(dev, config, channels, source, shared),
        SampleFormat::F64 => build::<f64>(dev, config, channels, source, shared),
        other => return Err(format!("unsupported sample format {other:?}")),
    }
    .map(|s| (s, rate))
    .map_err(|e| e.to_string())
}

/// Repair recordings a crash left marked as in progress. The audio up to the
/// last header sync is kept.
pub fn recover_unfinished(lib: &Library) {
    let Ok(unfinished) = lib.unfinished() else { return };
    for rec in unfinished {
        let duration = wav::repair(&rec.audio_path()).unwrap_or(0.0);
        let _ = lib.finish(rec.id, duration, duration > 0.0);
        log_info!("Recovered unfinished recording {} ({duration:.1} s)", rec.folder);
    }
}

/// Playback devices worth offering for "the computer sound": everything but
/// a virtual cable, which would only carry our own microphone.
pub fn speaker_choices() -> Vec<String> {
    devices::names(Kind::Output).into_iter().filter(|n| !devices::is_virtual_sink(n)).collect()
}

/// The microphones a meeting can be recorded from: every capture device but
/// the virtual cable's output (that is the cleaned signal already).
pub fn mic_choices() -> Vec<String> {
    devices::names(Kind::Input).into_iter().filter(|n| !devices::is_virtual_source(n)).collect()
}

/// The default playback device, unless it is a virtual cable.
pub fn default_speaker() -> Option<String> {
    devices::default_device(Kind::Output).map(|(n, _)| n).filter(|n| !devices::is_virtual_sink(n))
}
