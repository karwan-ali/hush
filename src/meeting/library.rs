//! The recording library: an SQLite index plus one folder per recording.
//!
//! ```text
//!   <data dir>/
//!     library.sqlite3
//!     recordings/
//!       2026-09-30_140512/
//!         2026-09-30_140512.wav   the recording, named after when it started
//!         transcript.txt     written when a transcription finishes
//!         summary.md         written when a summary finishes
//! ```
//!
//! This is the layout and schema the Python Meeting Summarizer used, so its
//! recordings show up here unchanged. It named every recording `audio.wav`;
//! such files are still found and played, but new ones carry the start time. The database is the source of truth for
//! names, transcripts and summaries (so they can be searched); the .txt and
//! .md files are plain copies for anyone who wants to open them outside the
//! app. Folder paths are stored relative to the data dir, so the whole folder
//! can be moved or restored from a backup.
//!
//! Each call opens its own connection. That keeps the library safe to use
//! from the recorder, the background jobs and the UI at once, and SQLite
//! serialises the writes.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{params, Connection, OptionalExtension, Row};

use super::date::{Date, DateTime};

/// The file name recordings made before they were named by time used.
pub const LEGACY_AUDIO_NAME: &str = "audio.wav";
pub const TRANSCRIPT_NAME: &str = "transcript.txt";
pub const SUMMARY_NAME: &str = "summary.md";

pub const STATUS_RECORDING: &str = "recording";
pub const STATUS_READY: &str = "ready";
pub const STATUS_FAILED: &str = "failed";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS recordings (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    label               TEXT NOT NULL DEFAULT '',
    created_at          TEXT NOT NULL,
    duration            REAL NOT NULL DEFAULT 0,
    device              TEXT NOT NULL DEFAULT '',
    folder              TEXT NOT NULL UNIQUE,
    status              TEXT NOT NULL,
    transcript          TEXT,
    transcript_language TEXT,
    transcribed_at      TEXT,
    summary             TEXT,
    summary_model       TEXT,
    summarized_at       TEXT
);
CREATE INDEX IF NOT EXISTS recordings_created ON recordings (created_at);
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Label,
    Created,
    Duration,
    Transcribed,
    Summarized,
}

impl SortKey {
    /// A fixed SQL expression per key, so ORDER BY never contains user input.
    fn sql(self) -> &'static str {
        match self {
            SortKey::Label => "label COLLATE swedish",
            SortKey::Created => "created_at",
            SortKey::Duration => "duration",
            SortKey::Transcribed => "(transcript IS NOT NULL)",
            SortKey::Summarized => "(summary IS NOT NULL)",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recording {
    pub id: i64,
    pub label: String,
    pub created_at: String,
    pub duration: f64,
    pub device: String,
    pub folder: String,
    pub status: String,
    pub transcript: Option<String>,
    pub transcript_language: Option<String>,
    pub summary: Option<String>,
    pub summary_model: Option<String>,
    pub path: PathBuf,
}

impl Recording {
    /// The recording's sound file: `<folder>.wav`, where the folder is named
    /// after the start time (2026-09-30_140512.wav). A recording from before
    /// that has `audio.wav` instead.
    pub fn audio_path(&self) -> PathBuf {
        let named = self.path.join(format!("{}.wav", self.folder));
        let legacy = self.path.join(LEGACY_AUDIO_NAME);
        if !named.exists() && legacy.exists() {
            legacy
        } else {
            named
        }
    }
    pub fn is_transcribed(&self) -> bool {
        self.transcript.is_some()
    }
    pub fn is_summarized(&self) -> bool {
        self.summary.is_some()
    }
    pub fn is_recording(&self) -> bool {
        self.status == STATUS_RECORDING
    }
    pub fn created(&self) -> Option<DateTime> {
        DateTime::parse(&self.created_at)
    }
}

pub type Result<T> = std::result::Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone)]
pub struct Library {
    pub root: PathBuf,
    db_path: PathBuf,
}

#[derive(Default, Clone)]
pub struct Filter {
    pub text: String,
    pub from: Option<Date>,
    pub to: Option<Date>,
}

impl Library {
    pub fn open(root: &Path) -> Result<Library> {
        std::fs::create_dir_all(root.join("recordings")).map_err(err)?;
        let lib = Library { root: root.to_path_buf(), db_path: root.join("library.sqlite3") };
        lib.connect()?.execute_batch(SCHEMA).map_err(err)?;
        Ok(lib)
    }

    fn connect(&self) -> Result<Connection> {
        let con = Connection::open(&self.db_path).map_err(err)?;
        con.busy_timeout(std::time::Duration::from_secs(10)).map_err(err)?;
        // SQLite's own LIKE only folds ASCII case, so "möte" would miss "Möte".
        con.create_scalar_function("fold", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
            Ok(match ctx.get::<Option<String>>(0)? {
                Some(s) => Value::Text(fold(&s)),
                None => Value::Null,
            })
        })
        .map_err(err)?;
        con.create_collation("swedish", compare_names).map_err(err)?;
        Ok(con)
    }

    fn row(&self, r: &Row) -> rusqlite::Result<Recording> {
        let folder: String = r.get("folder")?;
        Ok(Recording {
            id: r.get("id")?,
            label: r.get("label")?,
            created_at: r.get("created_at")?,
            duration: r.get("duration")?,
            device: r.get("device")?,
            path: self.root.join("recordings").join(&folder),
            folder,
            status: r.get("status")?,
            transcript: r.get("transcript")?,
            transcript_language: r.get("transcript_language")?,
            summary: r.get("summary")?,
            summary_model: r.get("summary_model")?,
        })
    }

    // -------------------------------------------------------------- creating

    /// Reserve a folder and a row for a recording that is about to start.
    pub fn create(&self, label: &str, device: &str, created: DateTime) -> Result<Recording> {
        let base = created.folder_name();
        let recordings = self.root.join("recordings");
        let (mut folder, mut n) = (base.clone(), 1);
        while recordings.join(&folder).exists() {
            n += 1;
            folder = format!("{base}_{n}");
        }
        std::fs::create_dir_all(recordings.join(&folder)).map_err(err)?;
        let con = self.connect()?;
        con.execute(
            "INSERT INTO recordings (label, created_at, device, folder, status) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![clean_label(label), created.iso(), device, folder, STATUS_RECORDING],
        )
        .map_err(err)?;
        let id = con.last_insert_rowid();
        self.get(id)?.ok_or_else(|| "the new recording disappeared".into())
    }

    pub fn finish(&self, id: i64, duration: f64, ok: bool) -> Result<()> {
        let status = if ok { STATUS_READY } else { STATUS_FAILED };
        self.connect()?
            .execute("UPDATE recordings SET duration = ?1, status = ?2 WHERE id = ?3", params![duration, status, id])
            .map_err(err)?;
        Ok(())
    }

    // --------------------------------------------------------------- reading

    pub fn get(&self, id: i64) -> Result<Option<Recording>> {
        self.connect()?
            .query_row("SELECT * FROM recordings WHERE id = ?1", [id], |r| self.row(r))
            .optional()
            .map_err(err)
    }

    /// Recordings matching every given filter. The text matches the name,
    /// transcript and summary, ignoring case; both date ends are inclusive.
    pub fn search(&self, filter: &Filter, sort: SortKey, descending: bool) -> Result<Vec<Recording>> {
        let mut clauses = Vec::new();
        let mut args: Vec<Value> = Vec::new();
        let text = filter.text.trim();
        if !text.is_empty() {
            let pattern = format!("%{}%", escape_like(&fold(text)));
            clauses.push(
                "(fold(label) LIKE ? ESCAPE '\\' OR fold(transcript) LIKE ? ESCAPE '\\' \
                 OR fold(summary) LIKE ? ESCAPE '\\')",
            );
            args.extend(std::iter::repeat_n(Value::Text(pattern), 3));
        }
        if let Some(from) = filter.from {
            clauses.push("created_at >= ?");
            args.push(Value::Text(from.to_string()));
        }
        if let Some(to) = filter.to {
            clauses.push("created_at < ?");
            args.push(Value::Text(to.add_days(1).to_string()));
        }
        let dir = if descending { "DESC" } else { "ASC" };
        let mut sql = String::from("SELECT * FROM recordings");
        if !clauses.is_empty() {
            sql += " WHERE ";
            sql += &clauses.join(" AND ");
        }
        // created_at breaks ties so equal names or lengths keep a stable order.
        sql += &format!(" ORDER BY {} {dir}, created_at {dir}, id {dir}", sort.sql());
        let con = self.connect()?;
        let mut stmt = con.prepare(&sql).map_err(err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| self.row(r))
            .map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(err)?;
        Ok(rows)
    }

    /// Recordings still marked as in progress - left behind by a crash.
    pub fn unfinished(&self) -> Result<Vec<Recording>> {
        let con = self.connect()?;
        let mut stmt = con.prepare("SELECT * FROM recordings WHERE status = ?1").map_err(err)?;
        let rows = stmt
            .query_map([STATUS_RECORDING], |r| self.row(r))
            .map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(err)?;
        Ok(rows)
    }

    // --------------------------------------------------------------- editing

    pub fn rename(&self, id: i64, label: &str) -> Result<()> {
        self.connect()?
            .execute("UPDATE recordings SET label = ?1 WHERE id = ?2", params![clean_label(label), id])
            .map_err(err)?;
        Ok(())
    }

    /// Store a transcript. A summary made from an older transcript is dropped.
    pub fn set_transcript(&self, id: i64, text: &str, language: &str) -> Result<()> {
        let rec = self.get(id)?.ok_or("the recording no longer exists")?;
        self.connect()?
            .execute(
                "UPDATE recordings SET transcript = ?1, transcript_language = ?2, transcribed_at = ?3, \
                 summary = NULL, summary_model = NULL, summarized_at = NULL WHERE id = ?4",
                params![text, language, DateTime::now().iso(), id],
            )
            .map_err(err)?;
        write_text(&rec.path.join(TRANSCRIPT_NAME), text);
        let _ = std::fs::remove_file(rec.path.join(SUMMARY_NAME));
        Ok(())
    }

    pub fn set_summary(&self, id: i64, text: &str, model: &str) -> Result<()> {
        let rec = self.get(id)?.ok_or("the recording no longer exists")?;
        if !rec.is_transcribed() {
            return Err("the recording has no transcript".into());
        }
        self.connect()?
            .execute(
                "UPDATE recordings SET summary = ?1, summary_model = ?2, summarized_at = ?3 WHERE id = ?4",
                params![text, model, DateTime::now().iso(), id],
            )
            .map_err(err)?;
        write_text(&rec.path.join(SUMMARY_NAME), text);
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<bool> {
        let Some(rec) = self.get(id)? else { return Ok(false) };
        self.connect()?.execute("DELETE FROM recordings WHERE id = ?1", [id]).map_err(err)?;
        let _ = std::fs::remove_dir_all(&rec.path);
        Ok(true)
    }
}

/// One line, no surrounding space, a sane length.
pub fn clean_label(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect()
}

fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// Swedish alphabetical order puts å, ä, ö after z; plain code point order
/// would put ä before å. The three characters right after "z" stand in.
fn sort_key(s: &str) -> String {
    fold(s)
        .chars()
        .map(|c| match c {
            'å' => '{',
            'ä' | 'æ' => '|',
            'ö' | 'ø' => '}',
            c => c,
        })
        .collect()
}

fn compare_names(a: &str, b: &str) -> Ordering {
    sort_key(a).cmp(&sort_key(b))
}

fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Windows line endings, so Notepad on older Windows shows the lines.
fn write_text(path: &Path, text: &str) {
    let text = if cfg!(windows) { text.replace("\r\n", "\n").replace('\n', "\r\n") } else { text.to_string() };
    if let Err(e) = std::fs::write(path, text) {
        crate::log_warn!("Could not write {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32, hour: u32) -> DateTime {
        DateTime { date: Date::new(2026, 9, day).unwrap(), hour, minute: 0, second: 0 }
    }

    #[test]
    fn create_search_sort_and_edit() {
        let dir = crate::testutil::temp_dir("library");
        let lib = Library::open(&dir).unwrap();
        let a = lib.create("  Veckomöte \n team ", "Mic", at(10, 9)).unwrap();
        let b = lib.create("Ärendegenomgång", "Mic", at(12, 14)).unwrap();
        let c = lib.create("Avstämning", "", at(12, 14)).unwrap(); // same second as b
        assert_eq!(a.label, "Veckomöte team");
        assert!(a.path.is_dir() && a.is_recording());
        assert_ne!(b.folder, c.folder);
        lib.finish(a.id, 61.5, true).unwrap();
        lib.finish(b.id, 5.0, true).unwrap();
        lib.finish(c.id, 0.0, false).unwrap();

        let all = |sort, desc| lib.search(&Filter::default(), sort, desc).unwrap();
        let labels = |v: Vec<Recording>| v.into_iter().map(|r| r.label).collect::<Vec<_>>();
        assert_eq!(labels(all(SortKey::Created, true))[2], "Veckomöte team");
        assert_eq!(labels(all(SortKey::Label, false)), ["Avstämning", "Veckomöte team", "Ärendegenomgång"]);
        assert_eq!(all(SortKey::Duration, true)[0].id, a.id);

        let find = |text: &str, from, to| {
            let f = Filter { text: text.into(), from, to };
            labels(lib.search(&f, SortKey::Created, false).unwrap())
        };
        assert_eq!(find("VECKOMÖTE", None, None), ["Veckomöte team"]);
        assert_eq!(find("ärende", None, None), ["Ärendegenomgång"]);
        assert_eq!(find("100%", None, None), Vec::<String>::new());
        let d12 = Date::new(2026, 9, 12);
        assert_eq!(find("", d12, d12).len(), 2);
        assert_eq!(find("", None, Date::new(2026, 9, 11)), ["Veckomöte team"]);

        lib.set_summary(a.id, "x", "m").unwrap_err(); // not transcribed yet
        lib.set_transcript(a.id, "[00:00:01] Hej budget", "sv").unwrap();
        lib.set_summary(a.id, "## Sammanfattning", "gemma3:4b").unwrap();
        assert!(a.path.join(SUMMARY_NAME).is_file());
        assert_eq!(find("budget", None, None), ["Veckomöte team"]);
        assert_eq!(all(SortKey::Summarized, true)[0].id, a.id);
        // A new transcript drops the summary made from the old one.
        lib.set_transcript(a.id, "ny text", "en").unwrap();
        let a2 = lib.get(a.id).unwrap().unwrap();
        assert!(a2.is_transcribed() && !a2.is_summarized());
        assert!(!a.path.join(SUMMARY_NAME).exists());

        lib.rename(b.id, "Nytt namn").unwrap();
        assert_eq!(lib.get(b.id).unwrap().unwrap().label, "Nytt namn");
        assert!(lib.unfinished().unwrap().is_empty());
        assert!(lib.delete(c.id).unwrap());
        assert!(!c.path.exists() && lib.get(c.id).unwrap().is_none());
        assert!(!lib.delete(c.id).unwrap());
    }

    #[test]
    fn reads_a_python_era_database() {
        let dir = crate::testutil::temp_dir("library-py");
        let con = Connection::open(dir.join("library.sqlite3")).unwrap();
        con.execute_batch(SCHEMA).unwrap();
        con.execute(
            "INSERT INTO recordings (label, created_at, duration, device, folder, status, transcript) \
             VALUES ('Gammal', '2026-01-02T03:04:05', 12.5, 'Mic', '2026-01-02_030405', 'recording', 'text')",
            [],
        )
        .unwrap();
        drop(con);
        let lib = Library::open(&dir).unwrap();
        let old = lib.unfinished().unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].created().unwrap().display(), "2026-01-02 03:04");
        let folder = dir.join("recordings").join("2026-01-02_030405");
        assert_eq!(old[0].audio_path(), folder.join("2026-01-02_030405.wav"));
        // Its audio.wav is still found.
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("audio.wav"), b"RIFF").unwrap();
        assert_eq!(old[0].audio_path(), folder.join("audio.wav"));
    }

    #[test]
    fn new_recordings_are_named_by_their_start_time() {
        let dir = crate::testutil::temp_dir("library-names");
        let lib = Library::open(&dir).unwrap();
        let at = DateTime::parse("2026-09-30T14:05:12").unwrap();
        let a = lib.create("", "Mic", at).unwrap();
        let b = lib.create("", "Mic", at).unwrap();
        assert_eq!(a.audio_path().file_name().unwrap(), "2026-09-30_140512.wav");
        assert_eq!(b.audio_path().file_name().unwrap(), "2026-09-30_140512_2.wav");
    }
}
