//! Audio plumbing that does not touch a device: resampling, mixing and WAV
//! files.
//!
//! Recordings are stored as 16 kHz, 16-bit mono WAV. That is exactly what
//! Whisper works at, so nothing is thrown away that the transcription could
//! use, and an hour of meeting is about 115 MB instead of the 1 GB a 48 kHz
//! stereo file would take.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const TARGET_RATE: u32 = 16000;
const HEADER_BYTES: u64 = 44;

// ------------------------------------------------------------------ resampling

/// Streaming low-pass + linear interpolation from any rate to another.
///
/// The low-pass (a Blackman-windowed sinc) runs first at the source rate, so
/// content above the new Nyquist frequency is removed rather than folded back
/// into the speech band. Linear interpolation is then enough, because what is
/// left is smooth at the source sample spacing.
pub struct Resampler {
    step: f64,
    fir: Vec<f64>,
    history: Vec<f64>,
    filtered: Vec<f64>,
    last: f64,
    pos: f64,
}

impl Resampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        const TAPS: usize = 95;
        let (src, dst) = (src_rate.max(1) as f64, dst_rate.max(1) as f64);
        let mut fir = Vec::new();
        if dst < src {
            let cutoff = 0.45 * dst / src; // cycles per source sample
            let m = (TAPS - 1) as f64;
            for i in 0..TAPS {
                let n = i as f64 - m / 2.0;
                let x = 2.0 * cutoff * n;
                let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / m).cos()
                    + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / m).cos();
                fir.push(2.0 * cutoff * sinc * w);
            }
            let sum: f64 = fir.iter().sum();
            fir.iter_mut().for_each(|h| *h /= sum);
        }
        Resampler {
            step: src / dst,
            history: vec![0.0; fir.len().saturating_sub(1)],
            fir,
            filtered: Vec::new(),
            last: 0.0,
            pos: 0.0,
        }
    }

    pub fn passthrough(&self) -> bool {
        (self.step - 1.0).abs() < 1e-9
    }

    /// Resample `input`, appending the result to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.passthrough() {
            out.extend_from_slice(input);
            return;
        }
        if input.is_empty() {
            return;
        }
        // buf = [last] ++ filtered(input)
        self.filtered.clear();
        self.filtered.push(self.last);
        if self.fir.is_empty() {
            self.filtered.extend(input.iter().map(|&s| s as f64));
        } else {
            let taps = self.fir.len();
            self.history.extend(input.iter().map(|&s| s as f64));
            for i in 0..input.len() {
                let window = &self.history[i..i + taps];
                // The filter is symmetric, so correlation equals convolution.
                self.filtered.push(window.iter().zip(&self.fir).map(|(x, h)| x * h).sum());
            }
            let keep = self.history.len() - (taps - 1);
            self.history.drain(..keep);
        }
        let buf = &self.filtered;
        let last = (buf.len() - 1) as f64;
        let mut count = 0usize;
        if self.pos <= last {
            count = ((last - self.pos) / self.step).floor() as usize + 1;
        }
        for j in 0..count {
            let t = self.pos + self.step * j as f64;
            let i = t.floor() as usize;
            let frac = t - i as f64;
            let a = buf[i];
            let b = if i + 1 < buf.len() { buf[i + 1] } else { a };
            out.push((a + (b - a) * frac) as f32);
        }
        self.pos = self.pos + self.step * count as f64 - last;
        self.last = buf[buf.len() - 1];
    }
}

// ----------------------------------------------------------------------- files

fn header(data_bytes: u32, rate: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    let mut put = |at: usize, bytes: &[u8]| h[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"RIFF");
    put(4, &(36 + data_bytes).to_le_bytes());
    put(8, b"WAVEfmt ");
    put(16, &16u32.to_le_bytes());
    put(20, &1u16.to_le_bytes()); // PCM
    put(22, &1u16.to_le_bytes()); // mono
    put(24, &rate.to_le_bytes());
    put(28, &(rate * 2).to_le_bytes());
    put(32, &2u16.to_le_bytes());
    put(34, &16u16.to_le_bytes());
    put(36, b"data");
    put(40, &data_bytes.to_le_bytes());
    h
}

fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// 16 kHz mono WAV written block by block.
///
/// The size fields in the header are rewritten every few seconds (see
/// `sync`), so a crash or power cut loses at most that much audio - and
/// `repair` fixes up whatever the last sync missed.
pub struct WavWriter {
    pub path: PathBuf,
    file: File,
    pub frames: u64,
    buf: Vec<u8>,
}

impl WavWriter {
    pub fn create(path: &Path) -> std::io::Result<WavWriter> {
        let mut file = File::create(path)?;
        file.write_all(&header(0, TARGET_RATE))?;
        Ok(WavWriter { path: path.to_path_buf(), file, frames: 0, buf: Vec::new() })
    }

    pub fn duration(&self) -> f64 {
        self.frames as f64 / TARGET_RATE as f64
    }

    pub fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        self.buf.clear();
        self.buf.extend(samples.iter().flat_map(|&s| to_i16(s).to_le_bytes()));
        self.file.write_all(&self.buf)?;
        self.frames += samples.len() as u64;
        Ok(())
    }

    pub fn sync(&mut self) -> std::io::Result<()> {
        let bytes = (self.frames * 2).min(u32::MAX as u64 - 36) as u32;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&header(bytes, TARGET_RATE))?;
        self.file.seek(SeekFrom::End(0))?;
        self.file.sync_data()
    }

    pub fn close(mut self) -> std::io::Result<f64> {
        self.sync()?;
        Ok(self.duration())
    }
}

/// Make a WAV we wrote readable after a crash. Returns its duration.
///
/// Only for our own files: it assumes the 44-byte header `WavWriter` writes,
/// with 16-bit mono data straight after it.
pub fn repair(path: &Path) -> std::io::Result<f64> {
    let size = std::fs::metadata(path)?.len();
    let data = (size.saturating_sub(HEADER_BYTES) / 2 * 2).min(u32::MAX as u64 - 36);
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.write_all(&header(data as u32, TARGET_RATE))?;
    file.set_len(HEADER_BYTES + data)?;
    Ok(data as f64 / 2.0 / TARGET_RATE as f64)
}

/// A 16-bit PCM WAV as 16 kHz mono samples (still as i16, which takes half
/// the memory of floats for long meetings).
pub fn read_wav(path: &Path) -> Result<Vec<i16>, String> {
    let mut bytes = Vec::new();
    File::open(path).and_then(|mut f| f.read_to_end(&mut bytes)).map_err(|e| e.to_string())?;
    decode_wav(&bytes)
}

pub fn decode_wav(bytes: &[u8]) -> Result<Vec<i16>, String> {
    let bad = || "not a 16-bit PCM WAV file".to_string();
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad());
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let (mut pos, mut format) = (12usize, None);
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(pos + 4) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            format = Some((u16_at(body), u16_at(body + 2) as usize, u32_at(body + 4), u16_at(body + 14)));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = format.ok_or_else(bad)?;
            if !(tag == 1 || tag == 0xFFFE) || bits != 16 || channels == 0 {
                return Err(bad());
            }
            // A header a crash left at zero: take everything that is there.
            let end = if size == 0 { bytes.len() } else { (body + size).min(bytes.len()) };
            let data = &bytes[body..end];
            let frames = data.len() / 2 / channels;
            let mut mono = Vec::with_capacity(frames);
            for f in 0..frames {
                let mut sum = 0i32;
                for c in 0..channels {
                    let i = (f * channels + c) * 2;
                    sum += i16::from_le_bytes([data[i], data[i + 1]]) as i32;
                }
                mono.push((sum / channels as i32) as i16);
            }
            if rate == TARGET_RATE {
                return Ok(mono);
            }
            let floats: Vec<f32> = mono.iter().map(|&s| s as f32 / 32768.0).collect();
            let mut out = Vec::with_capacity((frames as u64 * TARGET_RATE as u64 / rate.max(1) as u64) as usize + 1);
            Resampler::new(rate, TARGET_RATE).process(&floats, &mut out);
            return Ok(out.into_iter().map(to_i16).collect());
        }
        pos = body + size + (size & 1);
    }
    Err(bad())
}

// ---------------------------------------------------------------------- mixing

/// Mixes the microphone and the computer's own sound into one track.
///
/// The two come from different devices with their own clocks, and the
/// computer's sound (WASAPI loopback) is not even continuous: Windows sends
/// nothing at all while nothing plays. So one source is the master clock -
/// the microphone, or wall-clock time when recording without one - and every
/// block of computer sound is placed where it belongs on that timeline:
/// straight after the previous block while the two keep pace, or at "now"
/// after a silence or once the clocks have drifted more than `tolerance`
/// apart. Whatever the computer did not deliver is silence.
///
/// Output is held back by `latency` so a block that arrives a little late
/// still lands in the right place. All positions are in samples.
pub struct Mixer {
    latency: u64,
    tolerance: i64,
    /// Length of the master timeline so far.
    pub clock: u64,
    /// Samples already handed out.
    pub written: u64,
    master: Vec<f32>, // from `written` onwards
    second: Vec<f32>, // likewise
    second_pos: Option<i64>,
    pub resyncs: u32,
}

impl Mixer {
    pub fn new(rate: u32, latency_s: f64, tolerance_s: f64) -> Mixer {
        Mixer {
            latency: (latency_s * rate as f64) as u64,
            tolerance: (tolerance_s * rate as f64) as i64,
            clock: 0,
            written: 0,
            master: Vec::new(),
            second: Vec::new(),
            second_pos: None,
            resyncs: 0,
        }
    }

    pub fn add_master(&mut self, samples: &[f32]) {
        self.master.extend_from_slice(samples);
        self.clock += samples.len() as u64;
    }

    /// Move the master clock on by silence (recording without a microphone).
    pub fn advance_to(&mut self, clock: u64) {
        if clock > self.clock {
            let n = (clock - self.clock) as usize;
            self.master.resize(self.master.len() + n, 0.0);
            self.clock = clock;
        }
    }

    pub fn add_second(&mut self, samples: &[f32]) {
        let n = samples.len() as i64;
        if n == 0 {
            return;
        }
        let expected = self.clock as i64 - n; // a block that just arrived ends "now"
        let mut pos = match self.second_pos {
            Some(p) if (p - expected).abs() <= self.tolerance => p,
            Some(_) => {
                self.resyncs += 1;
                expected
            }
            None => expected,
        };
        self.second_pos = Some(pos + n);
        let mut samples = samples;
        let written = self.written as i64;
        if pos < written {
            // Too late for the part already handed out.
            let skip = ((written - pos) as usize).min(samples.len());
            samples = &samples[skip..];
            pos = written;
        }
        let start = (pos - written) as usize;
        let end = start + samples.len();
        if self.second.len() < end {
            self.second.resize(end, 0.0);
        }
        self.second[start..end].copy_from_slice(samples);
    }

    /// Hand everything that is old enough (or everything, when `final_`) to
    /// `out`, mixed.
    pub fn flush(&mut self, final_: bool, out: &mut Vec<f32>) -> usize {
        let upto = if final_ { self.clock } else { self.clock.saturating_sub(self.latency) };
        if upto <= self.written {
            return 0;
        }
        let n = (upto - self.written) as usize;
        let start = out.len();
        out.extend_from_slice(&self.master[..n]);
        for (o, s) in out[start..].iter_mut().zip(&self.second) {
            *o += *s;
        }
        self.master.drain(..n);
        let m = n.min(self.second.len());
        self.second.drain(..m);
        self.written += n as u64;
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, rate: u32, seconds: f32) -> Vec<f32> {
        (0..(rate as f32 * seconds) as usize)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn resampler_keeps_speech_and_removes_aliases() {
        // Fed in uneven blocks, as a device would.
        let run = |freq: f32| {
            let input = tone(freq, 48000, 1.0);
            let mut r = Resampler::new(48000, TARGET_RATE);
            let mut out = Vec::new();
            for chunk in input.chunks(441) {
                r.process(chunk, &mut out);
            }
            out
        };
        let speech = run(1000.0);
        assert!((speech.len() as i32 - 16000).abs() <= 2, "{}", speech.len());
        assert!((rms(&speech[1000..]) - 0.3535).abs() < 0.01);
        // 12 kHz would fold back to 4 kHz without the low-pass.
        assert!(rms(&run(12000.0)[1000..]) < 0.005);
    }

    #[test]
    fn writes_repairs_and_reads_back() {
        let dir = crate::testutil::temp_dir("wav");
        let path = dir.join("a.wav");
        let mut w = WavWriter::create(&path).unwrap();
        let samples = tone(440.0, TARGET_RATE, 0.5);
        w.write(&samples).unwrap();
        w.sync().unwrap();
        w.write(&samples).unwrap(); // after the last sync, as if the app crashed here
        drop(w);
        let duration = repair(&path).unwrap();
        assert!((duration - 1.0).abs() < 1e-9);
        let back = read_wav(&path).unwrap();
        assert_eq!(back.len(), 16000);
        assert!((back[100] as f32 / 32767.0 - samples[100]).abs() < 1e-3);

        let mut w = WavWriter::create(&path).unwrap();
        w.write(&samples).unwrap();
        assert!((w.close().unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(read_wav(&path).unwrap().len(), 8000);
        assert!(decode_wav(b"RIFF\0\0\0\0WAVEjunk").is_err());
    }

    #[test]
    fn mixer_lines_up_the_computer_sound() {
        let mut m = Mixer::new(1000, 0.1, 0.05);
        let mut out = Vec::new();
        m.add_master(&[0.0; 500]);
        m.add_second(&[1.0; 200]); // arrived now: belongs at 300..500
        m.add_master(&[0.0; 100]);
        m.add_second(&[1.0; 100]); // straight after the previous block: 500..600
        m.flush(true, &mut out);
        assert_eq!(out.len(), 600);
        assert_eq!(out[299], 0.0);
        assert!(out[300..600].iter().all(|&s| s == 1.0));
        assert_eq!(m.resyncs, 0);

        // A long silence from the computer, then sound again: placed at "now".
        m.add_master(&[0.0; 1000]);
        m.add_second(&[0.5; 100]);
        out.clear();
        m.flush(false, &mut out);
        assert_eq!(out.len(), 900); // held back by the latency
        m.flush(true, &mut out);
        assert_eq!(out.len(), 1000);
        assert!(out[900..].iter().all(|&s| s == 0.5));
        assert_eq!(m.resyncs, 1);

        // Without a microphone the wall clock drives the timeline.
        let mut m = Mixer::new(1000, 0.0, 0.05);
        m.advance_to(300);
        m.add_second(&[1.0; 100]);
        out.clear();
        m.flush(true, &mut out);
        assert_eq!(out.len(), 300);
        assert!(out[200..].iter().all(|&s| s == 1.0));
    }
}
