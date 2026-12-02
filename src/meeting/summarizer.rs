//! Meeting summaries from a local language model served by Ollama.
//!
//! Ollama (https://ollama.com) runs open models on the same computer and
//! answers on http://127.0.0.1:11434, so the transcript never leaves the
//! machine.
//!
//! A long meeting does not fit in a small model's context window, so the
//! transcript is cut into parts on line boundaries. Each part is condensed
//! into notes first, and the notes are then turned into one summary.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

/// The context window asked of Ollama (num_ctx).
pub const CONTEXT_DEFAULT: u32 = 8192;
pub const CONTEXT_CHOICES: [u32; 4] = [4096, 8192, 16384, 32768];
/// Room kept free in the window for the instructions and the answer.
const RESERVED_TOKENS: u32 = 2500;
/// Swedish and English run at roughly 3-4 characters per token; 2.1 keeps a
/// margin for names, numbers and misheard words, which tokenise badly.
const CHARS_PER_TOKEN: f32 = 2.1;
/// Seconds without a byte from Ollama before giving up.
const READ_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Think {
    Off,
    On,
    Default,
}

impl Think {
    pub const ALL: [Think; 3] = [Think::Off, Think::On, Think::Default];
    pub fn id(self) -> &'static str {
        match self {
            Think::Off => "off",
            Think::On => "on",
            Think::Default => "default",
        }
    }
    pub fn from_id(id: &str) -> Think {
        Think::ALL.into_iter().find(|t| t.id() == id).unwrap_or(Think::Off)
    }
    fn field(self) -> Option<bool> {
        match self {
            Think::Off => Some(false),
            Think::On => Some(true),
            Think::Default => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SumError {
    NoModel,
    EmptyTranscript,
    EmptyAnswer,
    Unreachable(String),
    ModelMissing(String),
    Failed(String),
    Cancelled,
    /// Ollama refused the "think" field: the model has no such switch.
    ThinkingUnsupported(String),
}

struct Prompts {
    system: &'static str,
    notes: &'static str,
    final_: &'static str,
    source_transcript: &'static str,
    source_notes: &'static str,
}

const SV: Prompts = Prompts {
    system: "Du är en noggrann assistent som skriver mötesanteckningar på svenska. \
        Du utgår bara från transkriberingen du får och hittar aldrig på namn, \
        siffror, beslut eller åtaganden. Transkriberingen är maskingjord och kan \
        innehålla felhörda ord; tolka dem utifrån sammanhanget. Talarna är inte \
        namngivna i texten.",
    notes: "Här är del {part} av {parts} av en transkribering av ett möte.\n\n\
        Skriv korta stödanteckningar om den här delen: vad som diskuterades, \
        beslut, åtgärder (med ansvarig och deadline om det nämns) och öppna \
        frågor. Skriv bara punktlistor.\n\n---\n{text}\n---",
    final_: "Skriv en sammanfattning av mötet utifrån {source}. Använd exakt de här \
        rubrikerna i Markdown och skriv \"Inga\" under en rubrik som saknar innehåll:\n\n\
        ## Sammanfattning\n(2-5 meningar om vad mötet handlade om och utfallet)\n\n\
        ## Viktiga punkter\n\n## Beslut\n\n\
        ## Åtgärder\n(en punkt per åtgärd: vad, vem och när om det nämns)\n\n\
        ## Öppna frågor\n\n---\n{text}\n---",
    source_transcript: "transkriberingen nedan",
    source_notes: "anteckningarna nedan, som täcker hela mötet i ordning",
};

const EN: Prompts = Prompts {
    system: "You are a careful assistant who writes meeting notes in English. You \
        work only from the transcript you are given and never invent names, \
        figures, decisions or commitments. The transcript is machine-made and \
        may contain misheard words; interpret them from context. Speakers are \
        not named in the text.",
    notes: "This is part {part} of {parts} of a meeting transcript.\n\n\
        Write short working notes on this part: what was discussed, decisions, \
        action items (with owner and deadline if mentioned) and open questions. \
        Write bullet points only.\n\n---\n{text}\n---",
    final_: "Write a summary of the meeting based on {source}. Use exactly these \
        Markdown headings, and write \"None\" under any heading with nothing to \
        report:\n\n\
        ## Summary\n(2-5 sentences on what the meeting was about and its outcome)\n\n\
        ## Key points\n\n## Decisions\n\n\
        ## Action items\n(one bullet each: what, who and when if mentioned)\n\n\
        ## Open questions\n\n---\n{text}\n---",
    source_transcript: "the transcript below",
    source_notes: "the notes below, which cover the whole meeting in order",
};

fn prompts(language: &str) -> &'static Prompts {
    if language == "en" {
        &EN
    } else {
        &SV
    }
}

/// The transcript without its "[hh:mm:ss] " timestamps, which only cost tokens.
pub fn plain_text(transcript: &str) -> String {
    transcript
        .lines()
        .map(|line| {
            let b = line.as_bytes();
            let stamped = b.len() >= 10
                && b[0] == b'['
                && b[9] == b']'
                && b[3] == b':'
                && b[6] == b':'
                && [1, 2, 4, 5, 7, 8].iter().all(|&i| b[i].is_ascii_digit());
            if stamped {
                line[10..].trim_start()
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// How much transcript fits in one request with this context window.
pub fn chunk_chars(context: u32) -> usize {
    (((context.saturating_sub(RESERVED_TOKENS)) as f32 * CHARS_PER_TOKEN) as usize).max(2000)
}

/// Cut text into parts of at most `limit` characters, on line breaks when
/// possible.
pub fn split(text: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut size = 0;
    let flush = |current: &mut Vec<String>, size: &mut usize, parts: &mut Vec<String>| {
        if !current.is_empty() {
            parts.push(current.join("\n"));
            current.clear();
            *size = 0;
        }
    };
    for line in text.lines() {
        let mut line: Vec<char> = line.chars().collect();
        while line.len() > limit {
            // A single enormous line: cut it hard.
            flush(&mut current, &mut size, &mut parts);
            parts.push(line[..limit].iter().collect());
            line.drain(..limit);
        }
        if size + line.len() + 1 > limit && !current.is_empty() {
            flush(&mut current, &mut size, &mut parts);
        }
        size += line.len() + 1;
        current.push(line.into_iter().collect());
    }
    if current.iter().any(|l| !l.trim().is_empty()) {
        parts.push(current.join("\n"));
    }
    parts
}

/// Drop the <think> section reasoning models put before their answer.
pub fn clean_answer(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        match rest[start..].find("</think>") {
            Some(end) => rest = rest[start + end + "</think>".len()..].trim_start(),
            None => {
                rest = ""; // still thinking, nothing more to show yet
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// One streamed answer from a model.
pub trait Chat {
    #[allow(clippy::too_many_arguments)]
    fn chat(
        &self,
        model: &str,
        system: &str,
        prompt: &str,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
        think: Think,
        context: u32,
    ) -> Result<String, SumError>;
}

pub struct Ollama {
    url: String,
    agent: ureq::Agent,
}

impl Ollama {
    pub fn new(url: &str) -> Ollama {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Ollama is local: a system proxy must not get in between.
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(READ_TIMEOUT))
            .timeout_recv_body(None)
            .timeout_per_read(Some(READ_TIMEOUT))
            .build();
        Ollama { url: url.trim().trim_end_matches('/').to_string(), agent: config.into() }
    }

    fn check(&self, mut resp: ureq::http::Response<ureq::Body>) -> Result<ureq::http::Response<ureq::Body>, SumError> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {} {}", resp.status().as_u16(), body.trim()));
        if about_thinking(&detail) {
            return Err(SumError::ThinkingUnsupported(detail));
        }
        if resp.status().as_u16() == 404 && detail.to_lowercase().contains("model") {
            return Err(SumError::ModelMissing(detail));
        }
        Err(SumError::Failed(detail))
    }

    /// Names of the models installed in Ollama, sorted.
    pub fn models(&self) -> Result<Vec<String>, SumError> {
        let resp = self
            .agent
            .get(&format!("{}/api/tags", self.url))
            .config()
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .call()
            .map_err(|e| SumError::Unreachable(e.to_string()))?;
        let mut resp = self.check(resp)?;
        let body: Value = resp.body_mut().read_json().map_err(|e| SumError::Failed(e.to_string()))?;
        let mut names: Vec<String> = body["models"]
            .as_array()
            .map(|a| a.iter().filter_map(|m| m["name"].as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        names.retain(|n| !n.is_empty());
        names.sort();
        Ok(names)
    }

    #[allow(clippy::too_many_arguments)]
    fn chat_once(
        &self,
        model: &str,
        system: &str,
        prompt: &str,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
        think: Option<bool>,
        context: u32,
    ) -> Result<String, SumError> {
        let mut payload = json!({
            "model": model,
            "stream": true,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": prompt},
            ],
            "options": {"temperature": 0.2, "num_ctx": context},
        });
        if let Some(t) = think {
            payload["think"] = json!(t);
        }
        let resp = self
            .agent
            .post(&format!("{}/api/chat", self.url))
            .send_json(&payload)
            .map_err(|e| SumError::Unreachable(e.to_string()))?;
        let resp = self.check(resp)?;
        let reader = BufReader::new(resp.into_body().into_reader());
        let mut answer = String::new();
        for line in reader.lines() {
            if cancel.load(Ordering::Relaxed) {
                return Err(SumError::Cancelled);
            }
            let line = line.map_err(|e| SumError::Unreachable(e.to_string()))?;
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
            if let Some(error) = msg.get("error").and_then(Value::as_str) {
                if answer.is_empty() && about_thinking(error) {
                    return Err(SumError::ThinkingUnsupported(error.into()));
                }
                return Err(SumError::Failed(error.into()));
            }
            if let Some(piece) = msg["message"]["content"].as_str() {
                if !piece.is_empty() {
                    answer.push_str(piece);
                    on_text(&clean_answer(&answer));
                }
            }
            if msg["done"].as_bool() == Some(true) {
                break;
            }
        }
        Ok(clean_answer(&answer))
    }
}

impl Chat for Ollama {
    /// A model that has no thinking switch is asked again without it.
    fn chat(
        &self,
        model: &str,
        system: &str,
        prompt: &str,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
        think: Think,
        context: u32,
    ) -> Result<String, SumError> {
        match self.chat_once(model, system, prompt, on_text, cancel, think.field(), context) {
            Err(SumError::ThinkingUnsupported(detail)) => {
                if think == Think::Default {
                    return Err(SumError::Failed(detail));
                }
                crate::log_info!("{model} has no thinking switch, asking without it");
                self.chat_once(model, system, prompt, on_text, cancel, None, context)
            }
            other => other,
        }
    }
}

fn about_thinking(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("think") && (m.contains("support") || m.contains("unknown"))
}

/// Summarise a transcript into Markdown.
///
/// `on_progress(fraction)` follows the parts; `on_text` streams the final
/// summary as it is written.
#[allow(clippy::too_many_arguments)]
pub fn summarize(
    client: &dyn Chat,
    model: &str,
    transcript: &str,
    language: &str,
    on_progress: &mut dyn FnMut(f32),
    on_text: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
    think: Think,
    context: u32,
) -> Result<String, SumError> {
    if model.is_empty() {
        return Err(SumError::NoModel);
    }
    let p = prompts(language);
    let text = plain_text(transcript);
    if text.is_empty() {
        return Err(SumError::EmptyTranscript);
    }
    let parts = split(&text, chunk_chars(context));
    let steps = if parts.len() > 1 { parts.len() + 1 } else { 1 };
    on_progress(0.0);

    let (source, material) = if parts.len() <= 1 {
        (p.source_transcript, text)
    } else {
        let mut notes = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(SumError::Cancelled);
            }
            let prompt = p
                .notes
                .replace("{part}", &(i + 1).to_string())
                .replace("{parts}", &parts.len().to_string())
                .replace("{text}", part);
            notes.push(client.chat(model, p.system, &prompt, &mut |_| {}, cancel, think, context)?);
            on_progress((i + 1) as f32 / steps as f32);
            crate::log_info!("Summarised part {} of {}", i + 1, parts.len());
        }
        (p.source_notes, notes.join("\n\n"))
    };
    let prompt = p.final_.replace("{source}", source).replace("{text}", &material);
    let summary = client.chat(model, p.system, &prompt, on_text, cancel, think, context)?;
    if summary.is_empty() {
        return Err(SumError::EmptyAnswer);
    }
    on_progress(1.0);
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn text_helpers() {
        assert_eq!(plain_text("[00:00:01] Hej\n[01:02:03]   där\nutan stämpel"), "Hej\ndär\nutan stämpel");
        assert_eq!(clean_answer("<think>hmm</think>\n\n## Svar"), "## Svar");
        assert_eq!(clean_answer("<think>still going"), "");
        assert_eq!(clean_answer("svar"), "svar");
        assert_eq!(chunk_chars(8192), 11953);
        assert_eq!(chunk_chars(1000), 2000);

        let text = "aaaa\nbbbb\ncccc";
        assert_eq!(split(text, 10), ["aaaa\nbbbb", "cccc"]);
        assert_eq!(split("x".repeat(25).as_str(), 10), ["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
        assert_eq!(split("åäö åäö", 100), ["åäö åäö"]);
        assert!(split("\n\n", 10).is_empty());
    }

    struct Fake {
        prompts: RefCell<Vec<String>>,
        think: RefCell<Vec<Think>>,
    }

    impl Chat for Fake {
        fn chat(
            &self,
            _model: &str,
            _system: &str,
            prompt: &str,
            on_text: &mut dyn FnMut(&str),
            _cancel: &AtomicBool,
            think: Think,
            _context: u32,
        ) -> Result<String, SumError> {
            self.prompts.borrow_mut().push(prompt.to_string());
            self.think.borrow_mut().push(think);
            on_text("## Sam");
            Ok(format!("svar {}", self.prompts.borrow().len()))
        }
    }

    #[test]
    fn short_and_long_meetings() {
        let fake = Fake { prompts: RefCell::new(Vec::new()), think: RefCell::new(Vec::new()) };
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let mut streamed = String::new();
        let out = summarize(&fake, "m", "[00:00:01] Kort möte", "sv", &mut |p| progress.push(p), &mut |t| streamed = t.into(), &cancel, Think::Off, 8192)
            .unwrap();
        assert_eq!(out, "svar 1");
        assert_eq!(streamed, "## Sam");
        assert!(fake.prompts.borrow()[0].contains("transkriberingen nedan") && fake.prompts.borrow()[0].contains("Kort möte"));
        assert_eq!(progress, [0.0, 1.0]);

        let long: String = (0..2000).map(|i| format!("[00:00:{:02}] mening nummer {i}\n", i % 60)).collect();
        fake.prompts.borrow_mut().clear();
        fake.think.borrow_mut().clear();
        progress.clear();
        summarize(&fake, "m", &long, "en", &mut |p| progress.push(p), &mut |_| {}, &cancel, Think::On, 4096).unwrap();
        let prompts = fake.prompts.borrow();
        assert!(prompts.len() > 2);
        assert!(prompts[0].starts_with("This is part 1 of"));
        assert!(prompts.last().unwrap().contains("the notes below") && prompts.last().unwrap().contains("svar 1"));
        assert_eq!(*progress.last().unwrap(), 1.0);
        assert!(fake.think.borrow().iter().all(|&t| t == Think::On));

        assert_eq!(summarize(&fake, "", "x", "sv", &mut |_| {}, &mut |_| {}, &cancel, Think::Off, 8192), Err(SumError::NoModel));
        assert_eq!(
            summarize(&fake, "m", "[00:00:01] ", "sv", &mut |_| {}, &mut |_| {}, &cancel, Think::Off, 8192),
            Err(SumError::EmptyTranscript)
        );
    }

    #[test]
    fn unreachable_ollama_is_reported() {
        let o = Ollama::new("http://127.0.0.1:9/");
        assert_eq!(o.url, "http://127.0.0.1:9");
        assert!(matches!(o.models(), Err(SumError::Unreachable(_))));
    }
}
