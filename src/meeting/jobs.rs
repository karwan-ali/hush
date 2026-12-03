//! Transcriptions and summaries, run one at a time on a background thread.
//!
//! Nothing here starts on its own: a job exists only because the user pressed
//! a button. Jobs run in the order they were asked for, one at a time, since
//! both the speech model and the language model want the whole machine. The
//! speech model is loaded for each transcription and dropped afterwards, so
//! the app goes back to its small tray footprint once the work is done.
//!
//! The UI polls the jobs; the worker only ever writes them under a mutex.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

use super::library::Library;
use super::summarizer::{self, Ollama, SumError, Think};
use super::transcriber::{self, Engine, Stage, TrError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Transcribe,
    Summarize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

/// What a running job is doing right now, for the status line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Queued,
    Downloading,
    Loading,
    Transcribing,
    Summarizing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobError {
    Transcribe(TrError),
    Summarize(SumError),
    Library(String),
}

/// Why a job was not even queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    StillRecording,
    NotTranscribed,
    NoModel,
    Busy,
}

#[derive(Clone, Debug)]
pub enum Params {
    Transcribe { engine: Engine, language: String },
    Summarize { url: String, model: String, language: String, think: Think, context: u32 },
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: u64,
    pub state: State,
    pub step: Step,
    /// None while there is nothing to measure.
    pub progress: Option<f32>,
    pub error: Option<JobError>,
    /// The summary as it streams in.
    pub partial: String,
    /// Bumped on every change, so the UI can skip redrawing.
    pub version: u64,
}

pub struct Job {
    pub id: u64,
    pub kind: Kind,
    pub rec_id: i64,
    params: Params,
    lib: Library,
    cancel: Arc<AtomicBool>,
    info: Mutex<Snapshot>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Job {
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.info).clone()
    }
    pub fn state(&self) -> State {
        lock(&self.info).state
    }
    pub fn active(&self) -> bool {
        matches!(self.state(), State::Queued | State::Running)
    }
    fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        let mut info = lock(&self.info);
        f(&mut info);
        info.version += 1;
    }
}

/// A job that has just ended, for a notification.
#[derive(Clone, Debug)]
pub struct Finished {
    pub kind: Kind,
    pub rec_id: i64,
    pub state: State,
}

pub struct JobRunner {
    jobs: Mutex<Vec<Arc<Job>>>,
    finished: Mutex<Vec<Finished>>,
    queue: Mutex<Option<Sender<Arc<Job>>>>,
    next_id: AtomicU64,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl JobRunner {
    /// `notify` is called from the worker whenever a job ends.
    pub fn start(notify: Arc<dyn Fn() + Send + Sync>) -> Arc<JobRunner> {
        let (tx, rx) = channel::<Arc<Job>>();
        let runner = Arc::new(JobRunner {
            jobs: Mutex::new(Vec::new()),
            finished: Mutex::new(Vec::new()),
            queue: Mutex::new(Some(tx)),
            next_id: AtomicU64::new(1),
            notify,
        });
        let weak = Arc::downgrade(&runner);
        std::thread::Builder::new()
            .name("meeting-jobs".into())
            .spawn(move || {
                for job in rx {
                    if job.state() != State::Queued {
                        continue; // cancelled while waiting
                    }
                    job.update(|i| i.state = State::Running);
                    let outcome = run(&job);
                    let state = match &outcome {
                        Ok(()) => State::Done,
                        Err(JobError::Transcribe(TrError::Cancelled)) | Err(JobError::Summarize(SumError::Cancelled)) => {
                            State::Cancelled
                        }
                        Err(e) => {
                            crate::log_warn!("Job {} ({:?}) failed: {e:?}", job.id, job.kind);
                            State::Failed
                        }
                    };
                    crate::log_info!("Job {} ({:?}) for recording {} ended: {state:?}", job.id, job.kind, job.rec_id);
                    let runner = weak.upgrade();
                    // Listed as finished before it stops looking active.
                    if let Some(runner) = &runner {
                        lock(&runner.finished).push(Finished { kind: job.kind, rec_id: job.rec_id, state });
                    }
                    job.update(|i| {
                        i.state = state;
                        if let Err(e) = outcome {
                            if state == State::Failed {
                                i.error = Some(e);
                            }
                        } else {
                            i.progress = Some(1.0);
                        }
                    });
                    let Some(runner) = runner else { return };
                    (runner.notify)();
                }
            })
            .expect("spawn the job thread");
        runner
    }

    pub fn transcribe(&self, lib: &Library, rec_id: i64, engine: Engine, language: &str) -> Result<Arc<Job>, Refusal> {
        let rec = self.startable(lib, rec_id)?;
        if rec.is_recording() {
            return Err(Refusal::StillRecording);
        }
        Ok(self.submit(lib, Kind::Transcribe, rec_id, Params::Transcribe { engine, language: language.into() }))
    }

    pub fn summarize(
        &self,
        lib: &Library,
        rec_id: i64,
        url: &str,
        model: &str,
        language: &str,
        think: Think,
        context: u32,
    ) -> Result<Arc<Job>, Refusal> {
        let rec = self.startable(lib, rec_id)?;
        if !rec.is_transcribed() {
            return Err(Refusal::NotTranscribed);
        }
        if model.is_empty() {
            return Err(Refusal::NoModel);
        }
        let params = Params::Summarize { url: url.into(), model: model.into(), language: language.into(), think, context };
        Ok(self.submit(lib, Kind::Summarize, rec_id, params))
    }

    fn startable(&self, lib: &Library, rec_id: i64) -> Result<super::library::Recording, Refusal> {
        let rec = lib.get(rec_id).ok().flatten().ok_or(Refusal::Missing)?;
        if self.active_for(rec_id).is_some() {
            return Err(Refusal::Busy);
        }
        Ok(rec)
    }

    fn submit(&self, lib: &Library, kind: Kind, rec_id: i64, params: Params) -> Arc<Job> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id,
            kind,
            rec_id,
            params,
            lib: lib.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            info: Mutex::new(Snapshot {
                id,
                state: State::Queued,
                step: Step::Queued,
                progress: None,
                error: None,
                partial: String::new(),
                version: 0,
            }),
        });
        {
            let mut jobs = lock(&self.jobs);
            // Finished jobs are only kept so the UI can show how they ended.
            let finished = jobs.iter().filter(|j| !j.active()).count();
            let mut drop_n = finished.saturating_sub(20);
            jobs.retain(|j| {
                if drop_n > 0 && !j.active() {
                    drop_n -= 1;
                    return false;
                }
                true
            });
            jobs.push(job.clone());
        }
        crate::log_info!("Queued job {id}: {kind:?} for recording {rec_id}");
        if let Some(tx) = lock(&self.queue).as_ref() {
            let _ = tx.send(job.clone());
        }
        job
    }

    pub fn active_for(&self, rec_id: i64) -> Option<Arc<Job>> {
        lock(&self.jobs).iter().find(|j| j.rec_id == rec_id && j.active()).cloned()
    }

    pub fn latest_for(&self, rec_id: i64, kind: Kind) -> Option<Arc<Job>> {
        lock(&self.jobs).iter().rev().find(|j| j.rec_id == rec_id && j.kind == kind).cloned()
    }

    pub fn any_active(&self) -> bool {
        lock(&self.jobs).iter().any(|j| j.active())
    }

    pub fn cancel(&self, job: &Job) {
        if job.active() {
            job.cancel.store(true, Ordering::Relaxed);
            job.update(|i| {
                if i.state == State::Queued {
                    i.state = State::Cancelled;
                }
            });
            crate::log_info!("Cancel requested for job {}", job.id);
        }
    }

    pub fn cancel_all(&self) {
        let jobs: Vec<Arc<Job>> = lock(&self.jobs).clone();
        for job in jobs {
            self.cancel(&job);
        }
    }

    pub fn take_finished(&self) -> Vec<Finished> {
        std::mem::take(&mut *lock(&self.finished))
    }

    /// Stop taking work. The worker finishes (or abandons) the current job.
    pub fn shutdown(&self) {
        self.cancel_all();
        lock(&self.queue).take();
    }
}

fn run(job: &Job) -> Result<(), JobError> {
    match &job.params {
        Params::Transcribe { engine, language } => {
            let rec = job.lib.get(job.rec_id).map_err(JobError::Library)?.ok_or_else(|| JobError::Library("missing".into()))?;
            let segments = transcriber::transcribe(
                &rec.audio_path(),
                *engine,
                language,
                &mut |stage| {
                    let step = match stage {
                        Stage::Downloading => Step::Downloading,
                        Stage::Loading => Step::Loading,
                        Stage::Transcribing => Step::Transcribing,
                    };
                    job.update(|i| i.step = step);
                },
                &mut |p| job.update(|i| i.progress = p),
                &job.cancel,
            )
            .map_err(JobError::Transcribe)?;
            let text = transcriber::format_transcript(&segments);
            job.lib.set_transcript(job.rec_id, &text, language).map_err(JobError::Library)
        }
        Params::Summarize { url, model, language, think, context } => {
            let rec = job.lib.get(job.rec_id).map_err(JobError::Library)?.ok_or_else(|| JobError::Library("missing".into()))?;
            let transcript = rec.transcript.unwrap_or_default();
            job.update(|i| {
                i.step = Step::Summarizing;
                i.progress = None;
            });
            let client = Ollama::new(url);
            let summary = summarizer::summarize(
                &client,
                model,
                &transcript,
                language,
                &mut |p| job.update(|i| i.progress = Some(p)),
                &mut |text| job.update(|i| i.partial = text.to_string()),
                &job.cancel,
                *think,
                *context,
            )
            .map_err(JobError::Summarize)?;
            job.lib.set_summary(job.rec_id, &summary, model).map_err(JobError::Library)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::date::DateTime;

    #[test]
    fn refusals_and_failures() {
        let dir = crate::testutil::temp_dir("jobs");
        let lib = Library::open(&dir).unwrap();
        let rec = lib.create("Test", "", DateTime::now()).unwrap();
        let notified = Arc::new(AtomicU64::new(0));
        let n = notified.clone();
        let runner = JobRunner::start(Arc::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(runner.transcribe(&lib, rec.id, Engine::Whisper, "sv").err(), Some(Refusal::StillRecording));
        assert_eq!(runner.transcribe(&lib, 999, Engine::Whisper, "sv").err(), Some(Refusal::Missing));
        assert_eq!(
            runner.summarize(&lib, rec.id, "http://127.0.0.1:9", "m", "sv", Think::Off, 8192).err(),
            Some(Refusal::NotTranscribed)
        );
        lib.finish(rec.id, 1.0, true).unwrap();
        lib.set_transcript(rec.id, "[00:00:00] hej", "sv").unwrap();
        assert_eq!(
            runner.summarize(&lib, rec.id, "http://127.0.0.1:9", "", "sv", Think::Off, 8192).err(),
            Some(Refusal::NoModel)
        );

        // A server that hangs up without answering: the summary fails, and
        // the job stays busy long enough to refuse a second one meanwhile.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(conn);
            }
        });
        let job = runner.summarize(&lib, rec.id, &url, "m", "sv", Think::Off, 8192).unwrap();
        assert_eq!(runner.summarize(&lib, rec.id, "x", "m", "sv", Think::Off, 8192).err(), Some(Refusal::Busy));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while (job.active() || notified.load(Ordering::Relaxed) == 0) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let snap = job.snapshot();
        assert_eq!(snap.state, State::Failed);
        assert!(matches!(snap.error, Some(JobError::Summarize(SumError::Unreachable(_) | SumError::Failed(_)))), "{:?}", snap.error);
        assert_eq!(notified.load(Ordering::Relaxed), 1);
        let done = runner.take_finished();
        assert_eq!((done.len(), done[0].state), (1, State::Failed));
        assert!(runner.latest_for(rec.id, Kind::Summarize).is_some());
        assert!(!runner.any_active());
        runner.shutdown();
    }
}
