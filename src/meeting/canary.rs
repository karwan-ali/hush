//! Speech to text with NVIDIA Canary 1B v2, run locally with ONNX Runtime.
//!
//! Canary is one multilingual model for 25 European languages, Swedish and
//! English among them, so unlike Whisper the same model serves both. It is an
//! encoder-decoder: a FastConformer turns 128-band log-mel features into
//! embeddings, and a Transformer decoder writes the text token by token after
//! a short prompt that names the language.
//!
//! The ONNX export is Ilya Stupakov's (istupakov/canary-1b-v2-onnx, made for
//! his onnx-asr package). The feature extraction and the decoding below follow
//! onnx-asr's NeMo implementation. The 8-bit version is used when the
//! repository has one: about a quarter of the size and nearly as accurate.
//!
//! Canary was trained on clips of up to about 40 seconds, so speech is fed to
//! it in pieces of at most [`MAX_CHUNK_SECONDS`], cut in pauses where
//! possible. Each piece becomes one line of the transcript.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use realfft::RealFftPlanner;

use super::transcriber::{self, Segment, TrError};
use super::wav::TARGET_RATE;

pub const REPO: &str = "istupakov/canary-1b-v2-onnx";
/// The name shown in the UI.
pub const NAME: &str = "Canary 1B v2";
/// Written once every file is in place, listing them.
const COMPLETE_MARKER: &str = "complete.txt";

pub const MAX_CHUNK_SECONDS: f64 = 30.0;

// ------------------------------------------------------------------- files

/// The files to download from the repository's file list: the encoder and
/// decoder (8-bit when there is such a version, otherwise full precision with
/// any external weight file), the vocabulary and the config if present.
pub fn choose_files(files: &[String]) -> Option<Vec<String>> {
    let has = |name: &str| files.iter().any(|f| f == name);
    let mut chosen = Vec::new();
    for base in ["encoder-model", "decoder-model"] {
        let int8 = [format!("{base}.int8.onnx"), format!("{base}_int8.onnx"), format!("{base}-int8.onnx")];
        if let Some(f) = int8.iter().find(|f| has(f)) {
            chosen.push(f.clone());
            continue;
        }
        let full = format!("{base}.onnx");
        if !has(&full) {
            return None;
        }
        chosen.push(full.clone());
        // Weights over 2 GB live in a file next to the graph.
        for data in [format!("{full}.data"), format!("{full}_data"), format!("{base}.data")] {
            if has(&data) {
                chosen.push(data);
            }
        }
    }
    if !has("vocab.txt") {
        return None;
    }
    chosen.push("vocab.txt".into());
    if has("config.json") {
        chosen.push("config.json".into());
    }
    Some(chosen)
}

pub fn model_folder() -> PathBuf {
    transcriber::models_dir().join(REPO.rsplit('/').next().unwrap_or(REPO))
}

/// The model's folder, if it has been downloaded completely.
pub fn installed() -> Option<PathBuf> {
    let folder = model_folder();
    let listing = std::fs::read_to_string(folder.join(COMPLETE_MARKER)).ok()?;
    let complete = listing.lines().filter(|l| !l.trim().is_empty()).all(|f| folder.join(f.trim()).is_file());
    complete.then_some(folder)
}

pub fn download(on_progress: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<PathBuf, TrError> {
    let fail = |e: &dyn std::fmt::Display| TrError::Download(e.to_string());
    let agent = transcriber::http();
    let listing: serde_json::Value = agent
        .get(&format!("https://huggingface.co/api/models/{REPO}?blobs=true"))
        .call()
        .map_err(|e| fail(&e))?
        .body_mut()
        .read_json()
        .map_err(|e| fail(&e))?;
    let siblings = listing["siblings"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = siblings.iter().filter_map(|s| s["rfilename"].as_str().map(str::to_string)).collect();
    let size_of = |name: &str| {
        siblings.iter().find(|s| s["rfilename"].as_str() == Some(name)).and_then(|s| s["size"].as_u64()).unwrap_or(0)
    };
    let files = choose_files(&names).ok_or_else(|| fail(&format!("no Canary ONNX model in {REPO}")))?;
    let total: u64 = files.iter().map(|f| size_of(f)).sum();
    crate::log_info!("Downloading {REPO}: {} ({:.0} MB)", files.join(", "), total as f64 / 1e6);

    let folder = model_folder();
    std::fs::create_dir_all(&folder).map_err(|e| fail(&e))?;
    let _ = std::fs::remove_file(folder.join(COMPLETE_MARKER));
    let mut done_before = 0u64;
    for (i, file) in files.iter().enumerate() {
        let size = size_of(file);
        let target = folder.join(file);
        // A file left from an interrupted download of the full set.
        let have = std::fs::metadata(&target).map(|m| m.len()).ok();
        if size == 0 || have != Some(size) {
            let url = format!("https://huggingface.co/{REPO}/resolve/main/{file}");
            let count = files.len() as f32;
            transcriber::fetch(&agent, &url, &target, cancel, &mut |done, len| {
                let fraction = if total > 0 {
                    (done_before + done) as f32 / total as f32
                } else if len > 0 {
                    (i as f32 + done as f32 / len as f32) / count
                } else {
                    i as f32 / count
                };
                on_progress(fraction.min(1.0));
            })?;
        }
        done_before += size;
    }
    std::fs::write(folder.join(COMPLETE_MARKER), files.join("\n")).map_err(|e| fail(&e))?;
    crate::log_info!("Downloaded {REPO} to {}", folder.display());
    Ok(folder)
}

// -------------------------------------------------------- feature extraction

const N_FFT: usize = 512;
const WIN_LENGTH: usize = 400;
const HOP: usize = 160;
const N_MELS: usize = 128;
const PREEMPH: f32 = 0.97;
const LOG_GUARD: f32 = 5.960_464_5e-8; // 2^-24

/// Mel filterbank as librosa builds it with Slaney's scale and area
/// normalisation (what NeMo uses), `N_FFT / 2 + 1` weights per band.
pub fn mel_filterbank() -> Vec<Vec<f32>> {
    let sr = TARGET_RATE as f64;
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    let hz_to_mel = |f: f64| if f >= min_log_hz { min_log_mel + (f / min_log_hz).ln() / logstep } else { f / f_sp };
    let mel_to_hz = |m: f64| if m >= min_log_mel { min_log_hz * (logstep * (m - min_log_mel)).exp() } else { f_sp * m };

    let bins = N_FFT / 2 + 1;
    let fft_freqs: Vec<f64> = (0..bins).map(|i| i as f64 * sr / N_FFT as f64).collect();
    let top = hz_to_mel(sr / 2.0);
    let mel_f: Vec<f64> = (0..N_MELS + 2).map(|i| mel_to_hz(top * i as f64 / (N_MELS + 1) as f64)).collect();
    (0..N_MELS)
        .map(|m| {
            let (lo, mid, hi) = (mel_f[m], mel_f[m + 1], mel_f[m + 2]);
            let norm = 2.0 / (hi - lo);
            fft_freqs
                .iter()
                .map(|&f| {
                    let rising = (f - lo) / (mid - lo);
                    let falling = (hi - f) / (hi - mid);
                    (rising.min(falling).max(0.0) * norm) as f32
                })
                .collect()
        })
        .collect()
}

/// NeMo's log-mel features with per-band normalisation, laid out as
/// `[N_MELS][frames]`. Returns the features and the number of frames.
pub fn features(audio: &[f32], filterbank: &[Vec<f32>]) -> (Vec<f32>, usize) {
    let n = audio.len();
    let mut emphasised = Vec::with_capacity(n + N_FFT);
    emphasised.extend(std::iter::repeat_n(0.0f32, N_FFT / 2));
    for i in 0..n {
        let prev = if i > 0 { audio[i - 1] } else { 0.0 };
        emphasised.push(audio[i] - PREEMPH * prev);
    }
    emphasised.extend(std::iter::repeat_n(0.0f32, N_FFT / 2));

    // Symmetric Hann window of WIN_LENGTH, centred in N_FFT.
    let offset = (N_FFT - WIN_LENGTH) / 2;
    let mut window = vec![0.0f32; N_FFT];
    for i in 0..WIN_LENGTH {
        let x = 2.0 * std::f64::consts::PI * i as f64 / (WIN_LENGTH - 1) as f64;
        window[offset + i] = (0.5 - 0.5 * x.cos()) as f32;
    }

    let frames = n / HOP + 1;
    let valid = n / HOP; // frames that count, as NeMo has it
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(N_FFT);
    let mut input = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let mut power = vec![0.0f32; N_FFT / 2 + 1];
    let mut out = vec![0.0f32; N_MELS * frames];
    for t in 0..frames {
        let start = t * HOP;
        for (k, x) in input.iter_mut().enumerate() {
            *x = emphasised.get(start + k).copied().unwrap_or(0.0) * window[k];
        }
        if fft.process(&mut input, &mut spectrum).is_err() {
            continue;
        }
        for (p, c) in power.iter_mut().zip(&spectrum) {
            *p = c.norm_sqr();
        }
        for (m, weights) in filterbank.iter().enumerate() {
            let energy: f32 = weights.iter().zip(&power).map(|(w, p)| w * p).sum();
            out[m * frames + t] = (energy + LOG_GUARD).ln();
        }
    }

    // Each band to zero mean and unit variance over the valid frames; the
    // rest are zero.
    for m in 0..N_MELS {
        let row = &mut out[m * frames..(m + 1) * frames];
        if valid == 0 {
            row.iter_mut().for_each(|x| *x = 0.0);
            continue;
        }
        let mean = row[..valid].iter().map(|&x| x as f64).sum::<f64>() / valid as f64;
        let var = row[..valid].iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / (valid.max(2) - 1) as f64;
        let scale = 1.0 / (var.sqrt() + 1e-5);
        for (t, x) in row.iter_mut().enumerate() {
            *x = if t < valid { ((*x as f64 - mean) * scale) as f32 } else { 0.0 };
        }
    }
    (out, frames)
}

// ------------------------------------------------------------------ chunks

/// Cut speech regions into pieces of at most `max_len` samples. A region that
/// is too long is cut at its quietest 30 ms in the last quarter of the piece,
/// so the cut falls in a pause between words rather than in one.
pub fn chunks(samples: &[i16], regions: &[(usize, usize)], max_len: usize) -> Vec<(usize, usize)> {
    const FRAME: usize = 480;
    let energy = |a: usize| -> f64 {
        samples[a..(a + FRAME).min(samples.len())].iter().map(|&s| (s as f64) * (s as f64)).sum()
    };
    let mut out = Vec::new();
    for &(mut start, end) in regions {
        while end - start > max_len {
            let lo = start + max_len * 3 / 4;
            let hi = start + max_len - FRAME;
            let mut best = (f64::MAX, start + max_len);
            let mut a = lo;
            while a <= hi {
                let e = energy(a);
                if e < best.0 {
                    best = (e, a + FRAME / 2);
                }
                a += FRAME / 2;
            }
            out.push((start, best.1));
            start = best.1;
        }
        if end > start {
            out.push((start, end));
        }
    }
    out
}

// ---------------------------------------------------------------- decoding

pub struct Vocab {
    tokens: HashMap<usize, String>,
    ids: HashMap<String, usize>,
}

impl Vocab {
    /// One "token id" pair per line; "▁" stands for a space.
    pub fn parse(text: &str) -> Result<Vocab, String> {
        let mut tokens = HashMap::new();
        let mut ids = HashMap::new();
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let (token, id) = line.rsplit_once(' ').ok_or_else(|| format!("bad vocabulary line: {line:?}"))?;
            let id: usize = id.trim().parse().map_err(|_| format!("bad vocabulary line: {line:?}"))?;
            let token = token.replace('\u{2581}', " ");
            ids.insert(token.clone(), id);
            tokens.insert(id, token);
        }
        Ok(Vocab { tokens, ids })
    }

    pub fn id(&self, token: &str) -> Result<usize, String> {
        self.ids.get(token).copied().ok_or_else(|| format!("{token} is missing from the vocabulary"))
    }

    /// The prompt that asks for a transcript in `language` with punctuation
    /// and capitals.
    pub fn prompt(&self, language: &str) -> Result<Vec<i64>, String> {
        let lang = format!("<|{language}|>");
        [
            " ",
            "<|startofcontext|>",
            "<|startoftranscript|>",
            "<|emo:undefined|>",
            &lang,
            &lang,
            "<|pnc|>",
            "<|noitn|>",
            "<|notimestamp|>",
            "<|nodiarize|>",
        ]
        .iter()
        .map(|t| self.id(t).map(|i| i as i64))
        .collect()
    }

    /// Text from token ids. Special tokens are dropped, and a space only
    /// stays where a word follows it.
    pub fn decode(&self, ids: &[i64]) -> String {
        let joined: String = ids
            .iter()
            .filter_map(|&i| self.tokens.get(&(i as usize)))
            .filter(|t| !t.starts_with("<|"))
            .map(String::as_str)
            .collect();
        let chars: Vec<char> = joined.chars().collect();
        let mut text = String::with_capacity(joined.len());
        for (i, &c) in chars.iter().enumerate() {
            if c.is_whitespace() {
                let word_follows = chars.get(i + 1).is_some_and(|n| n.is_alphanumeric() || *n == '_');
                if i == 0 || !word_follows {
                    continue;
                }
                text.push(' ');
            } else {
                text.push(c);
            }
        }
        text
    }
}

/// The two networks, loaded and ready.
pub struct Canary {
    encoder: ort::session::Session,
    decoder: ort::session::Session,
    vocab: Vocab,
    filterbank: Vec<Vec<f32>>,
    eos: i64,
    /// Decoder memory: layers and width, from the model.
    mem_layers: usize,
    mem_width: usize,
    max_tokens: usize,
    // Keeps ONNX Runtime alive for as long as the sessions.
    _env: ort::environment::Environment,
}

fn ort_err(e: impl std::fmt::Display) -> TrError {
    TrError::Model(e.to_string())
}

fn find_file(folder: &Path, base: &str) -> Option<PathBuf> {
    let listing = std::fs::read_to_string(folder.join(COMPLETE_MARKER)).ok()?;
    listing.lines().map(str::trim).find(|f| f.starts_with(base) && f.ends_with(".onnx")).map(|f| folder.join(f))
}

impl Canary {
    pub fn load(folder: &Path) -> Result<Canary, TrError> {
        let vocab_text = std::fs::read_to_string(folder.join("vocab.txt")).map_err(ort_err)?;
        let vocab = Vocab::parse(&vocab_text).map_err(TrError::Model)?;
        let eos = vocab.id("<|endoftext|>").map_err(TrError::Model)? as i64;
        let max_tokens = std::fs::read_to_string(folder.join("config.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|c| c["max_sequence_length"].as_u64())
            .unwrap_or(1024) as usize;

        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
        let env = ort::init().with_name("canary").build().map_err(ort_err)?;
        let open = |base: &str| -> Result<ort::session::Session, TrError> {
            let path = find_file(folder, base).ok_or_else(|| TrError::Model(format!("{base} missing")))?;
            ort::session::Session::builder(&env)
                .map_err(ort_err)?
                .with_intra_threads(threads)
                .map_err(ort_err)?
                .commit_from_file(&path)
                .map_err(|e| TrError::Model(format!("{}: {e}", path.display())))
        };
        let encoder = open("encoder-model")?;
        let decoder = open("decoder-model")?;
        let mems = decoder
            .inputs()
            .iter()
            .find(|i| i.name() == "decoder_mems")
            .and_then(|i| i.dtype().tensor_shape().map(|s| s.to_vec()))
            .ok_or_else(|| TrError::Model("the decoder has no decoder_mems input".into()))?;
        if mems.len() != 4 || mems[0] <= 0 || mems[3] <= 0 {
            return Err(TrError::Model(format!("unexpected decoder_mems shape {mems:?}")));
        }
        Ok(Canary {
            encoder,
            decoder,
            vocab,
            filterbank: mel_filterbank(),
            eos,
            mem_layers: mems[0] as usize,
            mem_width: mems[3] as usize,
            max_tokens,
            _env: env,
        })
    }

    /// Transcribe one piece of speech (16 kHz, -1..1).
    pub fn transcribe(&mut self, audio: &[f32], language: &str, cancel: &AtomicBool) -> Result<String, TrError> {
        use ort::value::Tensor;

        let (feats, frames) = features(audio, &self.filterbank);
        let valid = (audio.len() / HOP) as i64;
        let outputs = self
            .encoder
            .run(ort::inputs! {
                "audio_signal" => Tensor::from_array(([1usize, N_MELS, frames], feats)).map_err(ort_err)?,
                "length" => Tensor::from_array(([1usize], vec![valid])).map_err(ort_err)?,
            })
            .map_err(ort_err)?;
        let (emb_shape, emb) = outputs["encoder_embeddings"].try_extract_tensor::<f32>().map_err(ort_err)?;
        let emb_shape: Vec<usize> = emb_shape.iter().map(|&d| d as usize).collect();
        let emb = emb.to_vec();
        let (mask_shape, mask) = outputs["encoder_mask"].try_extract_tensor::<i64>().map_err(ort_err)?;
        let mask_shape: Vec<usize> = mask_shape.iter().map(|&d| d as usize).collect();
        let mask = mask.to_vec();
        drop(outputs);

        let prompt = self.vocab.prompt(language).map_err(TrError::Model)?;
        let mut tokens = prompt.clone();
        let mut mems_shape = vec![self.mem_layers, 1, 0, self.mem_width];
        let mut mems: Vec<f32> = Vec::new();
        while tokens.len() < self.max_tokens {
            if cancel.load(Ordering::Relaxed) {
                return Err(TrError::Cancelled);
            }
            // The whole prompt the first time, then only the newest token.
            let input: Vec<i64> = if mems.is_empty() { tokens.clone() } else { vec![*tokens.last().unwrap_or(&0)] };
            let outputs = self
                .decoder
                .run(ort::inputs! {
                    "input_ids" => Tensor::from_array(([1usize, input.len()], input)).map_err(ort_err)?,
                    "encoder_embeddings" => Tensor::from_array((emb_shape.clone(), emb.clone())).map_err(ort_err)?,
                    "encoder_mask" => Tensor::from_array((mask_shape.clone(), mask.clone())).map_err(ort_err)?,
                    "decoder_mems" => Tensor::from_array((mems_shape.clone(), std::mem::take(&mut mems))).map_err(ort_err)?,
                })
                .map_err(ort_err)?;
            let (logits_shape, logits) = outputs["logits"].try_extract_tensor::<f32>().map_err(ort_err)?;
            let vocab_size = *logits_shape.last().unwrap_or(&0) as usize;
            if vocab_size == 0 || logits.len() < vocab_size {
                return Err(TrError::Failed("the decoder returned no logits".into()));
            }
            let last = &logits[logits.len() - vocab_size..];
            let next = last.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map(|(i, _)| i as i64).unwrap_or(self.eos);
            let (shape, hidden) = outputs["decoder_hidden_states"].try_extract_tensor::<f32>().map_err(ort_err)?;
            mems_shape = shape.iter().map(|&d| d as usize).collect();
            mems = hidden.to_vec();
            if next == self.eos {
                break;
            }
            tokens.push(next);
        }
        Ok(self.vocab.decode(&tokens[prompt.len()..]))
    }
}

/// Transcribe speech regions of `samples`. `on_progress` gets the fraction
/// of the speech done.
pub fn transcribe_regions(
    model: &mut Canary,
    samples: &[i16],
    regions: &[(usize, usize)],
    language: &str,
    on_progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<Segment>, TrError> {
    let rate = TARGET_RATE as usize;
    let pieces = chunks(samples, regions, (MAX_CHUNK_SECONDS * rate as f64) as usize);
    let total: usize = pieces.iter().map(|p| p.1 - p.0).sum::<usize>().max(1);
    let mut done = 0;
    let mut segments = Vec::new();
    for &(start, end) in &pieces {
        if cancel.load(Ordering::Relaxed) {
            return Err(TrError::Cancelled);
        }
        let audio: Vec<f32> = samples[start..end].iter().map(|&x| x as f32 / 32768.0).collect();
        let text = model.transcribe(&audio, language, cancel)?;
        if !text.trim().is_empty() {
            segments.push(Segment { start: start as f64 / rate as f64, end: end as f64 / rate as f64, text: text.trim().into() });
        }
        done += end - start;
        on_progress(done as f32 / total as f32);
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_model_files() {
        let list = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let full = list(&[
            ".gitattributes",
            "README.md",
            "config.json",
            "decoder-model.int8.onnx",
            "decoder-model.onnx",
            "encoder-model.int8.onnx",
            "encoder-model.onnx",
            "encoder-model.onnx.data",
            "vocab.txt",
        ]);
        assert_eq!(
            choose_files(&full).unwrap(),
            ["encoder-model.int8.onnx", "decoder-model.int8.onnx", "vocab.txt", "config.json"]
        );
        let no_int8 = list(&["decoder-model.onnx", "encoder-model.onnx", "encoder-model.onnx.data", "vocab.txt"]);
        assert_eq!(
            choose_files(&no_int8).unwrap(),
            ["encoder-model.onnx", "encoder-model.onnx.data", "decoder-model.onnx", "vocab.txt"]
        );
        assert_eq!(choose_files(&list(&["encoder-model.onnx", "vocab.txt"])), None);
        assert_eq!(choose_files(&list(&["encoder-model.onnx", "decoder-model.onnx"])), None);
    }

    #[test]
    fn filterbank_matches_librosa() {
        let fb = mel_filterbank();
        assert_eq!(fb.len(), N_MELS);
        assert!(fb.iter().all(|band| band.len() == N_FFT / 2 + 1));
        // Values from librosa.filters.mel(sr=16000, n_fft=512, n_mels=128),
        // the bank NeMo's preprocessor uses.
        for (band, bin, expected) in [
            (0, 1, 0.028_377_54),
            (10, 8, 0.029_578_97),
            (64, 55, 0.018_818_26),
            (64, 56, 0.000_649_12),
            (127, 250, 0.005_223_18),
            (127, 255, 0.000_870_52),
        ] {
            assert!((fb[band][bin] - expected).abs() < 1e-6, "band {band} bin {bin}: {}", fb[band][bin]);
        }
        assert!(fb[0][10] == 0.0 && fb[127][0] == 0.0);
    }

    #[test]
    fn features_are_normalised_per_band() {
        let mut rng = crate::testutil::Rng::new(5);
        let audio: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.05).sin() * 0.3 + rng.normal() * 0.01).collect();
        let (f, frames) = features(&audio, &mel_filterbank());
        assert_eq!(frames, 16000 / HOP + 1);
        let valid = 16000 / HOP;
        for m in [0, 40, 127] {
            let row = &f[m * frames..(m + 1) * frames];
            let mean = row[..valid].iter().sum::<f32>() / valid as f32;
            let var = row[..valid].iter().map(|x| (x - mean).powi(2)).sum::<f32>() / (valid - 1) as f32;
            assert!(mean.abs() < 1e-3 && (var - 1.0).abs() < 1e-2, "band {m}: mean {mean}, var {var}");
            assert_eq!(row[valid], 0.0);
        }
    }

    #[test]
    fn features_match_nemo() {
        // Reference values from a NumPy implementation of NeMo's
        // preprocessor for the same signal.
        let audio: Vec<f32> = (0..20000)
            .map(|i| {
                let i = i as f64;
                (0.2 * (0.031 * i).sin() + 0.1 * (0.4 * i + 0.00003 * i * i).sin()) as f32
            })
            .collect();
        let (f, frames) = features(&audio, &mel_filterbank());
        assert_eq!(frames, 126);
        for (m, t, expected) in
            [(0, 0, 6.46368), (5, 17, -0.21976), (40, 60, -0.29069), (100, 3, -0.35775), (127, 124, 4.56748), (64, 125, 0.0)]
        {
            let got = f[m * frames + t];
            assert!((got - expected).abs() < 2e-3, "band {m} frame {t}: {got}, expected {expected}");
        }
    }

    #[test]
    fn long_speech_is_cut_in_a_pause() {
        let rate = TARGET_RATE as usize;
        let mut x: Vec<i16> = (0..rate * 70).map(|i| ((i as f32 * 0.07).sin() * 6000.0) as i16).collect();
        for s in &mut x[rate * 26..rate * 26 + rate / 2] {
            *s = 0; // a pause at 26 s
        }
        let pieces = chunks(&x, &[(0, x.len()), (rate * 80, rate * 85)], rate * 30);
        assert!(pieces[0].0 == 0 && (rate * 26..rate * 26 + rate / 2).contains(&pieces[0].1), "{pieces:?}");
        assert!(pieces.iter().all(|p| p.1 - p.0 <= rate * 30));
        assert_eq!(pieces[pieces.len() - 2].1, x.len());
        assert_eq!(*pieces.last().unwrap(), (rate * 80, rate * 85));
        for w in pieces.windows(2).take(pieces.len() - 2) {
            assert_eq!(w[0].1, w[1].0);
        }
    }

    /// Runs ONNX Runtime on a tiny model with Canary's inputs and outputs
    /// (testdata/fake-canary, see make.py there), which answers with a fixed
    /// sentence.
    #[test]
    fn decodes_with_a_model_of_the_same_shape() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join("fake-canary");
        let mut model = Canary::load(&folder).unwrap();
        assert_eq!((model.mem_layers, model.mem_width), (2, 4));
        let cancel = AtomicBool::new(false);
        let audio: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        assert_eq!(model.transcribe(&audio, "sv", &cancel).unwrap(), "Hej, allihop.");

        let rate = TARGET_RATE as usize;
        let samples: Vec<i16> = (0..rate * 50).map(|i| ((i as f32 * 0.07).sin() * 6000.0) as i16).collect();
        let mut fractions = Vec::new();
        let segments =
            transcribe_regions(&mut model, &samples, &[(rate * 2, rate * 4), (rate * 10, rate * 48)], "en", &mut |f| fractions.push(f), &cancel)
                .unwrap();
        assert_eq!(segments.len(), 3, "{segments:?}"); // the long region in two
        assert_eq!(segments[0].start, 2.0);
        assert_eq!(segments[1].start, 10.0);
        assert!(segments.iter().all(|s| s.text == "Hej, allihop."));
        assert_eq!(fractions.last(), Some(&1.0));

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(model.transcribe(&audio, "sv", &cancel), Err(TrError::Cancelled));
    }

    #[test]
    fn vocabulary_prompt_and_text() {
        let text = "<unk> 0\n<|endoftext|> 1\n\u{2581} 2\n<|startofcontext|> 3\n<|startoftranscript|> 4\n\
                    <|emo:undefined|> 5\n<|sv|> 6\n<|en|> 7\n<|pnc|> 8\n<|noitn|> 9\n<|notimestamp|> 10\n\
                    <|nodiarize|> 11\n\u{2581}Hej 12\n, 13\n\u{2581}allihop 14\n. 15\n\u{2581}å 16\n\u{2581}- 17\n";
        let v = Vocab::parse(text).unwrap();
        assert_eq!(v.prompt("sv").unwrap(), [2, 3, 4, 5, 6, 6, 8, 9, 10, 11]);
        assert_eq!(v.prompt("en").unwrap()[4..6], [7, 7]);
        assert!(v.prompt("xx").is_err());
        assert_eq!(v.decode(&[12, 13, 14, 15, 1]), "Hej, allihop.");
        assert_eq!(v.decode(&[16, 17, 12]), "å- Hej");
        assert_eq!(v.decode(&[]), "");
    }
}
