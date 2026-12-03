//! The Meetings window: record a meeting, browse the library, and transcribe
//! and summarise recordings. Plain Win32 controls, like the settings window.
//!
//! Like the settings window it exists only while it is open. Recording and
//! background jobs live in the App, so closing the window stops neither.

use std::cell::Cell;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, SYSTEMTIME, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::date::{format_duration, Date, DateTime};
use super::jobs::{JobError, Kind, Refusal, Snapshot, State, Step};
use super::library::{Filter, Library, Recording, SortKey};
use super::recorder::{self, MicSource, RecError};
use super::summarizer::{self, Ollama, SumError, Think};
use super::transcriber::{self, Engine, TrError};
use crate::app::{trim_working_set, with_app, App};
use crate::config::APP_TITLE;
use crate::devices::{self, Kind as DevKind};
use crate::i18n::{self, t, tf, S};
use crate::settings::{self, set_check, set_meter, set_text, COL_ERR, COL_MUTED};
use crate::win::{self, wide, MessageKind};

const CLASS: &str = "HushMeetings";
pub const WM_MODELS: u32 = WM_APP + 20;

const TIMER_TICK: usize = 1;
const TIMER_SEARCH: usize = 2;

// Control ids.
const ID_MUTED: i32 = 900; // grey text
const ID_STATUS: i32 = 901; // job status, red on failure
const ID_MIC_CHECK: i32 = 2001;
const ID_SPEAKER: i32 = 2002;
const ID_RESCAN: i32 = 2003;
const ID_REC_NAME: i32 = 2004;
const ID_REC_BUTTON: i32 = 2005;
const ID_MIC: i32 = 2006;
const ID_SEARCH: i32 = 2101;
const ID_FROM: i32 = 2102;
const ID_TO: i32 = 2103;
const ID_TODAY: i32 = 2104;
const ID_WEEK: i32 = 2105;
const ID_MONTH: i32 = 2106;
const ID_ALL: i32 = 2107;
const ID_LIST: i32 = 2108;
const ID_NAME: i32 = 2201;
const ID_SAVE_NAME: i32 = 2202;
const ID_PLAY: i32 = 2203;
const ID_FOLDER: i32 = 2204;
const ID_EXPORT: i32 = 2205;
const ID_DELETE: i32 = 2206;
const ID_TABS: i32 = 2207;
const ID_TR_START: i32 = 2302;
const ID_TR_MODEL: i32 = 2303;
const ID_SUM_MODEL: i32 = 2401;
const ID_SUM_REFRESH: i32 = 2402;
const ID_SUM_LANG: i32 = 2403;
const ID_SUM_START: i32 = 2404;
const ID_CANCEL: i32 = 2503;
const ID_TEXT: i32 = 2504;
const ID_COPY: i32 = 2505;
const ID_SAVE_AS: i32 = 2506;

// The layout, in pixels at 100 % scaling.
const GROUP_H: i32 = 152;
const MIN_LIBRARY_W: i32 = 380;
const MIN_DETAILS_W: i32 = 470;
const MIN_CLIENT_W: i32 = 3 * 12 + MIN_LIBRARY_W + MIN_DETAILS_W;
const MIN_CLIENT_H: i32 = 600;

const SS_LEFT: u32 = 0x0;
const SS_NOTIFY: u32 = 0x100;
const SS_ENDELLIPSIS: u32 = 0x4000;
const PBS_MARQUEE_STYLE: u32 = 0x08;

const COLUMNS: [(S, i32, SortKey); 5] = [
    (S::ColName, 0, SortKey::Label), // width 0: takes what is left
    (S::ColDate, 122, SortKey::Created),
    (S::ColLength, 62, SortKey::Duration),
    (S::ColText, 42, SortKey::Transcribed),
    (S::ColSum, 46, SortKey::Summarized),
];

/// The speech model choices: the engine, and the language Whisper is told.
/// Canary is one model for every language and keeps the language last used.
const SPEECH_MODELS: [(S, Engine, Option<&str>); 3] = [
    (S::ModelWhisperSv, Engine::Whisper, Some("sv")),
    (S::ModelWhisperEn, Engine::Whisper, Some("en")),
    (S::ModelCanary, Engine::Canary, None),
];

/// The frames the window paints itself, in pixels: the recording group and
/// the tab body. Real group boxes and tab bodies do not erase what is inside
/// them, so with WS_CLIPCHILDREN a resize left old pixels behind there.
#[derive(Clone, Copy)]
struct Frames {
    group: RECT,
    panel: RECT,
    font: HFONT,
}

const NO_RECT: RECT = RECT { left: 0, top: 0, right: 0, bottom: 0 };

thread_local! {
    static HWND_NOW: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static STATUS_COLOR: Cell<COLORREF> = const { Cell::new(COL_MUTED) };
    static FRAMES: Cell<Frames> = const { Cell::new(Frames { group: NO_RECT, panel: NO_RECT, font: std::ptr::null_mut() }) };
}

/// Ollama's model list, fetched on a worker thread.
static MODELS_RESULT: Mutex<Option<Result<Vec<String>, SumError>>> = Mutex::new(None);

pub fn current_hwnd() -> HWND {
    HWND_NOW.with(Cell::get)
}

/// Something to tell the user once the App is no longer borrowed.
pub enum Popup {
    Info(String),
    Warn(String),
}

fn show(owner: HWND, popup: Option<Popup>) {
    match popup {
        Some(Popup::Info(text)) => win::message(owner, &text, MessageKind::Info),
        Some(Popup::Warn(text)) => win::message(owner, &text, MessageKind::Warning),
        None => {}
    }
}

pub struct MeetingsWindow {
    pub hwnd: HWND,
    scale: f32,
    // recording
    mic_check: HWND,
    mic: HWND,
    mics: Vec<String>,
    speaker_label: HWND,
    speaker: HWND,
    rescan: HWND,
    name_label: HWND,
    rec_name: HWND,
    rec_button: HWND,
    meter_me_label: HWND,
    meter_me: HWND,
    meter_others_label: HWND,
    meter_others: HWND,
    rec_hint: HWND,
    speakers: Vec<String>,
    // library
    search_label: HWND,
    search: HWND,
    from_label: HWND,
    from: HWND,
    to_label: HWND,
    to: HWND,
    quick: [HWND; 4],
    list: HWND,
    count: HWND,
    items: Vec<Recording>,
    sort: SortKey,
    descending: bool,
    selected: Option<i64>,
    // details
    name_label2: HWND,
    name: HWND,
    save_name: HWND,
    actions: [HWND; 4],
    tabs: HWND,
    tr_start: HWND,
    tr_model_label: HWND,
    tr_model: HWND,
    sum_model_label: HWND,
    sum_model: HWND,
    sum_refresh: HWND,
    sum_lang_label: HWND,
    sum_lang: HWND,
    sum_start: HWND,
    progress: HWND,
    marquee: bool,
    status: HWND,
    cancel: HWND,
    text: HWND,
    copy: HWND,
    save_as: HWND,
    models: Vec<String>,
    shown: Shown,
}

/// What the detail pane shows, so the timer only redraws on a change.
#[derive(Default, PartialEq, Clone)]
struct Shown {
    text: String,
    status: String,
    job_version: Option<(u64, u64)>,
}

impl Drop for MeetingsWindow {
    fn drop(&mut self) {
        HWND_NOW.with(|c| c.set(std::ptr::null_mut()));
    }
}

// ------------------------------------------------------------------- helpers

fn lang_name(code: &str) -> &'static str {
    t(if code == "en" { S::LangEn } else { S::LangSv })
}

/// Which of [`SPEECH_MODELS`] the settings pick.
fn speech_model_index(engine: Engine, language: &str) -> usize {
    SPEECH_MODELS
        .iter()
        .position(|&(_, e, lang)| e == engine && lang.is_none_or(|l| l == language))
        .unwrap_or(0)
}

fn display_name(rec: &Recording) -> String {
    if rec.label.is_empty() {
        t(S::MeetUntitled).to_string()
    } else {
        rec.label.clone()
    }
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

fn enable(hwnd: HWND, on: bool) {
    unsafe { EnableWindow(hwnd, on as i32) };
}

fn visible(hwnd: HWND, on: bool) {
    unsafe { ShowWindow(hwnd, if on { SW_SHOW } else { SW_HIDE }) };
}

fn combo_fill(combo: HWND, items: &[String]) {
    unsafe {
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
        for item in items {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as LPARAM);
        }
        SendMessageW(combo, CB_SETMINVISIBLE, 12, 0);
    }
}

fn combo_text(combo: HWND, index: usize) -> String {
    unsafe {
        let len = SendMessageW(combo, CB_GETLBTEXTLEN, index, 0);
        if len < 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        SendMessageW(combo, CB_GETLBTEXT, index, buf.as_mut_ptr() as LPARAM);
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn combo_index(combo: HWND) -> Option<usize> {
    usize::try_from(unsafe { SendMessageW(combo, CB_GETCURSEL, 0, 0) }).ok()
}

fn combo_set(combo: HWND, index: usize) {
    unsafe { SendMessageW(combo, CB_SETCURSEL, index, 0) };
}

fn peak_db(peak: f32) -> f32 {
    20.0 * peak.max(1e-6).log10()
}

fn get_date(dtp: HWND) -> Option<Date> {
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let r = unsafe { SendMessageW(dtp, DTM_GETSYSTEMTIME, 0, &mut st as *mut _ as LPARAM) };
    if r != GDT_VALID as isize {
        return None;
    }
    Date::new(st.wYear as i32, st.wMonth as u32, st.wDay as u32)
}

fn set_date(dtp: HWND, date: Option<Date>) {
    unsafe {
        match date {
            Some(d) => {
                let mut st: SYSTEMTIME = std::mem::zeroed();
                st.wYear = d.year as u16;
                st.wMonth = d.month as u16;
                st.wDay = d.day as u16;
                SendMessageW(dtp, DTM_SETSYSTEMTIME, GDT_VALID as usize, &st as *const _ as LPARAM);
            }
            None => {
                SendMessageW(dtp, DTM_SETSYSTEMTIME, GDT_NONE as usize, 0);
            }
        }
    }
}

fn refusal_text(r: Refusal) -> String {
    t(match r {
        Refusal::Missing => S::ErrMissing,
        Refusal::StillRecording => S::ErrStillRecording,
        Refusal::NotTranscribed => S::ErrNotTranscribed,
        Refusal::NoModel => S::ErrNoModel,
        Refusal::Busy => S::ErrBusy,
    })
    .to_string()
}

pub fn rec_error_text(e: &RecError) -> String {
    match e {
        RecError::AlreadyRecording => t(S::ErrBusy).into(),
        RecError::NoSource => t(S::ErrNoSource).into(),
        RecError::NoMic => t(S::ErrNoMic).into(),
        RecError::NoSpeaker => t(S::ErrNoSpeaker).into(),
        RecError::MicOpen(d) => tf(S::ErrMicOpen, &[("detail", d)]),
        RecError::SpeakerOpen(d) => tf(S::ErrSpeakerOpen, &[("detail", d)]),
        RecError::Library(d) => tf(S::ErrLibrary, &[("detail", d)]),
        RecError::DeviceLost => t(S::ErrDeviceLost).into(),
        RecError::DiskWrite => t(S::ErrDiskWrite).into(),
    }
}

fn sum_error_text(e: &SumError, url: &str) -> String {
    match e {
        SumError::NoModel => t(S::ErrNoModel).into(),
        SumError::EmptyTranscript => t(S::ErrEmptyTranscript).into(),
        SumError::EmptyAnswer => t(S::ErrEmptyAnswer).into(),
        SumError::Unreachable(d) => tf(S::ErrOllamaUnreachable, &[("url", url), ("detail", d)]),
        SumError::ModelMissing(d) => tf(S::ErrModelMissing, &[("detail", d)]),
        SumError::Failed(d) | SumError::ThinkingUnsupported(d) => tf(S::ErrOllamaFailed, &[("detail", d)]),
        SumError::Cancelled => t(S::JobCancelled).into(),
    }
}

fn job_error_text(e: &JobError, url: &str) -> String {
    match e {
        JobError::Transcribe(TrError::Download(d)) => tf(S::ErrDownloadFailed, &[("detail", d)]),
        JobError::Transcribe(TrError::Audio(d)) => tf(S::ErrAudioMissing, &[("detail", d)]),
        JobError::Transcribe(TrError::Model(d) | TrError::Failed(d)) => tf(S::ErrTranscribeFailed, &[("detail", d)]),
        JobError::Transcribe(TrError::Cancelled) => t(S::JobCancelled).into(),
        JobError::Summarize(e) => sum_error_text(e, url),
        JobError::Library(d) => tf(S::ErrLibrary, &[("detail", d)]),
    }
}

fn step_text(step: Step) -> &'static str {
    t(match step {
        Step::Queued => S::JobQueued,
        Step::Downloading => S::JobDownloading,
        Step::Loading => S::JobLoading,
        Step::Transcribing => S::JobTranscribing,
        Step::Summarizing => S::JobSummarizing,
    })
}

// --------------------------------------------------------------------- App

impl App {
    /// The library, opened on first use. Recordings a crash left behind are
    /// repaired when it opens.
    pub fn library(&mut self) -> Result<Library, String> {
        let dir = super::data_dir(&self.cfg);
        if let Some(lib) = &self.library {
            if lib.root == dir {
                return Ok(lib.clone());
            }
        }
        let lib = Library::open(&dir)?;
        if !self.recorder.active() {
            recorder::recover_unfinished(&lib);
        }
        crate::log_info!("Recording library: {}", dir.display());
        self.library = Some(lib.clone());
        Ok(lib)
    }

    /// The microphone to record, and how to describe it.
    fn mic_source(&self) -> (MicSource, String) {
        if !self.cfg.meetings_record_mic {
            return (MicSource::None, String::new());
        }
        self.mic_for(self.cfg.meetings_mic.as_deref())
    }

    /// The microphone a choice in the list records: None follows the noise
    /// reduction, a name is that device. The cleaned signal is taken whenever
    /// the noise reduction runs on the device in question.
    fn mic_for(&self, choice: Option<&str>) -> (MicSource, String) {
        let status = self.engine.status();
        let cleaning = status.running && status.error.is_none() && !status.info.input_name.is_empty();
        let wanted = choice.filter(|n| !n.is_empty());
        if cleaning && wanted.is_none_or(|n| n.eq_ignore_ascii_case(&status.info.input_name)) {
            let name = tf(S::MeetMicCleaned, &[("device", &status.info.input_name)]);
            return (MicSource::Engine(self.engine.mic_tap()), name);
        }
        let device = match wanted {
            Some(n) => devices::find_by_name(DevKind::Input, n),
            None => self
                .cfg
                .input_device
                .as_deref()
                .and_then(|n| devices::find_by_name(DevKind::Input, n))
                .or_else(|| devices::default_device(DevKind::Input)),
        };
        match device {
            Some((name, _)) => (MicSource::Device(name.clone()), name),
            None => (MicSource::None, String::new()),
        }
    }

    /// The first entry of the microphone list, which names the device the
    /// noise reduction would give.
    fn mic_follow_label(&self) -> String {
        let (source, label) = self.mic_for(None);
        let device = match source {
            MicSource::None => t(S::MeetMicNone).to_string(),
            _ => label,
        };
        tf(S::MeetMicFollow, &[("device", &device)])
    }

    /// The playback device recorded as "the others", per the settings.
    fn speaker_choice(&self) -> Option<String> {
        match self.cfg.meetings_speaker.as_deref() {
            Some("") => None,
            Some(name) => Some(name.to_string()),
            None => recorder::default_speaker(),
        }
    }

    /// Start or stop a recording, from the window or the tray.
    pub fn toggle_recording(&mut self) -> Option<Popup> {
        let lib = match self.library() {
            Ok(l) => l,
            Err(e) => return Some(Popup::Warn(tf(S::ErrLibrary, &[("detail", &e)]))),
        };
        if self.recorder.active() {
            let rec = self.recorder.stop(&lib);
            self.after_recording_changed(rec.map(|r| r.id));
            return None;
        }
        let label = self.meetings.as_ref().map(|w| get_text(w.rec_name)).unwrap_or_default();
        let (mic, mic_label) = self.mic_source();
        if self.cfg.meetings_record_mic && matches!(mic, MicSource::None) && self.speaker_choice().is_none() {
            return Some(Popup::Warn(t(S::ErrNoSource).into()));
        }
        let speaker = self.speaker_choice();
        match self.recorder.start(&lib, mic, &mic_label, speaker.as_deref(), &label) {
            Ok(rec) => {
                if let Some(w) = &self.meetings {
                    set_text(w.rec_name, "");
                }
                self.after_recording_changed(Some(rec.id));
                None
            }
            Err(e) => {
                self.refresh_tray();
                Some(Popup::Warn(rec_error_text(&e)))
            }
        }
    }

    fn after_recording_changed(&mut self, select: Option<i64>) {
        self.refresh_tray();
        if let Some(w) = &mut self.meetings {
            if select.is_some() {
                w.selected = select;
            }
        }
        self.refresh_list();
        self.sync_recording_controls();
    }

    /// Stop a recording whose device or disk failed. Called on a timer.
    pub fn check_recording(&mut self) {
        let Some(err) = self.recorder.check() else { return };
        crate::log_warn!("Recording stopped: {err:?}");
        if let Ok(lib) = self.library() {
            let rec = self.recorder.stop(&lib);
            self.after_recording_changed(rec.map(|r| r.id));
        }
        self.notify(&tf(S::NotifyRecordingStopped, &[("error", &rec_error_text(&err))]));
    }

    /// A background job ended: refresh, and say so if the window is not
    /// where the user is looking.
    pub fn on_jobs_finished(&mut self) {
        let finished = self.jobs.take_finished();
        if finished.is_empty() {
            return;
        }
        self.refresh_list();
        let foreground = self.meetings.as_ref().is_some_and(|w| unsafe { GetForegroundWindow() } == w.hwnd);
        if foreground {
            return;
        }
        let Some(lib) = self.library.clone() else { return };
        for f in finished {
            let name = lib.get(f.rec_id).ok().flatten().map(|r| display_name(&r)).unwrap_or_default();
            let text = match (f.state, f.kind) {
                (State::Done, Kind::Transcribe) => tf(S::NotifyTranscribed, &[("name", &name)]),
                (State::Done, Kind::Summarize) => tf(S::NotifySummarized, &[("name", &name)]),
                (State::Failed, _) => tf(S::NotifyJobFailed, &[("name", &name)]),
                _ => continue,
            };
            self.notify(&text);
        }
    }

    // ------------------------------------------------------------- window

    pub fn open_meetings(&mut self) {
        if let Some(w) = &self.meetings {
            let hwnd = w.hwnd;
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
            return;
        }
        settings::register_classes();
        register_class();
        let scale = settings::dpi_scale();
        let (font, _) = settings::ui_fonts(scale);
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let (w, h, x, y) = unsafe {
            let mut work: RECT = std::mem::zeroed();
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
            let (ww, wh) = (work.right - work.left, work.bottom - work.top);
            let w = ((1060.0 * scale) as i32).min(ww);
            let h = ((740.0 * scale) as i32).min(wh);
            (w, h, work.left + (ww - w).max(0) / 2, work.top + (wh - h).max(0) / 3)
        };
        let title = wide(&tf(S::MeetTitle, &[("app", APP_TITLE)]));
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_APPWINDOW | WS_EX_CONTROLPARENT,
                wide(CLASS).as_ptr(),
                title.as_ptr(),
                style,
                x,
                y,
                w,
                h,
                self.hwnd, // owned by the hidden main window: destroyed with it
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            crate::log_warn!("Could not create the meetings window");
            return;
        }
        let window = build(hwnd, scale, font);
        HWND_NOW.with(|c| c.set(hwnd));
        self.meetings = Some(window);

        self.load_meeting_values();
        self.refresh_list();
        self.show_meeting_tab(0);
        self.sync_recording_controls();
        self.layout_meetings();
        self.fetch_models();
        unsafe {
            SetTimer(hwnd, TIMER_TICK, 150, None);
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
    }

    fn load_meeting_values(&mut self) {
        let cfg = self.cfg.clone();
        let speaker_now = self.speaker_choice();
        let follow = self.mic_follow_label();
        let Some(w) = &mut self.meetings else { return };
        set_check(w.mic_check, cfg.meetings_record_mic);
        w.mics = recorder::mic_choices();
        let wanted = cfg.meetings_mic.as_deref().filter(|n| !n.is_empty());
        if let Some(n) = wanted {
            // A microphone that is unplugged right now stays chosen.
            if !w.mics.iter().any(|m| m.eq_ignore_ascii_case(n)) {
                w.mics.push(n.to_string());
            }
        }
        let mut items = vec![follow];
        items.extend(w.mics.iter().cloned());
        combo_fill(w.mic, &items);
        let index = wanted.and_then(|n| w.mics.iter().position(|m| m.eq_ignore_ascii_case(n)).map(|i| i + 1)).unwrap_or(0);
        combo_set(w.mic, index);
        w.speakers = recorder::speaker_choices();
        let mut items = vec![t(S::MeetNone).to_string()];
        items.extend(w.speakers.iter().cloned());
        combo_fill(w.speaker, &items);
        let index = speaker_now
            .and_then(|n| w.speakers.iter().position(|s| s.eq_ignore_ascii_case(&n)).map(|i| i + 1))
            .unwrap_or(0);
        combo_set(w.speaker, index);

        let langs: Vec<String> = transcriber::LANGUAGES.iter().map(|l| lang_name(l).to_string()).collect();
        combo_fill(w.sum_lang, &langs);
        let pos = |code: &str| transcriber::LANGUAGES.iter().position(|&l| l == code).unwrap_or(0);
        let models: Vec<String> = SPEECH_MODELS.iter().map(|m| t(m.0).to_string()).collect();
        combo_fill(w.tr_model, &models);
        let engine = Engine::from_id(&cfg.transcribe_engine);
        combo_set(w.tr_model, speech_model_index(engine, &cfg.transcribe_language));
        let sum_lang = cfg.summary_language.clone().unwrap_or_else(|| i18n::language().code().to_string());
        combo_set(w.sum_lang, pos(&sum_lang));
        self.fill_models();
    }

    fn fill_models(&mut self) {
        let wanted = self.cfg.ollama_model.clone();
        let Some(w) = &mut self.meetings else { return };
        if w.models.is_empty() {
            let placeholder = wanted.clone().map(|m| vec![m]).unwrap_or_else(|| vec![t(S::SumNoModels).to_string()]);
            combo_fill(w.sum_model, &placeholder);
            combo_set(w.sum_model, 0);
            return;
        }
        combo_fill(w.sum_model, &w.models);
        let index = wanted.and_then(|m| w.models.iter().position(|x| *x == m)).unwrap_or(0);
        combo_set(w.sum_model, index);
    }

    fn selected_model(&self) -> String {
        let Some(w) = &self.meetings else { return String::new() };
        if w.models.is_empty() {
            return self.cfg.ollama_model.clone().unwrap_or_default();
        }
        combo_index(w.sum_model).and_then(|i| w.models.get(i).cloned()).unwrap_or_default()
    }

    /// Ask Ollama for its models on a worker thread; WM_MODELS brings the answer.
    fn fetch_models(&mut self) {
        let Some(w) = &self.meetings else { return };
        let (hwnd, url) = (w.hwnd as usize, self.cfg.ollama_url.clone());
        std::thread::spawn(move || {
            let result = Ollama::new(&url).models();
            *MODELS_RESULT.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            unsafe { PostMessageW(hwnd as HWND, WM_MODELS, 0, 0) };
        });
    }

    fn on_models(&mut self) -> Option<Popup> {
        let result = MODELS_RESULT.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let url = self.cfg.ollama_url.clone();
        match result {
            Ok(models) => {
                if let Some(w) = &mut self.meetings {
                    w.models = models;
                }
                self.fill_models();
                // Remember a model, so a fresh install summarises straight away.
                if self.cfg.ollama_model.is_none() {
                    let model = self.selected_model();
                    if !model.is_empty() {
                        let mut cfg = self.cfg.clone();
                        cfg.ollama_model = Some(model);
                        self.update_config(cfg);
                    }
                }
                let empty = self.meetings.as_ref().is_some_and(|w| w.models.is_empty());
                empty.then(|| Popup::Info(t(S::ErrNoModels).into()))
            }
            Err(e) => {
                crate::log_info!("Ollama model list unavailable: {e:?}");
                // Said only when asked (the ↻ button), not on every open.
                let asked = self.meetings.as_ref().is_some_and(|w| unsafe { GetFocus() } == w.sum_refresh);
                asked.then(|| Popup::Warn(sum_error_text(&e, &url)))
            }
        }
    }

    fn current_filter(&self) -> Filter {
        let Some(w) = &self.meetings else { return Filter::default() };
        Filter { text: get_text(w.search), from: get_date(w.from), to: get_date(w.to) }
    }

    pub fn refresh_list(&mut self) {
        if self.meetings.is_none() {
            return;
        }
        let filter = self.current_filter();
        let lib = self.library();
        let Some(w) = &mut self.meetings else { return };
        w.items = match &lib {
            Ok(lib) => lib.search(&filter, w.sort, w.descending).unwrap_or_else(|e| {
                crate::log_warn!("Search failed: {e}");
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        unsafe {
            SendMessageW(w.list, LVM_SETITEMCOUNT, w.items.len(), 0);
            InvalidateRect(w.list, std::ptr::null(), 0);
        }
        set_text(w.count, &tf(S::MeetCount, &[("count", &w.items.len().to_string())]));
        let index = w.selected.and_then(|id| w.items.iter().position(|r| r.id == id));
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            item.state = 0;
            SendMessageW(w.list, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as LPARAM);
            if let Some(i) = index {
                item.state = LVIS_SELECTED | LVIS_FOCUSED;
                SendMessageW(w.list, LVM_SETITEMSTATE, i, &item as *const _ as LPARAM);
                SendMessageW(w.list, LVM_ENSUREVISIBLE, i, 0);
            }
        }
        if index.is_none() {
            w.selected = None;
        }
        self.update_sort_arrows();
        self.update_details();
    }

    fn update_sort_arrows(&mut self) {
        let Some(w) = &self.meetings else { return };
        unsafe {
            let header = SendMessageW(w.list, LVM_GETHEADER, 0, 0) as HWND;
            for (i, (_, _, key)) in COLUMNS.iter().enumerate() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if *key == w.sort {
                    item.fmt |= if w.descending { HDF_SORTDOWN } else { HDF_SORTUP };
                }
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    fn selected_rec(&self) -> Option<Recording> {
        let w = self.meetings.as_ref()?;
        let id = w.selected?;
        w.items.iter().find(|r| r.id == id).cloned()
    }

    fn current_tab_kind(&self) -> Kind {
        let tab = self.meetings.as_ref().map(|w| unsafe { SendMessageW(w.tabs, TCM_GETCURSEL, 0, 0) }).unwrap_or(0);
        if tab == 1 {
            Kind::Summarize
        } else {
            Kind::Transcribe
        }
    }

    fn show_meeting_tab(&mut self, tab: usize) {
        let Some(w) = &self.meetings else { return };
        unsafe { SendMessageW(w.tabs, TCM_SETCURSEL, tab, 0) };
        let tr = tab == 0;
        for h in [w.tr_model_label, w.tr_model, w.tr_start] {
            visible(h, tr);
        }
        for h in [w.sum_model_label, w.sum_model, w.sum_refresh, w.sum_lang_label, w.sum_lang, w.sum_start] {
            visible(h, !tr);
        }
        if let Some(w) = &mut self.meetings {
            w.shown = Shown::default();
        }
        self.update_details();
    }

    /// Bring the detail pane in line with the selection and its jobs.
    fn update_details(&mut self) {
        let rec = self.selected_rec();
        let kind = self.current_tab_kind();
        let recording_id = self.recorder.recording().map(|r| r.id);
        let (active, latest) = match &rec {
            Some(r) => (self.jobs.active_for(r.id), self.jobs.latest_for(r.id, kind)),
            None => (None, None),
        };
        let url = self.cfg.ollama_url.clone();
        let Some(w) = &mut self.meetings else { return };

        let has = rec.is_some();
        for &h in [w.name, w.save_name].iter().chain(w.actions.iter()) {
            enable(h, has);
        }
        let is_recording = rec.as_ref().is_some_and(|r| r.is_recording() || Some(r.id) == recording_id);
        for &h in &w.actions[..3] {
            enable(h, has && !is_recording);
        }
        let busy = active.is_some();
        let transcribed = rec.as_ref().is_some_and(|r| r.is_transcribed());
        enable(w.tr_start, has && !is_recording && !busy);
        enable(w.sum_start, has && transcribed && !busy);
        set_text(w.tr_start, t(if transcribed { S::TrAgain } else { S::TrStart }));
        let summarized = rec.as_ref().is_some_and(|r| r.is_summarized());
        set_text(w.sum_start, t(if summarized { S::SumAgain } else { S::SumStart }));

        // The job for this tab: running, or how the last one ended.
        let snap: Option<Snapshot> = latest.map(|j| j.snapshot());
        let running = snap.as_ref().filter(|s| matches!(s.state, State::Queued | State::Running));
        let (status, colour) = match &snap {
            Some(s) if matches!(s.state, State::Queued | State::Running) => {
                let mut text = step_text(if s.state == State::Queued { Step::Queued } else { s.step }).to_string();
                if let Some(p) = s.progress.filter(|_| s.state == State::Running) {
                    text = format!("{text} {:.0} %", p * 100.0);
                }
                (text, COL_MUTED)
            }
            Some(s) if s.state == State::Failed => {
                (s.error.as_ref().map(|e| job_error_text(e, &url)).unwrap_or_default(), COL_ERR)
            }
            Some(s) if s.state == State::Cancelled => (t(S::JobCancelled).to_string(), COL_MUTED),
            _ => (String::new(), COL_MUTED),
        };

        let text = match (&rec, kind) {
            (None, _) => t(S::DetailNone).to_string(),
            (Some(r), Kind::Transcribe) => {
                if r.is_recording() {
                    t(S::TrWaitRecording).into()
                } else {
                    match &r.transcript {
                        Some(tx) if tx.trim().is_empty() => t(S::TrNothingHeard).into(),
                        Some(tx) => tx.clone(),
                        None => t(S::TrEmpty).into(),
                    }
                }
            }
            (Some(r), Kind::Summarize) => match (running, &r.summary) {
                (Some(s), _) if !s.partial.is_empty() => s.partial.clone(),
                (_, Some(sum)) => sum.clone(),
                _ if !r.is_transcribed() => t(S::SumNeedsTranscript).into(),
                _ => t(S::SumEmpty).into(),
            },
        };
        let real = match (&rec, kind) {
            (Some(r), Kind::Transcribe) => r.transcript.as_deref().is_some_and(|t| !t.trim().is_empty()),
            (Some(r), Kind::Summarize) => r.summary.is_some(),
            _ => false,
        };
        enable(w.copy, real);
        enable(w.save_as, real);

        if w.shown.text != text {
            let at_end = kind == Kind::Summarize && running.is_some();
            set_text(w.text, &win::crlf(&text));
            if at_end {
                unsafe { SendMessageW(w.text, EM_LINESCROLL, 0, 100_000) };
            }
            w.shown.text = text;
        }
        if w.shown.status != status || STATUS_COLOR.with(Cell::get) != colour {
            STATUS_COLOR.with(|c| c.set(colour));
            set_text(w.status, &status);
            w.shown.status = status;
        }
        visible(w.cancel, running.is_some());
        visible(w.progress, running.is_some());
        if let Some(s) = running {
            let marquee = s.progress.is_none() || s.state == State::Queued;
            if marquee != w.marquee {
                unsafe {
                    let style = GetWindowLongPtrW(w.progress, GWL_STYLE) as u32;
                    let style = if marquee { style | PBS_MARQUEE_STYLE } else { style & !PBS_MARQUEE_STYLE };
                    SetWindowLongPtrW(w.progress, GWL_STYLE, style as isize);
                    SendMessageW(w.progress, PBM_SETMARQUEE, marquee as usize, 40);
                }
                w.marquee = marquee;
            }
            if !marquee {
                unsafe { SendMessageW(w.progress, PBM_SETPOS, (s.progress.unwrap_or(0.0) * 100.0) as usize, 0) };
            }
        }
        if let Some(r) = &rec {
            if unsafe { GetFocus() } != w.name {
                set_text(w.name, &r.label);
            }
        } else {
            set_text(w.name, "");
        }
        w.shown.job_version = snap.map(|s| (s.id, s.version));
    }

    fn sync_recording_controls(&mut self) {
        let active = self.recorder.active();
        let follow = self.mic_follow_label();
        let speaker = self.speaker_choice();
        let elapsed = format_duration(self.recorder.elapsed().as_secs_f64());
        let record_mic = self.cfg.meetings_record_mic;
        let Some(w) = &mut self.meetings else { return };
        set_text(w.rec_button, t(if active { S::MeetStop } else { S::MeetStart }));
        for h in [w.mic_check, w.speaker, w.rescan, w.rec_name] {
            enable(h, !active);
        }
        enable(w.mic, !active && record_mic);
        // The first entry follows the noise reduction, which may have started,
        // stopped or moved to another microphone since the list was filled.
        if combo_text(w.mic, 0) != follow {
            let index = combo_index(w.mic).unwrap_or(0);
            unsafe {
                SendMessageW(w.mic, CB_DELETESTRING, 0, 0);
                SendMessageW(w.mic, CB_INSERTSTRING, 0, wide(&follow).as_ptr() as LPARAM);
            }
            combo_set(w.mic, index);
        }
        let hint = if active {
            tf(S::MeetHintRecording, &[("time", &elapsed)])
        } else {
            t(match (record_mic, speaker.is_some()) {
                (true, true) => S::MeetHintBoth,
                (true, false) => S::MeetHintMicOnly,
                (false, true) => S::MeetHintSpeakerOnly,
                (false, false) => S::MeetHintChoose,
            })
            .to_string()
        };
        set_text(w.rec_hint, &hint);
        enable(w.rec_button, active || record_mic || speaker.is_some());
    }

    fn tick_meetings(&mut self) {
        self.check_recording();
        let (me, others) = self.recorder.levels();
        let active = self.recorder.active();
        let elapsed = format_duration(self.recorder.elapsed().as_secs_f64());
        let Some(w) = &mut self.meetings else { return };
        set_meter(w.meter_me, if active { peak_db(me) } else { -120.0 }, active);
        set_meter(w.meter_others, if active { peak_db(others) } else { -120.0 }, active);
        if active {
            let hint = tf(S::MeetHintRecording, &[("time", &elapsed)]);
            if get_text(w.rec_hint) != hint {
                set_text(w.rec_hint, &hint);
            }
        }
        // Redraw the details only when the job moved on.
        let version = w.selected.and_then(|id| self.jobs.active_for(id)).map(|j| {
            let s = j.snapshot();
            (s.id, s.version)
        });
        let w = self.meetings.as_ref().expect("checked above");
        if version.is_some() && version != w.shown.job_version {
            self.update_details();
            unsafe { InvalidateRect(self.meetings.as_ref().map(|w| w.list).unwrap_or(std::ptr::null_mut()), std::ptr::null(), 0) };
        }
    }

    /// Place every control for the window's current size. Widths come from
    /// what is left after the fixed parts, with floors that the window's
    /// minimum size guarantees, so nothing overlaps at any size.
    fn layout_meetings(&mut self) {
        let Some(w) = &self.meetings else { return };
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(w.hwnd, &mut rc) };
        let scale = w.scale;
        let s = |v: i32| (v as f32 * scale).round() as i32;
        let (cw, ch) = ((rc.right as f32 / scale) as i32, (rc.bottom as f32 / scale) as i32);
        let (cw, ch) = (cw.max(MIN_CLIENT_W), ch.max(MIN_CLIENT_H));
        let place = |h: HWND, x: i32, y: i32, wd: i32, ht: i32| unsafe {
            MoveWindow(h, s(x), s(y), s(wd.max(0)), s(ht.max(0)), 1);
        };

        // Recording, across the top: fields on the left, meters on the right.
        let m = 12;
        let gw = cw - 2 * m;
        let group_bottom = 6 + GROUP_H;
        let lx = m + 12;
        let ix = lx + 196;
        let re = m + gw - 12;
        let meters_w = (((re - ix) as f32 * 0.3) as i32).clamp(170, 300);
        let mx = re - meters_w;
        let fw = mx - 20 - ix;
        let combo_w = (fw - 34).min(440);
        place(w.mic_check, lx, 30, 190, 20);
        place(w.mic, ix, 28, combo_w, 300);
        place(w.speaker_label, lx, 62, 190, 18);
        place(w.speaker, ix, 58, combo_w, 300);
        place(w.rescan, ix + combo_w + 6, 57, 28, 25);
        let button_w = 180;
        let edit_w = (fw - button_w - 8).min(300);
        place(w.name_label, lx, 92, 190, 18);
        place(w.rec_name, ix, 88, edit_w, 23);
        place(w.rec_button, ix + edit_w + 8, 86, button_w, 28);
        place(w.meter_me_label, mx, 32, 70, 18);
        place(w.meter_me, mx + 74, 34, meters_w - 74, 14);
        place(w.meter_others_label, mx, 62, 70, 18);
        place(w.meter_others, mx + 74, 64, meters_w - 74, 14);
        place(w.rec_hint, lx, 120, gw - 24, group_bottom - 120 - 4);

        // Library on the left, details on the right, each with a floor.
        let top = group_bottom + 12;
        let avail = cw - 3 * m;
        let lw = ((avail as f32 * 0.42) as i32).clamp(MIN_LIBRARY_W, 560).min(avail - MIN_DETAILS_W).max(MIN_LIBRARY_W);
        place(w.search_label, m, top + 4, 50, 18);
        place(w.search, m + 54, top, lw - 54, 23);
        let date_w = ((lw - 46 - 10 - 36) / 2).min(140);
        place(w.from_label, m, top + 34, 44, 18);
        place(w.from, m + 46, top + 30, date_w, 23);
        let to_x = m + 46 + date_w + 10;
        place(w.to_label, to_x, top + 34, 34, 18);
        place(w.to, to_x + 36, top + 30, date_w, 23);
        let qw = (lw - 3 * 6) / 4;
        for (i, &q) in w.quick.iter().enumerate() {
            place(q, m + i as i32 * (qw + 6), top + 60, qw, 25);
        }
        let list_top = top + 92;
        place(w.list, m, list_top, lw, ch - list_top - 34);
        place(w.count, m, ch - 26, lw, 18);
        unsafe {
            // The name column takes whatever the others leave, so the list
            // never needs a horizontal scroll bar.
            let fixed: i32 = COLUMNS.iter().map(|c| s(c.1)).sum();
            let width = s(lw) - fixed - GetSystemMetrics(SM_CXVSCROLL) - 6;
            SendMessageW(w.list, LVM_SETCOLUMNWIDTH, 0, width.max(s(60)) as isize);
            for (i, c) in COLUMNS.iter().enumerate().skip(1) {
                SendMessageW(w.list, LVM_SETCOLUMNWIDTH, i, s(c.1) as isize);
            }
        }

        let rx = m + lw + m;
        let rw = cw - rx - m;
        place(w.name_label2, rx, top + 4, 50, 18);
        place(w.name, rx + 54, top, rw - 54 - 118, 23);
        place(w.save_name, rx + rw - 112, top - 1, 112, 25);
        let aw = (rw - 3 * 6) / 4;
        for (i, &a) in w.actions.iter().enumerate() {
            place(a, rx + i as i32 * (aw + 6), top + 30, aw, 25);
        }

        // The tab control is only its strip of tabs; the body under it is a
        // frame painted by the window, so the controls on it sit on the
        // window's own background.
        let tab_top = top + 64;
        let strip_px = unsafe {
            let mut item: RECT = std::mem::zeroed();
            SendMessageW(w.tabs, TCM_GETITEMRECT, 0, &mut item as *mut _ as LPARAM);
            item.bottom.max(s(20))
        };
        unsafe { MoveWindow(w.tabs, s(rx), s(tab_top), s(rw), strip_px, 1) };
        let body_top_px = s(tab_top) + strip_px;
        let body_top = (body_top_px as f32 / scale).ceil() as i32;
        let body_bottom = ch - 10;
        let px = rx + 12;
        let pw = rw - 24;
        let row = body_top + 12;
        place(w.tr_model_label, px, row + 4, 100, 18);
        place(w.tr_model, px + 104, row, (pw - 104).min(300), 300);
        place(w.sum_model_label, px, row + 4, 96, 18);
        let lang_w = 110;
        let model_w = (pw - 100 - 6 - 28 - 12 - 70 - lang_w).clamp(100, 320);
        place(w.sum_model, px + 100, row, model_w, 300);
        place(w.sum_refresh, px + 100 + model_w + 6, row - 1, 28, 25);
        let lx2 = px + 100 + model_w + 6 + 28 + 12;
        place(w.sum_lang_label, lx2, row + 4, 66, 18);
        place(w.sum_lang, lx2 + 70, row, lang_w, 300);
        let row2 = row + 34;
        place(w.tr_start, px, row2, 170, 27);
        place(w.sum_start, px, row2, 170, 27);
        place(w.progress, px + 180, row2 + 5, (pw - 180 - 100).max(40), 18);
        place(w.cancel, px + pw - 90, row2, 90, 27);
        place(w.status, px, row2 + 34, pw, 34);
        let text_top = row2 + 72;
        let bottom = body_bottom - 10;
        place(w.text, px, text_top, pw, bottom - 35 - text_top);
        place(w.copy, px, bottom - 27, 110, 27);
        place(w.save_as, px + 118, bottom - 27, 130, 27);

        FRAMES.with(|f| {
            let mut frames = f.get();
            frames.group = RECT { left: s(m), top: s(14), right: s(m + gw), bottom: s(group_bottom) };
            frames.panel = RECT { left: s(rx), top: body_top_px, right: s(rx + rw), bottom: s(body_bottom) };
            f.set(frames);
        });
        unsafe { InvalidateRect(w.hwnd, std::ptr::null(), 1) };
    }

    // ------------------------------------------------------------ actions

    fn store_meeting_choices(&mut self) {
        let Some(w) = &self.meetings else { return };
        let mut cfg = self.cfg.clone();
        cfg.meetings_record_mic = settings::get_check(w.mic_check);
        cfg.meetings_mic = match combo_index(w.mic) {
            Some(0) | None => None,
            Some(i) => w.mics.get(i - 1).cloned(),
        };
        cfg.meetings_speaker = match combo_index(w.speaker) {
            Some(0) | None => Some(String::new()),
            Some(i) => w.speakers.get(i - 1).cloned(),
        };
        if let Some(&(_, engine, language)) = combo_index(w.tr_model).and_then(|i| SPEECH_MODELS.get(i)) {
            cfg.transcribe_engine = engine.id().into();
            if let Some(language) = language {
                cfg.transcribe_language = language.into();
            }
        }
        if let Some(i) = combo_index(w.sum_lang) {
            cfg.summary_language = Some(transcriber::LANGUAGES[i.min(1)].into());
        }
        if !w.models.is_empty() {
            if let Some(m) = combo_index(w.sum_model).and_then(|i| w.models.get(i)) {
                cfg.ollama_model = Some(m.clone());
            }
        }
        if cfg != self.cfg {
            self.update_config(cfg);
        }
        self.sync_recording_controls();
    }

    fn on_select(&mut self, index: Option<usize>) {
        let Some(w) = &mut self.meetings else { return };
        w.selected = index.and_then(|i| w.items.get(i)).map(|r| r.id);
        w.shown = Shown::default();
        self.update_details();
    }

    fn on_quick_dates(&mut self, id: i32) {
        let today = DateTime::now().date;
        let (from, to) = match id {
            ID_TODAY => (Some(today), Some(today)),
            ID_WEEK => (Some(today.add_days(-6)), Some(today)),
            ID_MONTH => (Some(today.first_of_month()), Some(today)),
            _ => (None, None),
        };
        if let Some(w) = &self.meetings {
            set_date(w.from, from);
            set_date(w.to, to);
        }
        self.refresh_list();
    }

    fn on_sort(&mut self, column: usize) {
        let Some(w) = &mut self.meetings else { return };
        let Some(&(_, _, key)) = COLUMNS.get(column) else { return };
        if w.sort == key {
            w.descending = !w.descending;
        } else {
            w.sort = key;
            // Newest, longest and done first; names A to Ö.
            w.descending = key != SortKey::Label;
        }
        self.refresh_list();
    }

    fn save_name(&mut self) -> Option<Popup> {
        let rec = self.selected_rec()?;
        let name = get_text(self.meetings.as_ref()?.name);
        let lib = self.library().ok()?;
        if let Err(e) = lib.rename(rec.id, &name) {
            return Some(Popup::Warn(tf(S::ErrLibrary, &[("detail", &e)])));
        }
        self.refresh_list();
        None
    }

    fn start_transcription(&mut self) -> Option<Popup> {
        let rec = self.selected_rec()?;
        self.store_meeting_choices();
        let lib = self.library().ok()?;
        let engine = Engine::from_id(&self.cfg.transcribe_engine);
        match self.jobs.transcribe(&lib, rec.id, engine, &self.cfg.transcribe_language.clone()) {
            Ok(_) => {
                self.refresh_list();
                None
            }
            Err(r) => Some(Popup::Warn(refusal_text(r))),
        }
    }

    fn start_summary(&mut self) -> Option<Popup> {
        let rec = self.selected_rec()?;
        self.store_meeting_choices();
        let lib = self.library().ok()?;
        let model = self.selected_model();
        let language = self.cfg.summary_language.clone().unwrap_or_else(|| i18n::language().code().into());
        let think = Think::from_id(&self.cfg.ollama_think);
        let context = if summarizer::CONTEXT_CHOICES.contains(&self.cfg.ollama_context) {
            self.cfg.ollama_context
        } else {
            summarizer::CONTEXT_DEFAULT
        };
        match self.jobs.summarize(&lib, rec.id, &self.cfg.ollama_url.clone(), &model, &language, think, context) {
            Ok(_) => {
                self.refresh_list();
                None
            }
            Err(r) => Some(Popup::Warn(refusal_text(r))),
        }
    }

    fn cancel_job(&mut self) {
        let Some(rec) = self.selected_rec() else { return };
        if let Some(job) = self.jobs.active_for(rec.id) {
            self.jobs.cancel(&job);
        }
        self.update_details();
    }

    fn delete_selected(&mut self) -> Option<Popup> {
        let rec = self.selected_rec()?;
        let lib = self.library().ok()?;
        match lib.delete(rec.id) {
            Ok(_) => {
                self.refresh_list();
                None
            }
            Err(e) => Some(Popup::Warn(tf(S::ErrLibrary, &[("detail", &e)]))),
        }
    }

    fn is_busy(&self, rec: &Recording) -> bool {
        self.recorder.recording().is_some_and(|r| r.id == rec.id) || self.jobs.active_for(rec.id).is_some()
    }
}

// --------------------------------------------------------------- building

fn register_class() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(meetings_proc),
            hInstance: hinst,
            hIcon: LoadIconW(hinst, 1 as _),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
    });
}

struct Maker {
    parent: HWND,
    font: HFONT,
    tooltip: HWND,
}

impl Maker {
    fn make(&self, class: &str, text: &str, style: u32, ex: u32, id: i32, tip: Option<S>) -> HWND {
        let hwnd = unsafe {
            CreateWindowExW(
                ex,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                10,
                10,
                self.parent,
                id as isize as HMENU,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        unsafe { SendMessageW(hwnd, WM_SETFONT, self.font as usize, 0) };
        if let Some(tip) = tip {
            let mut text = wide(t(tip));
            let mut ti: TTTOOLINFOW = unsafe { std::mem::zeroed() };
            ti.cbSize = std::mem::size_of::<TTTOOLINFOW>() as u32;
            ti.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
            ti.hwnd = self.parent;
            ti.uId = hwnd as usize;
            ti.lpszText = text.as_mut_ptr();
            unsafe { SendMessageW(self.tooltip, TTM_ADDTOOLW, 0, &ti as *const _ as LPARAM) };
        }
        hwnd
    }
    fn label(&self, text: &str) -> HWND {
        self.make("STATIC", text, SS_LEFT | SS_NOTIFY | SS_ENDELLIPSIS, 0, 0, None)
    }
    fn muted(&self, text: &str) -> HWND {
        self.make("STATIC", text, SS_LEFT, 0, ID_MUTED, None)
    }
    fn button(&self, text: &str, id: i32, tip: Option<S>) -> HWND {
        self.make("BUTTON", text, WS_TABSTOP | BS_PUSHBUTTON as u32, 0, id, tip)
    }
    fn combo(&self, id: i32, tip: Option<S>) -> HWND {
        let style = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32 | CBS_HASSTRINGS as u32;
        self.make("COMBOBOX", "", style, 0, id, tip)
    }
    fn edit(&self, id: i32, tip: Option<S>) -> HWND {
        self.make("EDIT", "", WS_TABSTOP | ES_AUTOHSCROLL as u32, WS_EX_CLIENTEDGE, id, tip)
    }
    fn date(&self, id: i32) -> HWND {
        let h = self.make("SysDateTimePick32", "", WS_TABSTOP | DTS_SHORTDATEFORMAT | DTS_SHOWNONE, 0, id, None);
        set_date(h, None);
        h
    }
}

fn build(hwnd: HWND, scale: f32, font: HFONT) -> MeetingsWindow {
    let tooltip = unsafe {
        let tip = CreateWindowExW(
            WS_EX_TOPMOST,
            wide("tooltips_class32").as_ptr(),
            std::ptr::null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            hwnd,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        SendMessageW(tip, TTM_SETMAXTIPWIDTH, 0, (340.0 * scale) as isize);
        SendMessageW(tip, TTM_SETDELAYTIME, TTDT_AUTOPOP as usize, 30000);
        tip
    };
    let b = Maker { parent: hwnd, font, tooltip };
    FRAMES.with(|f| f.set(Frames { group: NO_RECT, panel: NO_RECT, font }));

    let mic_check = b.make("BUTTON", t(S::MeetRecordMic), WS_TABSTOP | BS_AUTOCHECKBOX as u32, 0, ID_MIC_CHECK, Some(S::HelpMeetMic));
    let mic = b.combo(ID_MIC, Some(S::HelpMeetMic));
    let speaker_label = b.label(t(S::MeetSpeaker));
    let speaker = b.combo(ID_SPEAKER, Some(S::HelpMeetSpeaker));
    let rescan = b.button("↻", ID_RESCAN, Some(S::HelpMeetRescan));
    let name_label = b.label(t(S::MeetName));
    let rec_name = b.edit(ID_REC_NAME, None);
    let rec_button = b.button(t(S::MeetStart), ID_REC_BUTTON, None);
    let meter_me_label = b.label(t(S::MeetMeterMe));
    let meter_me = b.make(settings::METER_CLASS, "", 0, 0, 0, None);
    let meter_others_label = b.label(t(S::MeetMeterOthers));
    let meter_others = b.make(settings::METER_CLASS, "", 0, 0, 0, None);
    let rec_hint = b.muted("");

    let search_label = b.label(t(S::MeetSearch));
    let search = b.edit(ID_SEARCH, Some(S::HelpMeetSearch));
    let from_label = b.label(t(S::MeetFrom));
    let from = b.date(ID_FROM);
    let to_label = b.label(t(S::MeetTo));
    let to = b.date(ID_TO);
    let quick = [
        b.button(t(S::MeetToday), ID_TODAY, None),
        b.button(t(S::MeetWeek), ID_WEEK, None),
        b.button(t(S::MeetMonth), ID_MONTH, None),
        b.button(t(S::MeetAllDates), ID_ALL, None),
    ];
    let list_style = WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_OWNERDATA;
    let list = b.make("SysListView32", "", list_style, WS_EX_CLIENTEDGE, ID_LIST, None);
    unsafe {
        let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
        for (i, (label, width, _)) in COLUMNS.iter().enumerate() {
            let mut text = wide(t(*label));
            let mut col: LVCOLUMNW = std::mem::zeroed();
            col.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT;
            col.fmt = if i >= 2 { LVCFMT_CENTER } else { LVCFMT_LEFT };
            col.cx = ((*width).max(100) as f32 * scale) as i32;
            col.pszText = text.as_mut_ptr();
            SendMessageW(list, LVM_INSERTCOLUMNW, i, &col as *const _ as LPARAM);
        }
    }
    let count = b.muted("");

    let name_label2 = b.label(t(S::DetailName));
    let name = b.edit(ID_NAME, None);
    let save_name = b.button(t(S::DetailSaveName), ID_SAVE_NAME, None);
    let actions = [
        b.button(t(S::DetailPlay), ID_PLAY, None),
        b.button(t(S::DetailFolder), ID_FOLDER, None),
        b.button(t(S::DetailExport), ID_EXPORT, None),
        b.button(t(S::DetailDelete), ID_DELETE, None),
    ];
    let tabs = b.make("SysTabControl32", "", WS_TABSTOP | WS_CLIPSIBLINGS, 0, ID_TABS, None);
    for (i, label) in [S::TabTranscript, S::TabSummary].into_iter().enumerate() {
        let mut text = wide(&format!("  {}  ", t(label)));
        let mut item: TCITEMW = unsafe { std::mem::zeroed() };
        item.mask = TCIF_TEXT;
        item.pszText = text.as_mut_ptr();
        unsafe { SendMessageW(tabs, TCM_INSERTITEMW, i, &item as *const _ as LPARAM) };
    }
    let tr_model_label = b.label(t(S::TrModel));
    let tr_model = b.combo(ID_TR_MODEL, Some(S::HelpTrModel));
    let tr_start = b.button(t(S::TrStart), ID_TR_START, None);
    let sum_model_label = b.label(t(S::SumModel));
    let sum_model = b.combo(ID_SUM_MODEL, None);
    let sum_refresh = b.button("↻", ID_SUM_REFRESH, Some(S::HelpSumRefresh));
    let sum_lang_label = b.label(t(S::SumLanguage));
    let sum_lang = b.combo(ID_SUM_LANG, None);
    let sum_start = b.button(t(S::SumStart), ID_SUM_START, None);
    let progress = b.make("msctls_progress32", "", 0, 0, 0, None);
    let status = b.make("STATIC", "", SS_LEFT, 0, ID_STATUS, None);
    let cancel = b.button(t(S::ActionCancel), ID_CANCEL, None);
    let text_style = WS_TABSTOP | WS_VSCROLL | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32;
    let text = b.make("EDIT", "", text_style, WS_EX_CLIENTEDGE, ID_TEXT, None);
    unsafe { SendMessageW(text, EM_SETLIMITTEXT, 0, 0) }; // no 32K cap
    let copy = b.button(t(S::ActionCopy), ID_COPY, None);
    let save_as = b.button(t(S::ActionSaveAs), ID_SAVE_AS, None);

    // Frames under everything they frame (see the settings window).
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        SetWindowPos(tabs, HWND_BOTTOM, 0, 0, 0, 0, flags);
    }

    MeetingsWindow {
        hwnd,
        scale,
        mic_check,
        mic,
        mics: Vec::new(),
        speaker_label,
        speaker,
        rescan,
        name_label,
        rec_name,
        rec_button,
        meter_me_label,
        meter_me,
        meter_others_label,
        meter_others,
        rec_hint,
        speakers: Vec::new(),
        search_label,
        search,
        from_label,
        from,
        to_label,
        to,
        quick,
        list,
        count,
        items: Vec::new(),
        sort: SortKey::Created,
        descending: true,
        selected: None,
        name_label2,
        name,
        save_name,
        actions,
        tabs,
        tr_start,
        tr_model_label,
        tr_model,
        sum_model_label,
        sum_model,
        sum_refresh,
        sum_lang_label,
        sum_lang,
        sum_start,
        progress,
        marquee: false,
        status,
        cancel,
        text,
        copy,
        save_as,
        models: Vec::new(),
        shown: Shown::default(),
    }
}

/// Recreate the window in the current language. Runs from a posted message.
pub fn rebuild() {
    let Some(Some(hwnd)) = with_app(|app| app.meetings.as_ref().map(|w| w.hwnd)) else { return };
    unsafe { DestroyWindow(hwnd) };
    with_app(|app| app.open_meetings());
}

// ---------------------------------------------------------------- messages

/// The text for one cell of the (virtual) list.
fn cell_text(app: &App, row: usize, col: i32) -> String {
    let Some(w) = &app.meetings else { return String::new() };
    let Some(rec) = w.items.get(row) else { return String::new() };
    let recording = rec.is_recording() || app.recorder.recording().is_some_and(|r| r.id == rec.id);
    let job = app.jobs.active_for(rec.id).map(|j| j.kind);
    match col {
        0 => display_name(rec),
        1 => rec.created().map(|d| d.display()).unwrap_or_else(|| rec.created_at.clone()),
        2 if recording => t(S::ListRecording).into(),
        2 => format_duration(rec.duration),
        3 if job == Some(Kind::Transcribe) => "…".into(),
        3 => if rec.is_transcribed() { "✓".into() } else { String::new() },
        4 if job == Some(Kind::Summarize) => "…".into(),
        4 => if rec.is_summarized() { "✓".into() } else { String::new() },
        _ => String::new(),
    }
}

/// A colour part way from `a` to `b`.
fn mix(a: COLORREF, b: COLORREF, amount: f32) -> COLORREF {
    let channel = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        ((x + (y - x) * amount).round() as u32) << shift
    };
    channel(0) | channel(8) | channel(16)
}

/// The recording group's frame and caption, and the frame of the tab body.
unsafe fn paint_frames(hdc: HDC) {
    let frames = FRAMES.with(Cell::get);
    let back = GetSysColor(COLOR_WINDOW);
    let pen = CreatePen(PS_SOLID, 1, mix(back, GetSysColor(COLOR_WINDOWTEXT), 0.2));
    let old_pen = SelectObject(hdc, pen as _);
    let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    for r in [frames.group, frames.panel] {
        if r.right > r.left && r.bottom > r.top {
            Rectangle(hdc, r.left, r.top, r.right, r.bottom);
        }
    }
    let g = frames.group;
    if g.right > g.left {
        let old_font = SelectObject(hdc, frames.font as _);
        let text = wide(&format!(" {} ", t(S::MeetNewRecording)));
        let len = (text.len() - 1) as i32; // without the terminating zero
        let mut size: SIZE = std::mem::zeroed();
        GetTextExtentPoint32W(hdc, text.as_ptr(), len, &mut size);
        SetBkColor(hdc, back);
        SetTextColor(hdc, GetSysColor(COLOR_WINDOWTEXT));
        let pad = (8.0 * settings::dpi_scale()).round() as i32;
        TextOutW(hdc, g.left + pad, g.top - size.cy / 2, text.as_ptr(), len);
        SelectObject(hdc, old_font);
    }
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(pen as _);
}

unsafe extern "system" fn meetings_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wparam as HDC;
            let ctl = lparam as HWND;
            let colour = match GetDlgCtrlID(ctl) {
                ID_STATUS => STATUS_COLOR.with(Cell::get),
                ID_MUTED => COL_MUTED,
                _ => GetSysColor(COLOR_WINDOWTEXT),
            };
            SetTextColor(hdc, colour);
            SetBkColor(hdc, GetSysColor(COLOR_WINDOW));
            GetSysColorBrush(COLOR_WINDOW) as LRESULT
        }
        WM_SIZE => {
            with_app(|app| app.layout_meetings());
            0
        }
        WM_GETMINMAXINFO => {
            // The smallest client area the layout is made for, plus the frame.
            let info = &mut *(lparam as *mut MINMAXINFO);
            let scale = settings::dpi_scale();
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: (MIN_CLIENT_W as f32 * scale).ceil() as i32,
                bottom: (MIN_CLIENT_H as f32 * scale).ceil() as i32,
            };
            AdjustWindowRectEx(&mut rc, GetWindowLongW(hwnd, GWL_STYLE) as u32, 0, GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
            info.ptMinTrackSize.x = rc.right - rc.left;
            info.ptMinTrackSize.y = rc.bottom - rc.top;
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_frames(hdc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as i32;
            let code = ((wparam >> 16) & 0xFFFF) as u32;
            on_command(hwnd, id, code);
            0
        }
        WM_NOTIFY => on_notify(hwnd, &*(lparam as *const NMHDR), lparam),
        WM_TIMER => {
            match wparam {
                TIMER_TICK => {
                    with_app(|app| app.tick_meetings());
                }
                TIMER_SEARCH => {
                    KillTimer(hwnd, TIMER_SEARCH);
                    with_app(|app| app.refresh_list());
                }
                _ => {}
            }
            0
        }
        WM_MODELS => {
            let popup = with_app(|app| app.on_models()).flatten();
            show(hwnd, popup);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_TICK);
            KillTimer(hwnd, TIMER_SEARCH);
            HWND_NOW.with(|c| c.set(std::ptr::null_mut()));
            if with_app(|app| app.meetings = None).is_some() {
                trim_working_set();
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn on_notify(hwnd: HWND, hdr: &NMHDR, lparam: LPARAM) -> LRESULT {
    match (hdr.idFrom as i32, hdr.code) {
        (ID_LIST, LVN_GETDISPINFOW) => {
            let info = &mut *(lparam as *mut NMLVDISPINFOW);
            if info.item.mask & LVIF_TEXT != 0 && !info.item.pszText.is_null() && info.item.cchTextMax > 0 {
                let text = with_app(|app| cell_text(app, info.item.iItem as usize, info.item.iSubItem)).unwrap_or_default();
                let field = std::slice::from_raw_parts_mut(info.item.pszText, info.item.cchTextMax as usize);
                win::copy_to_field(field, &text);
            }
            0
        }
        (ID_LIST, LVN_ITEMCHANGED) => {
            let nm = &*(lparam as *const NMLISTVIEW);
            if nm.uChanged & LVIF_STATE != 0 && (nm.uNewState ^ nm.uOldState) & LVIS_SELECTED != 0 {
                let index = SendMessageW(hdr.hwndFrom, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                with_app(|app| app.on_select(usize::try_from(index).ok()));
            }
            0
        }
        (ID_LIST, LVN_COLUMNCLICK) => {
            let nm = &*(lparam as *const NMLISTVIEW);
            with_app(|app| app.on_sort(nm.iSubItem as usize));
            0
        }
        (ID_LIST, NM_DBLCLK) => {
            with_app(|app| {
                if let Some(rec) = app.selected_rec() {
                    win::shell_open(&rec.audio_path().display().to_string());
                }
            });
            0
        }
        (ID_FROM | ID_TO, DTN_DATETIMECHANGE) => {
            with_app(|app| app.refresh_list());
            0
        }
        (ID_TABS, TCN_SELCHANGE) => {
            with_app(|app| {
                let tab = SendMessageW(hdr.hwndFrom, TCM_GETCURSEL, 0, 0).max(0) as usize;
                app.show_meeting_tab(tab);
            });
            0
        }
        _ => DefWindowProcW(hwnd, WM_NOTIFY, hdr.idFrom, lparam),
    }
}

fn on_command(hwnd: HWND, id: i32, code: u32) {
    const CLICK: u32 = BN_CLICKED;
    const SELCHANGE: u32 = CBN_SELCHANGE;
    const CHANGE: u32 = EN_CHANGE;
    let popup = match (id, code) {
        (IDCANCEL, _) => {
            unsafe { DestroyWindow(hwnd) };
            None
        }
        (ID_REC_BUTTON, CLICK) => with_app(|app| app.toggle_recording()).flatten(),
        (ID_MIC_CHECK, CLICK) | (ID_MIC, SELCHANGE) | (ID_SPEAKER, SELCHANGE) | (ID_TR_MODEL, SELCHANGE) | (ID_SUM_LANG, SELCHANGE)
        | (ID_SUM_MODEL, SELCHANGE) => {
            with_app(|app| app.store_meeting_choices());
            None
        }
        (ID_RESCAN, CLICK) => {
            with_app(|app| {
                app.load_meeting_values();
                app.sync_recording_controls();
            });
            None
        }
        (ID_SEARCH, CHANGE) => {
            unsafe { SetTimer(hwnd, TIMER_SEARCH, 250, None) };
            None
        }
        (ID_TODAY | ID_WEEK | ID_MONTH | ID_ALL, CLICK) => {
            with_app(|app| app.on_quick_dates(id));
            None
        }
        (ID_SAVE_NAME, CLICK) => with_app(|app| app.save_name()).flatten(),
        (ID_PLAY, CLICK) => with_app(|app| {
            let rec = app.selected_rec()?;
            let path = rec.audio_path();
            (!win::shell_open(&path.display().to_string()))
                .then(|| Popup::Warn(tf(S::ErrOpenFailed, &[("detail", &path.display().to_string())])))
        })
        .flatten(),
        (ID_FOLDER, CLICK) => {
            with_app(|app| {
                if let Some(rec) = app.selected_rec() {
                    win::show_in_folder(&rec.audio_path());
                }
            });
            None
        }
        (ID_EXPORT, CLICK) => export_audio(hwnd),
        (ID_DELETE, CLICK) => delete(hwnd),
        (ID_TR_START, CLICK) => {
            let rec = with_app(|app| app.selected_rec()).flatten();
            match rec {
                Some(r) if r.is_transcribed() && !win::confirm(hwnd, t(S::ConfirmRetranscribe)) => None,
                Some(_) => with_app(|app| app.start_transcription()).flatten(),
                None => None,
            }
        }
        (ID_SUM_START, CLICK) => {
            let rec = with_app(|app| app.selected_rec()).flatten();
            match rec {
                Some(r) if r.is_summarized() && !win::confirm(hwnd, t(S::ConfirmResummarize)) => None,
                Some(_) => with_app(|app| app.start_summary()).flatten(),
                None => None,
            }
        }
        (ID_SUM_REFRESH, CLICK) => {
            with_app(|app| app.fetch_models());
            None
        }
        (ID_CANCEL, CLICK) => {
            with_app(|app| app.cancel_job());
            None
        }
        (ID_COPY, CLICK) => {
            with_app(|app| {
                if let Some(w) = &app.meetings {
                    win::copy_to_clipboard(hwnd, &w.shown.text);
                }
            });
            None
        }
        (ID_SAVE_AS, CLICK) => save_text(hwnd),
        _ => None,
    };
    show(hwnd, popup);
}

fn export_audio(hwnd: HWND) -> Option<Popup> {
    let rec = with_app(|app| app.selected_rec()).flatten()?;
    let name = format!("{}.wav", display_name(&rec));
    let target = win::save_dialog(hwnd, &name, &[(t(S::FileWav), "*.wav"), (t(S::FileAll), "*.*")], "wav")?;
    std::fs::copy(rec.audio_path(), &target)
        .err()
        .map(|e| Popup::Warn(tf(S::ErrSaveFailed, &[("detail", &e.to_string())])))
}

fn save_text(hwnd: HWND) -> Option<Popup> {
    let (rec, kind, text) = with_app(|app| {
        let rec = app.selected_rec()?;
        let text = app.meetings.as_ref()?.shown.text.clone();
        Some((rec, app.current_tab_kind(), text))
    })
    .flatten()?;
    let (what, ext) = match kind {
        Kind::Transcribe => (t(S::FileTranscript), "txt"),
        Kind::Summarize => (t(S::FileSummary), "md"),
    };
    let name = format!("{} - {what}.{ext}", display_name(&rec));
    let pattern = format!("*.{ext}");
    let target = win::save_dialog(hwnd, &name, &[(t(S::FileText), &pattern), (t(S::FileAll), "*.*")], ext)?;
    std::fs::write(&target, win::crlf(&text))
        .err()
        .map(|e| Popup::Warn(tf(S::ErrSaveFailed, &[("detail", &e.to_string())])))
}

fn delete(hwnd: HWND) -> Option<Popup> {
    let (rec, busy) = with_app(|app| {
        let rec = app.selected_rec()?;
        let busy = app.is_busy(&rec);
        Some((rec, busy))
    })
    .flatten()?;
    if busy {
        return Some(Popup::Warn(t(S::ErrBusyDelete).into()));
    }
    if !win::confirm(hwnd, &tf(S::ConfirmDelete, &[("name", &display_name(&rec))])) {
        return None;
    }
    with_app(|app| app.delete_selected()).flatten()
}
