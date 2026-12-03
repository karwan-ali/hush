//! Meetings: record the cleaned microphone together with what the computer
//! plays, keep the recordings in a searchable library, and transcribe and
//! summarise them on request - all on this computer.
//!
//! Ported from the Python Meeting Summarizer, whose library folder and
//! database this reads and writes unchanged.

pub mod canary;
pub mod date;
pub mod jobs;
pub mod library;
pub mod summarizer;
pub mod transcriber;
pub mod wav;
#[cfg(windows)]
pub mod recorder;
#[cfg(windows)]
pub mod window;

use std::path::PathBuf;

use crate::config::Config;

/// The Python Meeting Summarizer's folder name, kept so its recordings show up.
const LEGACY_NAME: &str = "MeetingSummarizer";

/// Where recordings are kept.
pub fn data_dir(cfg: &Config) -> PathBuf {
    if let Some(dir) = cfg.meetings_dir.as_deref().filter(|d| !d.trim().is_empty()) {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    let documents = crate::win::documents_dir();
    #[cfg(not(windows))]
    let documents: Option<PathBuf> = None;
    documents
        .or_else(|| std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(|h| PathBuf::from(h).join("Documents")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(LEGACY_NAME)
}

/// Carry the Python Meeting Summarizer's settings over, once. Returns true
/// if anything changed.
pub fn import_legacy_settings(cfg: &mut Config) -> bool {
    if cfg.meetings_imported {
        return false;
    }
    cfg.meetings_imported = true;
    let Some(appdata) = std::env::var_os("APPDATA") else { return true };
    let path = PathBuf::from(appdata).join(LEGACY_NAME).join("config.json");
    let Ok(text) = std::fs::read_to_string(&path) else { return true };
    let Ok(old) = serde_json::from_str::<serde_json::Value>(&text) else { return true };
    apply_legacy(cfg, &old);
    crate::log_info!("Carried over the Meeting Summarizer settings from {}", path.display());
    true
}

fn apply_legacy(cfg: &mut Config, old: &serde_json::Value) {
    let text = |key: &str| old.get(key).and_then(|v| v.as_str()).map(str::to_string);
    if let Some(dir) = text("data_dir").filter(|d| !d.is_empty()) {
        cfg.meetings_dir = Some(dir);
    }
    if let Some(lang) = text("transcribe_language").filter(|l| transcriber::LANGUAGES.contains(&l.as_str())) {
        cfg.transcribe_language = lang;
    }
    if let Some(url) = text("ollama_url").filter(|u| !u.is_empty()) {
        cfg.ollama_url = url;
    }
    if let Some(model) = text("ollama_model").filter(|m| !m.is_empty()) {
        cfg.ollama_model = Some(model);
    }
    if let Some(think) = text("ollama_think") {
        cfg.ollama_think = summarizer::Think::from_id(&think).id().into();
    }
    if let Some(ctx) = old.get("ollama_context").and_then(|v| v.as_u64()) {
        if summarizer::CONTEXT_CHOICES.contains(&(ctx as u32)) {
            cfg.ollama_context = ctx as u32;
        }
    }
    if let Some(dev) = old.get("output_device") {
        if dev.is_null() {
            cfg.meetings_speaker = None;
        } else if let Some(name) = dev.as_str() {
            cfg.meetings_speaker = Some(name.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_carry_over() {
        let mut cfg = Config::default();
        let old = serde_json::json!({
            "data_dir": "D:\\Möten",
            "transcribe_language": "en",
            "ollama_model": "gemma3:12b",
            "ollama_think": "on",
            "ollama_context": 16384,
            "output_device": "",
            "input_device": "ignored"
        });
        apply_legacy(&mut cfg, &old);
        assert_eq!(cfg.meetings_dir.as_deref(), Some("D:\\Möten"));
        assert_eq!(data_dir(&cfg), PathBuf::from("D:\\Möten"));
        assert_eq!(cfg.transcribe_language, "en");
        assert_eq!(cfg.ollama_model.as_deref(), Some("gemma3:12b"));
        assert_eq!((cfg.ollama_think.as_str(), cfg.ollama_context), ("on", 16384));
        assert_eq!(cfg.meetings_speaker.as_deref(), Some(""));
        assert_eq!(cfg.ollama_url, "http://127.0.0.1:11434");
        apply_legacy(&mut cfg, &serde_json::json!({ "ollama_context": 1234, "transcribe_language": "de" }));
        assert_eq!((cfg.ollama_context, cfg.transcribe_language.as_str()), (16384, "en"));
        let fresh = Config::default();
        assert!(data_dir(&fresh).ends_with("MeetingSummarizer"));
    }
}
