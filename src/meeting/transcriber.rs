//! Speech to text, run locally: Whisper small through whisper.cpp (the
//! default), or NVIDIA Canary 1B v2 through ONNX Runtime (see `canary`).
//!
//! Swedish uses KB-Whisper small, Whisper fine-tuned on 50,000 hours of
//! Swedish by the National Library of Sweden. That training costs it its
//! English: given English speech it answers with a partial Swedish
//! translation. English therefore uses OpenAI's original Whisper small, the
//! model KB-Whisper was fine-tuned from.
//!
//! Each model is downloaded from Hugging Face the first time it is needed and
//! kept under %LOCALAPPDATA%. After that nothing leaves the computer. Which
//! file to fetch is decided from the repository's file list at download time
//! (the 8-bit quantisation when there is one: nearly lossless at half the
//! size), so a renamed file in the repository does not break the app.
//!
//! Long silences are cut out before Whisper sees the audio - it tends to
//! invent words for them - and the timestamps are mapped back afterwards.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use super::wav::{self, TARGET_RATE};

#[derive(Clone, Copy, Debug)]
pub struct ModelSpec {
    pub language: &'static str,
    /// The Hugging Face repository.
    pub repo: &'static str,
    /// The file names to choose from: `<prefix>.bin` or `<prefix>-<quant>.bin`.
    pub prefix: &'static str,
}

pub const MODELS: [ModelSpec; 2] = [
    ModelSpec { language: "sv", repo: "KBLab/kb-whisper-small", prefix: "ggml-model" },
    ModelSpec { language: "en", repo: "ggerganov/whisper.cpp", prefix: "ggml-small" },
];

pub const LANGUAGES: [&str; 2] = ["sv", "en"];

/// Which speech model transcribes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// KB-Whisper small for Swedish, Whisper small for English.
    Whisper,
    /// Canary 1B v2, one model for both languages.
    Canary,
}

impl Engine {
    pub const ALL: [Engine; 2] = [Engine::Whisper, Engine::Canary];

    pub fn id(self) -> &'static str {
        match self {
            Engine::Whisper => "whisper",
            Engine::Canary => "canary",
        }
    }

    /// Anything unknown is Whisper, the default.
    pub fn from_id(id: &str) -> Engine {
        Engine::ALL.into_iter().find(|e| e.id() == id).unwrap_or(Engine::Whisper)
    }
}

/// Best first. Unquantised is the fallback.
const QUANT_PREFERENCE: [&str; 4] = ["q8_0", "q5_1", "q5_0", ""];

pub fn spec(language: &str) -> ModelSpec {
    MODELS.into_iter().find(|m| m.language == language).unwrap_or(MODELS[0])
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrError {
    Cancelled,
    Download(String),
    Model(String),
    Audio(String),
    Failed(String),
}

impl std::fmt::Display for TrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrError::Cancelled => write!(f, "cancelled"),
            TrError::Download(e) | TrError::Model(e) | TrError::Audio(e) | TrError::Failed(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub fn timestamp(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// One line per segment: "[00:01:23] What was said.".
pub fn format_transcript(segments: &[Segment]) -> String {
    segments
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| format!("[{}] {}", timestamp(s.start), s.text.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

// -------------------------------------------------------------------- models

pub fn models_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join(crate::config::APP_NAME))
        .unwrap_or_else(crate::config::config_dir);
    base.join("models")
}

fn model_folder(spec: &ModelSpec) -> PathBuf {
    models_dir().join(spec.repo.rsplit('/').next().unwrap_or(spec.repo))
}

/// The downloaded model file, if there is one.
pub fn installed(spec: &ModelSpec) -> Option<PathBuf> {
    let entries = std::fs::read_dir(model_folder(spec)).ok()?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "bin") && p.is_file())
        .collect();
    files.sort();
    files.into_iter().next()
}

/// Pick the file to download from a repository's file list.
pub fn choose_file(files: &[String], prefix: &str) -> Option<String> {
    let base = |f: &String| f.rsplit('/').next().unwrap_or(f).to_string();
    for quant in QUANT_PREFERENCE {
        let wanted = if quant.is_empty() { format!("{prefix}.bin") } else { format!("{prefix}-{quant}.bin") };
        if let Some(f) = files.iter().find(|f| base(f) == wanted) {
            return Some(f.clone());
        }
    }
    // Some other quantisation: any "<prefix>-q….bin".
    files.iter().find(|f| base(f).starts_with(&format!("{prefix}-q")) && base(f).ends_with(".bin")).cloned()
}

pub(crate) fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(15)))
        .timeout_per_read(Some(std::time::Duration::from_secs(60)))
        .build()
        .into()
}

/// Download the model for `spec`. `on_progress` gets the fraction done.
pub fn download(spec: &ModelSpec, on_progress: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<PathBuf, TrError> {
    let fail = |e: &dyn std::fmt::Display| TrError::Download(e.to_string());
    let agent = http();
    let listing: serde_json::Value = agent
        .get(&format!("https://huggingface.co/api/models/{}", spec.repo))
        .call()
        .map_err(|e| fail(&e))?
        .body_mut()
        .read_json()
        .map_err(|e| fail(&e))?;
    let files: Vec<String> = listing["siblings"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s["rfilename"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let file = choose_file(&files, spec.prefix)
        .ok_or_else(|| fail(&format!("no whisper.cpp model ({}*.bin) in {}", spec.prefix, spec.repo)))?;
    crate::log_info!("Downloading {}/{}", spec.repo, file);

    let folder = model_folder(spec);
    std::fs::create_dir_all(&folder).map_err(|e| fail(&e))?;
    let name = file.rsplit('/').next().unwrap_or(&file).to_string();
    let target = folder.join(&name);
    let url = format!("https://huggingface.co/{}/resolve/main/{}", spec.repo, file);
    let done = fetch(&agent, &url, &target, cancel, &mut |done, total| {
        if total > 0 {
            on_progress(done as f32 / total as f32);
        }
    })?;
    crate::log_info!("Downloaded {} ({:.0} MB)", target.display(), done as f64 / 1e6);
    Ok(target)
}

/// Download `url` to `target` through a `.part` file, so a broken download
/// never looks finished. `on_progress` gets the bytes done and the total (0
/// when unknown). Returns the size.
pub(crate) fn fetch(
    agent: &ureq::Agent,
    url: &str,
    target: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, TrError> {
    let fail = |e: &dyn std::fmt::Display| TrError::Download(e.to_string());
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let partial = target.with_file_name(format!("{name}.part"));
    let mut resp = agent.get(url).call().map_err(|e| fail(&e))?;
    let total = resp.body().content_length().unwrap_or(0);
    let mut reader = resp.body_mut().with_config().limit(u64::MAX).reader();
    let mut out = std::fs::File::create(&partial).map_err(|e| fail(&e))?;
    let mut buf = vec![0u8; 1 << 16];
    let mut done = 0u64;
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(TrError::Cancelled);
        }
        match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Err(e) = out.write_all(&buf[..n]) {
                    break Err(fail(&e));
                }
                done += n as u64;
                on_progress(done, total);
            }
            Err(e) => break Err(fail(&e)),
        }
    };
    drop(out);
    if let Err(e) = result.and_then(|_| std::fs::rename(&partial, target).map_err(|e| fail(&e))) {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    Ok(done)
}

// ------------------------------------------------------------ silence removal

const FRAME: usize = 480; // 30 ms at 16 kHz

/// Where someone is speaking, as sample ranges. Generous on purpose: the aim
/// is only to keep long silences away from Whisper.
pub fn speech_regions(samples: &[i16]) -> Vec<(usize, usize)> {
    let frames: Vec<f32> = samples
        .chunks(FRAME)
        .map(|c| {
            let e = c.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / c.len().max(1) as f64;
            (20.0 * (e.sqrt() / 32768.0).max(1e-6).log10()) as f32
        })
        .collect();
    if frames.is_empty() {
        return Vec::new();
    }
    let mut sorted = frames.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let floor = sorted[sorted.len() / 10];
    let threshold = (floor + 10.0).clamp(-58.0, -40.0);

    let rate = TARGET_RATE as f64;
    let to_frames = |seconds: f64| (seconds * rate / FRAME as f64).round() as usize;
    let (merge_gap, pad, min_active) = (to_frames(1.0), to_frames(0.3), to_frames(0.2).max(1));

    // Runs of loud frames, merged across short gaps.
    let mut runs: Vec<(usize, usize, usize)> = Vec::new(); // (first, end, active frames)
    for (i, &db) in frames.iter().enumerate() {
        if db <= threshold {
            continue;
        }
        match runs.last_mut() {
            Some(r) if i - r.1 <= merge_gap => {
                r.1 = i + 1;
                r.2 += 1;
            }
            _ => runs.push((i, i + 1, 1)),
        }
    }
    let mut regions: Vec<(usize, usize)> = Vec::new();
    for (first, end, active) in runs {
        if active < min_active {
            continue;
        }
        let start = first.saturating_sub(pad) * FRAME;
        let stop = ((end + pad) * FRAME).min(samples.len());
        match regions.last_mut() {
            Some(r) if start <= r.1 => r.1 = r.1.max(stop),
            _ => regions.push((start, stop)),
        }
    }
    regions
}

/// Speech pieces grouped into blocks of at most `max_len` samples, so a long
/// meeting never has to sit in memory as floats all at once. A piece longer
/// than a block is cut hard.
pub fn plan_blocks(regions: &[(usize, usize)], max_len: usize) -> Vec<Vec<(usize, usize)>> {
    let mut blocks: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut current: Vec<(usize, usize)> = Vec::new();
    let mut size = 0;
    for &(mut start, end) in regions {
        while start < end {
            let room = max_len - size;
            let take = (end - start).min(room);
            if take == 0 || (size > 0 && end - start > room && end - start <= max_len) {
                // Start a new block rather than split a piece that fits in one.
                blocks.push(std::mem::take(&mut current));
                size = 0;
                continue;
            }
            current.push((start, start + take));
            size += take;
            start += take;
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

/// A time in the concatenated block audio, back on the recording's timeline.
pub fn map_time(pieces: &[(usize, usize)], t_samples: usize) -> usize {
    let mut offset = 0;
    for &(start, end) in pieces {
        let len = end - start;
        if t_samples < offset + len {
            return start + (t_samples - offset);
        }
        offset += len;
    }
    pieces.last().map(|&(_, end)| end).unwrap_or(0)
}

// --------------------------------------------------------------- transcribing

pub enum Stage {
    Downloading,
    Loading,
    Transcribing,
}

pub fn transcribe(
    audio_path: &Path,
    engine: Engine,
    language: &str,
    on_stage: &mut dyn FnMut(Stage),
    on_progress: &mut dyn FnMut(Option<f32>),
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<Segment>, TrError> {
    match engine {
        Engine::Whisper => transcribe_whisper(audio_path, language, on_stage, on_progress, cancel),
        Engine::Canary => transcribe_canary(audio_path, language, on_stage, on_progress, cancel),
    }
}

fn transcribe_canary(
    audio_path: &Path,
    language: &str,
    on_stage: &mut dyn FnMut(Stage),
    on_progress: &mut dyn FnMut(Option<f32>),
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<Segment>, TrError> {
    use super::canary;
    let folder = match canary::installed() {
        Some(f) => f,
        None => {
            on_stage(Stage::Downloading);
            on_progress(Some(0.0));
            canary::download(&mut |f| on_progress(Some(f)), cancel)?
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(TrError::Cancelled);
    }

    on_stage(Stage::Loading);
    on_progress(None);
    let samples = wav::read_wav(audio_path).map_err(TrError::Audio)?;
    let regions = speech_regions(&samples);
    let speech: usize = regions.iter().map(|r| r.1 - r.0).sum();
    crate::log_info!(
        "Transcribing {} ({:.0} s, {:.0} s of it speech) in {language} with {}",
        audio_path.display(),
        samples.len() as f64 / TARGET_RATE as f64,
        speech as f64 / TARGET_RATE as f64,
        canary::NAME
    );
    if regions.is_empty() {
        return Ok(Vec::new());
    }
    let mut model = canary::Canary::load(&folder)?;
    on_stage(Stage::Transcribing);
    on_progress(Some(0.0));
    let segments = canary::transcribe_regions(&mut model, &samples, &regions, language, &mut |f| on_progress(Some(f)), cancel)?;
    on_progress(Some(1.0));
    Ok(segments)
}

fn transcribe_whisper(
    audio_path: &Path,
    language: &str,
    on_stage: &mut dyn FnMut(Stage),
    on_progress: &mut dyn FnMut(Option<f32>),
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<Segment>, TrError> {
    let spec = spec(language);
    let model = match installed(&spec) {
        Some(m) => m,
        None => {
            on_stage(Stage::Downloading);
            on_progress(Some(0.0));
            download(&spec, &mut |f| on_progress(Some(f)), cancel)?
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(TrError::Cancelled);
    }

    on_stage(Stage::Loading);
    on_progress(None);
    let samples = wav::read_wav(audio_path).map_err(TrError::Audio)?;
    let regions = speech_regions(&samples);
    let speech: usize = regions.iter().map(|r| r.1 - r.0).sum();
    crate::log_info!(
        "Transcribing {} ({:.0} s, {:.0} s of it speech) in {language} with {}",
        audio_path.display(),
        samples.len() as f64 / TARGET_RATE as f64,
        speech as f64 / TARGET_RATE as f64,
        model.display()
    );
    if regions.is_empty() {
        return Ok(Vec::new());
    }

    whisper_rs::install_logging_hooks(); // whisper.cpp's chatter goes nowhere
    let ctx = whisper_rs::WhisperContext::new_with_params(&model, whisper_rs::WhisperContextParameters::default())
        .map_err(|e| TrError::Model(format!("{}: {e}", model.display())))?;
    let mut state = ctx.create_state().map_err(|e| TrError::Model(e.to_string()))?;
    on_stage(Stage::Transcribing);
    on_progress(Some(0.0));

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8) as i32;
    let blocks = plan_blocks(&regions, 10 * 60 * TARGET_RATE as usize);
    let mut segments = Vec::new();
    let mut done = 0usize;
    for pieces in &blocks {
        let audio: Vec<f32> =
            pieces.iter().flat_map(|&(s, e)| samples[s..e].iter().map(|&x| x as f32 / 32768.0)).collect();
        let percent = Arc::new(AtomicI32::new(0));
        let mut params = whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 });
        params.set_language(Some(spec.language));
        params.set_n_threads(threads);
        params.set_translate(false);
        // Recommended by KBLab: stops one bad segment from dragging
        // hallucinations into the next.
        params.set_no_context(true);
        params.set_suppress_blank(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_special(false);
        params.set_print_timestamps(false);
        let p = percent.clone();
        params.set_progress_callback_safe(move |v: i32| p.store(v, Ordering::Relaxed));
        let c = cancel.clone();
        params.set_abort_callback_safe(move || c.load(Ordering::Relaxed));

        // Run on a helper thread so progress can be reported while it works.
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| state.full(params, &audio));
            while !worker.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let block = percent.load(Ordering::Relaxed).clamp(0, 100) as f32 / 100.0;
                on_progress(Some(((done as f32 + block * audio.len() as f32) / speech as f32).min(1.0)));
            }
            worker.join()
        });
        if cancel.load(Ordering::Relaxed) {
            return Err(TrError::Cancelled);
        }
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(TrError::Failed(e.to_string())),
            Err(_) => return Err(TrError::Failed("whisper.cpp crashed".into())),
        }
        for seg in state.as_iter() {
            let text = seg.to_str_lossy().map(|t| t.trim().to_string()).unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let at = |cs: i64| {
                let t = (cs.max(0) as usize * TARGET_RATE as usize / 100).min(audio.len().saturating_sub(1));
                map_time(pieces, t) as f64 / TARGET_RATE as f64
            };
            segments.push(Segment { start: at(seg.start_timestamp()), end: at(seg.end_timestamp()), text });
        }
        done += audio.len();
    }
    on_progress(Some(1.0));
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_best_model_file() {
        let files: Vec<String> =
            ["README.md", "ggml-model.bin", "ggml-model-q5_0.bin", "ggml-model-q8_0.bin"].map(String::from).to_vec();
        assert_eq!(choose_file(&files, "ggml-model").as_deref(), Some("ggml-model-q8_0.bin"));
        let cpp: Vec<String> = ["ggml-small.en.bin", "ggml-small.en-q5_1.bin", "ggml-small.bin", "ggml-small-q5_1.bin"]
            .map(String::from)
            .to_vec();
        assert_eq!(choose_file(&cpp, "ggml-small").as_deref(), Some("ggml-small-q5_1.bin"));
        let odd: Vec<String> = ["ggml/ggml-model-q4_k.bin".to_string()].to_vec();
        assert_eq!(choose_file(&odd, "ggml-model").as_deref(), Some("ggml/ggml-model-q4_k.bin"));
        assert_eq!(choose_file(&["model.safetensors".to_string()], "ggml-model"), None);
    }

    #[test]
    fn finds_speech_between_silences() {
        let rate = TARGET_RATE as usize;
        let mut rng = crate::testutil::Rng::new(3);
        let mut x: Vec<i16> = (0..rate * 30).map(|_| (rng.normal() * 30.0) as i16).collect(); // -60 dBFS hiss
        for (a, b) in [(5, 8), (8, 9), (20, 22)] {
            for (i, s) in x[a * rate..b * rate].iter_mut().enumerate() {
                *s = ((i as f32 * 0.07).sin() * 6000.0) as i16;
            }
        }
        x[15 * rate + 100] = 20000; // a click is not speech
        let regions = speech_regions(&x);
        assert_eq!(regions.len(), 2, "{regions:?}");
        let secs = |r: (usize, usize)| (r.0 as f64 / rate as f64, r.1 as f64 / rate as f64);
        let (a, b) = (secs(regions[0]), secs(regions[1]));
        assert!(a.0 > 4.5 && a.0 <= 5.0 && a.1 >= 9.0 && a.1 < 9.5, "{a:?}");
        assert!(b.0 > 19.5 && b.1 < 22.5, "{b:?}");
        assert!(speech_regions(&vec![0i16; rate * 5]).is_empty());
    }

    #[test]
    fn blocks_and_time_mapping() {
        let blocks = plan_blocks(&[(0, 50), (100, 180), (200, 450)], 100);
        // A piece too long for any block tops up the current one first.
        assert_eq!(
            blocks,
            vec![vec![(0, 50)], vec![(100, 180), (200, 220)], vec![(220, 320)], vec![(320, 420)], vec![(420, 450)]]
        );
        let blocks = plan_blocks(&[(0, 30), (100, 130), (200, 230), (300, 330)], 100);
        assert_eq!(blocks, vec![vec![(0, 30), (100, 130), (200, 230)], vec![(300, 330)]]);
        let pieces = [(100, 150), (400, 500)];
        assert_eq!(map_time(&pieces, 0), 100);
        assert_eq!(map_time(&pieces, 49), 149);
        assert_eq!(map_time(&pieces, 50), 400);
        assert_eq!(map_time(&pieces, 1000), 500);
    }

    #[test]
    fn engine_ids() {
        for e in Engine::ALL {
            assert_eq!(Engine::from_id(e.id()), e);
        }
        assert_eq!(Engine::from_id(""), Engine::Whisper);
    }

    #[test]
    fn transcript_format() {
        let segs = [
            Segment { start: 83.4, end: 85.0, text: " Hej allihop. ".into() },
            Segment { start: 3725.0, end: 3726.0, text: " ".into() },
            Segment { start: 3725.0, end: 3726.0, text: "Slut.".into() },
        ];
        assert_eq!(format_transcript(&segs), "[00:01:23] Hej allihop.\n[01:02:05] Slut.");
    }
}
