use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Days, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};

use crate::utils::DATA_DIR;

const DB_FILENAME: &str = "app.db";
const SCHEMA_VERSION: i64 = 1;
const MAX_HISTORY_PAGE: usize = 100;
const RECENT_LATENCY_LIMIT: i64 = 60;
const ACTIVITY_DAYS: u64 = 30;
/// The revision source of a transcript cleanup saved with its transcription.
const CLEANUP_SOURCE: &str = "cleanup";
/// Whether someone changed a recording's text: its current revision is past
/// the transcription and is not the cleanup saved with it.
const EDITED: &str = "(recordings.current_revision > 0 AND NOT EXISTS (
    SELECT 1 FROM transcript_revisions edited
    WHERE edited.recording_id = recordings.id
      AND edited.revision_no = recordings.current_revision
      AND edited.source = 'cleanup'))";
static DATABASE_CREATION_LOCK: Mutex<()> = Mutex::new(());
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS transcripts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
    duration_ms INTEGER NOT NULL,
    text TEXT NOT NULL,
    audio_path TEXT,
    model TEXT
);
CREATE INDEX IF NOT EXISTS idx_timestamp ON transcripts(timestamp DESC);
CREATE TABLE IF NOT EXISTS failed_transcriptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    duration_ms INTEGER NOT NULL,
    audio_path TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_failed_transcriptions_timestamp
    ON failed_transcriptions(timestamp DESC);
CREATE TABLE IF NOT EXISTS recordings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    duration_ms INTEGER NOT NULL,
    text TEXT NOT NULL DEFAULT '',
    audio_path TEXT,
    model TEXT,
    status TEXT NOT NULL CHECK (status IN ('complete', 'failed')),
    error TEXT,
    current_revision INTEGER NOT NULL DEFAULT 0,
    legacy_transcript_id INTEGER UNIQUE,
    legacy_failed_id INTEGER UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_recordings_timestamp_id
    ON recordings(timestamp DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_recordings_status_timestamp_id
    ON recordings(status, timestamp DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_recordings_audio_path ON recordings(audio_path);
CREATE TABLE IF NOT EXISTS transcript_revisions (
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    revision_no INTEGER NOT NULL,
    text TEXT NOT NULL,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    source TEXT NOT NULL,
    PRIMARY KEY (recording_id, revision_no)
);
CREATE TABLE IF NOT EXISTS transcription_attempts (
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    attempt_no INTEGER NOT NULL,
    started_at DATETIME NOT NULL,
    finished_at DATETIME NOT NULL,
    latency_ms INTEGER,
    status TEXT NOT NULL CHECK (status IN ('complete', 'error')),
    error TEXT,
    model TEXT,
    PRIMARY KEY (recording_id, attempt_no)
);
CREATE INDEX IF NOT EXISTS idx_attempts_finished
    ON transcription_attempts(finished_at DESC, recording_id DESC, attempt_no DESC);
";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Transcript {
    pub id: i64,
    pub timestamp: DateTime<Utc>,
    pub duration_ms: i64,
    pub text: String,
    pub audio_path: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailedTranscription {
    pub id: i64,
    pub timestamp: DateTime<Utc>,
    pub duration_ms: i64,
    pub audio_path: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecordingStatus {
    #[default]
    Complete,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HistoryFilter {
    #[default]
    All,
    Edited,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryCursor {
    pub timestamp: DateTime<Utc>,
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryQuery {
    pub search: Option<String>,
    pub filter: HistoryFilter,
    pub limit: usize,
    pub before: Option<HistoryCursor>,
}

impl Default for HistoryQuery {
    fn default() -> Self {
        Self {
            search: None,
            filter: HistoryFilter::All,
            limit: 50,
            before: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordingSummary {
    pub id: i64,
    pub timestamp: DateTime<Utc>,
    pub duration_ms: i64,
    pub text: String,
    pub audio_path: Option<String>,
    pub model: Option<String>,
    pub status: RecordingStatus,
    pub error: Option<String>,
    pub current_revision: i64,
    pub attempt_count: i64,
    /// Whether the current text is someone's edit or restore rather than the
    /// transcription or its cleanup.
    #[serde(default)]
    pub edited: bool,
}

/// One transcription's words: as the provider heard them, and the cleanup
/// pasted in their place when it changed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transcribed<'a> {
    pub heard: &'a str,
    pub cleaned: Option<&'a str>,
}

impl<'a> Transcribed<'a> {
    /// The text that was pasted, which the recording and the legacy table
    /// keep.
    pub fn pasted(&self) -> &'a str {
        self.cleaned.unwrap_or(self.heard)
    }

    /// The recording's current revision: 0 for the transcription, 1 for its
    /// cleanup.
    fn current_revision(&self) -> i64 {
        i64::from(self.cleaned.is_some())
    }
}

impl<'a> From<&'a str> for Transcribed<'a> {
    fn from(heard: &'a str) -> Self {
        Self {
            heard,
            cleaned: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptRevision {
    pub recording_id: i64,
    pub revision_no: i64,
    pub text: String,
    pub created_at: DateTime<Utc>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptionAttempt {
    pub recording_id: i64,
    pub attempt_no: i64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub latency_ms: Option<i64>,
    pub status: String,
    pub error: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordingDetail {
    pub recording: RecordingSummary,
    pub revisions: Vec<TranscriptRevision>,
    pub attempts: Vec<TranscriptionAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryPage {
    pub recordings: Vec<RecordingSummary>,
    pub next_cursor: Option<HistoryCursor>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailyRecordingCount {
    pub date: NaiveDate,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailyActivity {
    pub date: NaiveDate,
    pub recordings: i64,
    pub words: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelRecordingStats {
    pub model: String,
    pub recordings: i64,
    pub duration_ms: i64,
    pub latency_p95_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatencyStats {
    pub sample_count: usize,
    pub recent_ms: Vec<i64>,
    pub p50_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub p99_ms: Option<i64>,
    pub max_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordingStats {
    pub total_recordings: i64,
    pub successful_recordings: i64,
    pub failed_recordings: i64,
    pub edited_recordings: i64,
    pub total_words: i64,
    pub total_duration_ms: i64,
    pub today_words: i64,
    pub today_duration_ms: i64,
    pub daily_last_7: Vec<DailyRecordingCount>,
    pub daily_last_30: Vec<DailyActivity>,
    pub by_hour: [i64; 24],
    pub average_duration_ms: Option<i64>,
    pub median_duration_ms: Option<i64>,
    pub this_week_words: i64,
    pub last_week_words: i64,
    pub by_model: Vec<ModelRecordingStats>,
    pub latency: LatencyStats,
}

pub struct Db {
    conn: Connection,
    path: PathBuf,
}

fn prepare_database_file(path: &Path) -> Result<()> {
    let _creation = DATABASE_CREATION_LOCK
        .lock()
        .map_err(|_| anyhow!("database creation lock is poisoned"))?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => drop(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to create database file {}", path.display()));
        }
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to secure database file {}", path.display()))
}

impl Db {
    pub fn new() -> Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(&*DATA_DIR)?;
        std::fs::set_permissions(&*DATA_DIR, std::fs::Permissions::from_mode(0o700))?;
        let path = DATA_DIR.join(DB_FILENAME);
        prepare_database_file(&path)?;
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| anyhow!("failed to open database: {e}"))?;

        conn.busy_timeout(std::time::Duration::from_millis(5000))
            .context("failed to configure database busy timeout")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("failed to enable WAL journal mode")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("failed to enable database foreign keys")?;

        let mut db = Self {
            conn,
            path: path.to_path_buf(),
        };
        db.init().context("failed to initialize database schema")?;
        Ok(db)
    }

    fn init(&mut self) -> Result<()> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| anyhow!("failed to start database migration: {e}"))?;
        let version: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            );
        }
        transaction.execute_batch(SCHEMA)?;
        backfill_recordings(&transaction)?;
        if version < SCHEMA_VERSION {
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        transaction
            .commit()
            .map_err(|e| anyhow!("failed to migrate database: {e}"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save_transcript(
        &self,
        duration_ms: i64,
        text: &str,
        audio_path: &str,
        model: &str,
    ) -> Result<()> {
        self.save_transcript_attempt(duration_ms, text, audio_path, model, None)
            .map(|_| ())
    }

    /// Saves a completed transcription. A cleaned one keeps the words as
    /// heard as revision 0 and the cleanup as revision 1, which is current.
    pub fn save_transcript_attempt<'a>(
        &self,
        duration_ms: i64,
        text: impl Into<Transcribed<'a>>,
        audio_path: &str,
        model: &str,
        latency_ms: Option<i64>,
    ) -> Result<i64> {
        let text = text.into();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO transcripts (duration_ms, text, audio_path, model) VALUES (?, ?, ?, ?)",
            params![duration_ms, text.pasted(), audio_path, model],
        )?;
        let legacy_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO recordings
             (duration_ms, text, audio_path, model, status, current_revision, legacy_transcript_id)
             VALUES (?, ?, ?, ?, 'complete', ?, ?)",
            params![
                duration_ms,
                text.pasted(),
                audio_path,
                model,
                text.current_revision(),
                legacy_id
            ],
        )?;
        let recording_id = tx.last_insert_rowid();
        insert_revision(&tx, recording_id, 0, text.heard, "model")?;
        if let Some(cleaned) = text.cleaned {
            insert_revision(&tx, recording_id, 1, cleaned, CLEANUP_SOURCE)?;
        }
        insert_attempt(&tx, recording_id, latency_ms, "complete", None, Some(model))?;
        tx.commit()?;
        Ok(recording_id)
    }

    pub fn save_failed_transcription(&self, duration_ms: i64, audio_path: &str) -> Result<()> {
        self.save_failed_attempt(
            duration_ms,
            Some(audio_path),
            "transcription failed",
            None,
            None,
        )
        .map(|_| ())
    }

    /// Saves a terminal failure. `audio_path` may be absent when capture failed
    /// before the daemon could create a WAV file.
    pub fn save_failed_attempt(
        &self,
        duration_ms: i64,
        audio_path: Option<&str>,
        error: &str,
        model: Option<&str>,
        latency_ms: Option<i64>,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let legacy_id = if let Some(path) = audio_path {
            tx.execute(
                "INSERT OR REPLACE INTO failed_transcriptions (duration_ms, audio_path) VALUES (?, ?)",
                params![duration_ms, path],
            )?;
            Some(tx.last_insert_rowid())
        } else {
            None
        };
        let existing = if let Some(path) = audio_path {
            tx.query_row(
                "SELECT id FROM recordings WHERE audio_path = ? AND status = 'failed'
                 ORDER BY timestamp DESC, id DESC LIMIT 1",
                params![path],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        } else {
            None
        };
        let recording_id = if let Some(id) = existing {
            tx.execute(
                "UPDATE recordings SET duration_ms = ?, error = ?, model = COALESCE(?, model),
                 legacy_failed_id = ? WHERE id = ?",
                params![duration_ms, error, model, legacy_id, id],
            )?;
            id
        } else {
            tx.execute(
                "INSERT INTO recordings
                 (duration_ms, audio_path, model, status, error, current_revision, legacy_failed_id)
                 VALUES (?, ?, ?, 'failed', ?, 0, ?)",
                params![duration_ms, audio_path, model, error, legacy_id],
            )?;
            tx.last_insert_rowid()
        };
        insert_attempt(&tx, recording_id, latency_ms, "error", Some(error), model)?;
        tx.commit()?;
        Ok(recording_id)
    }

    pub fn get_last_failed_transcription(&self) -> Result<Option<FailedTranscription>> {
        self.sync_legacy_writes()?;
        self.conn
            .query_row(
                "SELECT id, timestamp, duration_ms, audio_path FROM recordings
                 WHERE status = 'failed' AND audio_path IS NOT NULL
                 ORDER BY COALESCE(
                              (SELECT MAX(a.finished_at) FROM transcription_attempts a
                               WHERE a.recording_id = recordings.id AND a.status = 'error'),
                              recordings.timestamp
                          ) DESC,
                          COALESCE(legacy_failed_id, id) DESC LIMIT 1",
                [],
                |row| {
                    Ok(FailedTranscription {
                        id: row.get(0)?,
                        timestamp: parse_timestamp(&row.get::<_, String>(1)?)?,
                        duration_ms: row.get(2)?,
                        audio_path: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|e| anyhow!("failed to get last failed transcription: {e}"))
    }

    pub fn save_retried_transcript(
        &self,
        duration_ms: i64,
        text: &str,
        audio_path: &str,
        model: &str,
    ) -> Result<()> {
        self.save_retried_transcript_attempt(duration_ms, text, audio_path, model, None)
            .map(|_| ())
    }

    pub fn save_retried_transcript_attempt<'a>(
        &self,
        duration_ms: i64,
        text: impl Into<Transcribed<'a>>,
        audio_path: &str,
        model: &str,
        latency_ms: Option<i64>,
    ) -> Result<i64> {
        self.complete_retry_attempt(
            None,
            duration_ms,
            text.into(),
            audio_path,
            model,
            latency_ms,
        )
    }

    /// Completes the exact failed recording selected by the GUI/IPC caller.
    pub fn save_retried_recording_attempt<'a>(
        &self,
        recording_id: i64,
        duration_ms: i64,
        text: impl Into<Transcribed<'a>>,
        audio_path: &str,
        model: &str,
        latency_ms: Option<i64>,
    ) -> Result<i64> {
        self.complete_retry_attempt(
            Some(recording_id),
            duration_ms,
            text.into(),
            audio_path,
            model,
            latency_ms,
        )
    }

    fn complete_retry_attempt(
        &self,
        requested_recording_id: Option<i64>,
        duration_ms: i64,
        text: Transcribed<'_>,
        audio_path: &str,
        model: &str,
        latency_ms: Option<i64>,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        // Preserve the legacy insert/delete behavior for CLI callers and old
        // databases. The canonical recording is updated in the same transaction.
        tx.execute(
            "INSERT INTO transcripts (duration_ms, text, audio_path, model) VALUES (?, ?, ?, ?)",
            params![duration_ms, text.pasted(), audio_path, model],
        )?;
        let legacy_id = tx.last_insert_rowid();
        let existing = if let Some(id) = requested_recording_id {
            tx.query_row(
                "SELECT id FROM recordings WHERE id = ? AND status = 'failed' AND audio_path = ?",
                params![id, audio_path],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        } else {
            tx.query_row(
                "SELECT id FROM recordings WHERE audio_path = ? AND status = 'failed'
                 ORDER BY timestamp DESC, id DESC LIMIT 1",
                params![audio_path],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        };
        if requested_recording_id.is_some() && existing.is_none() {
            bail!("selected recording is no longer a failed recording with this audio");
        }
        let recording_id = if let Some(id) = existing {
            tx.execute(
                "UPDATE recordings SET duration_ms = ?, text = ?, model = ?, status = 'complete',
                 error = NULL, current_revision = 0, legacy_transcript_id = ? WHERE id = ?",
                params![duration_ms, text.pasted(), model, legacy_id, id],
            )?;
            id
        } else {
            tx.execute(
                "INSERT INTO recordings
                 (duration_ms, text, audio_path, model, status, current_revision, legacy_transcript_id)
                 VALUES (?, ?, ?, ?, 'complete', 0, ?)",
                params![duration_ms, text.pasted(), audio_path, model, legacy_id],
            )?;
            tx.last_insert_rowid()
        };
        tx.execute(
            "INSERT OR IGNORE INTO transcript_revisions
             (recording_id, revision_no, text, source) VALUES (?, 0, ?, 'model')",
            params![recording_id, text.heard],
        )?;
        if let Some(cleaned) = text.cleaned {
            tx.execute(
                "INSERT INTO transcript_revisions (recording_id, revision_no, text, source)
                 SELECT ?1, COALESCE(MAX(revision_no), -1) + 1, ?2, ?3
                 FROM transcript_revisions WHERE recording_id = ?1",
                params![recording_id, cleaned, CLEANUP_SOURCE],
            )?;
            tx.execute(
                "UPDATE recordings SET current_revision =
                 (SELECT MAX(revision_no) FROM transcript_revisions WHERE recording_id = ?1)
                 WHERE id = ?1",
                params![recording_id],
            )?;
        }
        insert_attempt(&tx, recording_id, latency_ms, "complete", None, Some(model))?;
        tx.execute(
            "DELETE FROM failed_transcriptions WHERE audio_path = ?",
            params![audio_path],
        )?;
        tx.commit()?;
        Ok(recording_id)
    }

    pub fn record_retry_failure(
        &self,
        recording_id: i64,
        error: &str,
        model: &str,
        latency_ms: Option<i64>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if tx.execute(
            "UPDATE recordings SET status = 'failed', error = ?, model = ? WHERE id = ?",
            params![error, model, recording_id],
        )? == 0
        {
            bail!("recording {recording_id} does not exist");
        }
        insert_attempt(
            &tx,
            recording_id,
            latency_ms,
            "error",
            Some(error),
            Some(model),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_last_transcript(&self) -> Result<Option<Transcript>> {
        Ok(self.get_transcripts(1)?.into_iter().next())
    }

    /// Returns the most recent transcripts. A non-positive `limit` returns all.
    pub fn get_transcripts(&self, limit: i64) -> Result<Vec<Transcript>> {
        let mut query = String::from(
            "SELECT id, timestamp, duration_ms, text, audio_path, model FROM transcripts ORDER BY timestamp DESC, id DESC",
        );
        if limit > 0 {
            query.push_str(" LIMIT ?");
        }

        let mut stmt = self
            .conn
            .prepare(&query)
            .map_err(|e| anyhow!("failed to query transcripts: {e}"))?;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Transcript> {
            Ok(Transcript {
                id: row.get(0)?,
                timestamp: parse_timestamp(&row.get::<_, String>(1)?)?,
                duration_ms: row.get(2)?,
                text: row.get(3)?,
                audio_path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                model: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        };

        let rows = if limit > 0 {
            stmt.query_map(params![limit], map_row)
        } else {
            stmt.query_map([], map_row)
        }
        .map_err(|e| anyhow!("failed to query transcripts: {e}"))?;

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| anyhow!("failed to scan transcript: {e}"))
    }

    pub fn get_recording(&self, recording_id: i64) -> Result<Option<RecordingDetail>> {
        self.sync_legacy_writes()?;
        let Some(recording) = self.recording_summary(recording_id)? else {
            return Ok(None);
        };
        let mut revisions = self.conn.prepare(
            "SELECT recording_id, revision_no, text, created_at, source
             FROM transcript_revisions WHERE recording_id = ? ORDER BY revision_no",
        )?;
        let revisions = revisions
            .query_map(params![recording_id], map_revision)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut attempts = self.conn.prepare(
            "SELECT recording_id, attempt_no, started_at, finished_at, latency_ms, status, error, model
             FROM transcription_attempts WHERE recording_id = ? ORDER BY attempt_no",
        )?;
        let attempts = attempts
            .query_map(params![recording_id], map_attempt)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(RecordingDetail {
            recording,
            revisions,
            attempts,
        }))
    }

    pub fn get_history(&self, query: &HistoryQuery) -> Result<HistoryPage> {
        self.sync_legacy_writes()?;
        let limit = query.limit.clamp(1, MAX_HISTORY_PAGE);
        let search = query.search.as_deref().unwrap_or("").trim().to_lowercase();
        let filter = match query.filter {
            HistoryFilter::All => "all",
            HistoryFilter::Edited => "edited",
            HistoryFilter::Failed => "failed",
        };
        let (cursor_timestamp, cursor_id) = query.before.as_ref().map_or((None, None), |cursor| {
            (Some(sql_timestamp(cursor.timestamp)), Some(cursor.id))
        });
        let predicate = format!(
            "(?1 = '' OR lower(text) LIKE '%' || ?1 || '%'
            OR lower(COALESCE(error, '')) LIKE '%' || ?1 || '%')
            AND (?2 = 'all' OR (?2 = 'edited' AND {EDITED})
            OR (?2 = 'failed' AND status = 'failed'))"
        );
        let total = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM recordings WHERE {predicate}"),
            params![search, filter],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT id, timestamp, duration_ms, text, audio_path, model, status, error,
                    current_revision,
                    (SELECT COUNT(*) FROM transcription_attempts a WHERE a.recording_id = recordings.id),
                    {EDITED}
             FROM recordings WHERE {predicate}
               AND (?3 IS NULL OR timestamp < ?3 OR (timestamp = ?3 AND id < ?4))
             ORDER BY timestamp DESC, id DESC LIMIT ?5"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut recordings = stmt
            .query_map(
                params![
                    search,
                    filter,
                    cursor_timestamp,
                    cursor_id,
                    limit as i64 + 1
                ],
                map_recording_summary,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = recordings.len() > limit;
        recordings.truncate(limit);
        let next_cursor = has_more.then(|| {
            let last = recordings
                .last()
                .expect("a page with more rows is nonempty");
            HistoryCursor {
                timestamp: last.timestamp,
                id: last.id,
            }
        });
        Ok(HistoryPage {
            recordings,
            next_cursor,
            total,
        })
    }

    pub fn append_revision(
        &self,
        recording_id: i64,
        expected_revision: i64,
        text: &str,
        source: &str,
    ) -> Result<TranscriptRevision> {
        let tx = self.conn.unchecked_transaction()?;
        let next = expected_revision
            .checked_add(1)
            .ok_or_else(|| anyhow!("revision overflow"))?;
        if tx.execute(
            "UPDATE recordings SET text = ?, current_revision = ?
             WHERE id = ? AND status = 'complete' AND current_revision = ?",
            params![text, next, recording_id, expected_revision],
        )? == 0
        {
            let actual = tx
                .query_row(
                    "SELECT current_revision FROM recordings WHERE id = ?",
                    params![recording_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            match actual {
                Some(actual) => bail!(
                    "revision conflict for recording {recording_id}: expected {expected_revision}, current {actual}"
                ),
                None => bail!("recording {recording_id} does not exist"),
            }
        }
        tx.execute(
            "UPDATE transcripts SET text = ?
             WHERE id = (SELECT legacy_transcript_id FROM recordings WHERE id = ?)",
            params![text, recording_id],
        )?;
        insert_revision(&tx, recording_id, next, text, source)?;
        let revision = tx.query_row(
            "SELECT recording_id, revision_no, text, created_at, source
             FROM transcript_revisions WHERE recording_id = ? AND revision_no = ?",
            params![recording_id, next],
            map_revision,
        )?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn restore_revision(
        &self,
        recording_id: i64,
        revision_no: i64,
        expected_revision: i64,
    ) -> Result<TranscriptRevision> {
        let text = self
            .conn
            .query_row(
                "SELECT text FROM transcript_revisions WHERE recording_id = ? AND revision_no = ?",
                params![recording_id, revision_no],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| {
                anyhow!("revision {revision_no} does not exist for recording {recording_id}")
            })?;
        self.append_revision(recording_id, expected_revision, &text, "restore")
    }

    pub fn get_stats(&self) -> Result<RecordingStats> {
        self.sync_legacy_writes()?;
        let (
            total_recordings,
            successful_recordings,
            failed_recordings,
            edited_recordings,
            total_duration_ms,
        ) = self.conn.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(status = 'complete'), 0),
                        COALESCE(SUM(status = 'failed'), 0), COALESCE(SUM({EDITED}), 0),
                        COALESCE(SUM(CASE WHEN status = 'complete' THEN duration_ms ELSE 0 END), 0)
                 FROM recordings"
            ),
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let texts = self
            .conn
            .prepare("SELECT text FROM recordings WHERE status = 'complete'")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let total_words = texts
            .iter()
            .map(|text| text.split_whitespace().count() as i64)
            .sum();
        let local_today = Local::now().date_naive();
        let today_start = sql_timestamp(first_valid_local_instant(local_today, |naive| {
            Local
                .from_local_datetime(naive)
                .earliest()
                .map(|timestamp| timestamp.with_timezone(&Utc))
        })?);
        let today_rows = self
            .conn
            .prepare(
                "SELECT text, duration_ms FROM recordings
                 WHERE status = 'complete' AND timestamp >= ?",
            )?
            .query_map(params![today_start], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let today_words = today_rows
            .iter()
            .map(|(text, _)| text.split_whitespace().count() as i64)
            .sum();
        let today_duration_ms = today_rows.iter().map(|(_, duration)| duration).sum();
        let today = Local::now().date_naive();
        let start = today.checked_sub_days(Days::new(6)).unwrap_or(today);
        let mut daily_last_7 = (0..7)
            .filter_map(|offset| start.checked_add_days(Days::new(offset)))
            .map(|date| DailyRecordingCount { date, count: 0 })
            .collect::<Vec<_>>();
        let mut days = self.conn.prepare(
            "SELECT date(timestamp, 'localtime'), COUNT(*) FROM recordings
             WHERE status = 'complete' AND date(timestamp, 'localtime') >= ?
             GROUP BY date(timestamp, 'localtime')",
        )?;
        for row in days.query_map(params![start.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })? {
            let (date, count) = row?;
            if let Ok(date) = NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                && let Some(day) = daily_last_7.iter_mut().find(|day| day.date == date)
            {
                day.count = count;
            }
        }
        let daily_last_30 = self.daily_activity(today)?;
        let by_hour = self.recordings_by_local_hour()?;
        let durations = self
            .conn
            .prepare("SELECT duration_ms FROM recordings WHERE status = 'complete'")?
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let average_duration_ms =
            (!durations.is_empty()).then(|| durations.iter().sum::<i64>() / durations.len() as i64);
        let median_duration_ms = percentile(&durations, 0.5);
        let words_in = |days: &[DailyActivity]| days.iter().map(|day| day.words).sum::<i64>();
        let split = daily_last_30.len().saturating_sub(7);
        let this_week_words = words_in(&daily_last_30[split..]);
        let last_week_words = words_in(&daily_last_30[split.saturating_sub(7)..split]);
        let mut models = self.conn.prepare(
            "SELECT COALESCE(NULLIF(model, ''), 'unknown'), COUNT(*), SUM(duration_ms)
             FROM recordings WHERE status = 'complete'
             GROUP BY COALESCE(NULLIF(model, ''), 'unknown') ORDER BY COUNT(*) DESC",
        )?;
        let mut by_model = models
            .query_map([], |row| {
                Ok(ModelRecordingStats {
                    model: row.get(0)?,
                    recordings: row.get(1)?,
                    duration_ms: row.get(2)?,
                    latency_p95_ms: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for model in &mut by_model {
            model.latency_p95_ms = percentile(&self.recent_latencies(Some(&model.model))?, 0.95);
        }
        let recent_ms = self.recent_latencies(None)?;
        let latency = LatencyStats {
            sample_count: recent_ms.len(),
            p50_ms: percentile(&recent_ms, 0.50),
            p95_ms: percentile(&recent_ms, 0.95),
            p99_ms: percentile(&recent_ms, 0.99),
            max_ms: recent_ms.iter().copied().max(),
            recent_ms,
        };
        Ok(RecordingStats {
            total_recordings,
            successful_recordings,
            failed_recordings,
            edited_recordings,
            total_words,
            total_duration_ms,
            today_words,
            today_duration_ms,
            daily_last_7,
            daily_last_30,
            by_hour,
            average_duration_ms,
            median_duration_ms,
            this_week_words,
            last_week_words,
            by_model,
            latency,
        })
    }

    fn daily_activity(&self, today: NaiveDate) -> Result<Vec<DailyActivity>> {
        let start = today
            .checked_sub_days(Days::new(ACTIVITY_DAYS - 1))
            .unwrap_or(today);
        let mut days = (0..ACTIVITY_DAYS)
            .filter_map(|offset| start.checked_add_days(Days::new(offset)))
            .map(|date| DailyActivity {
                date,
                recordings: 0,
                words: 0,
                duration_ms: 0,
            })
            .collect::<Vec<_>>();
        let mut rows = self.conn.prepare(
            "SELECT date(timestamp, 'localtime'), text, duration_ms FROM recordings
             WHERE status = 'complete' AND date(timestamp, 'localtime') >= ?",
        )?;
        for row in rows.query_map(params![start.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })? {
            let (date, text, duration_ms) = row?;
            if let Ok(date) = NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                && let Some(day) = days.iter_mut().find(|day| day.date == date)
            {
                day.recordings += 1;
                day.words += text.split_whitespace().count() as i64;
                day.duration_ms += duration_ms;
            }
        }
        Ok(days)
    }

    fn recordings_by_local_hour(&self) -> Result<[i64; 24]> {
        let mut by_hour = [0; 24];
        let mut rows = self.conn.prepare(
            "SELECT CAST(strftime('%H', timestamp, 'localtime') AS INTEGER), COUNT(*)
             FROM recordings WHERE status = 'complete'
             GROUP BY 1",
        )?;
        for row in rows.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))? {
            let (hour, count) = row?;
            if let Some(bucket) = usize::try_from(hour).ok().and_then(|h| by_hour.get_mut(h)) {
                *bucket = count;
            }
        }
        Ok(by_hour)
    }

    /// Deletes a recording with its revisions, attempts, and the legacy rows
    /// that would otherwise recreate it on the next legacy sync. Returns the
    /// audio path when the recording existed and had one.
    pub fn delete_recording(&self, recording_id: i64) -> Result<Option<PathBuf>> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| anyhow!("failed to start delete transaction: {e}"))?;
        backfill_recordings(&tx)?;
        let Some((audio_path, legacy_transcript_id, legacy_failed_id)) = tx
            .query_row(
                "SELECT audio_path, legacy_transcript_id, legacy_failed_id
                 FROM recordings WHERE id = ?",
                params![recording_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM transcripts WHERE id = ?",
            params![legacy_transcript_id],
        )?;
        tx.execute(
            "DELETE FROM failed_transcriptions WHERE id = ?",
            params![legacy_failed_id],
        )?;
        tx.execute(
            "DELETE FROM transcript_revisions WHERE recording_id = ?",
            params![recording_id],
        )?;
        tx.execute(
            "DELETE FROM transcription_attempts WHERE recording_id = ?",
            params![recording_id],
        )?;
        tx.execute("DELETE FROM recordings WHERE id = ?", params![recording_id])?;
        tx.commit()
            .map_err(|e| anyhow!("failed to delete recording {recording_id}: {e}"))?;
        Ok(audio_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from))
    }

    fn recording_summary(&self, id: i64) -> Result<Option<RecordingSummary>> {
        self.conn.query_row(
            &format!(
                "SELECT id, timestamp, duration_ms, text, audio_path, model, status, error,
                    current_revision,
                    (SELECT COUNT(*) FROM transcription_attempts a WHERE a.recording_id = recordings.id),
                    {EDITED}
             FROM recordings WHERE id = ?"
            ),
            params![id], map_recording_summary,
        ).optional().map_err(Into::into)
    }

    fn recent_latencies(&self, model: Option<&str>) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT latency_ms FROM transcription_attempts
             WHERE status = 'complete' AND latency_ms IS NOT NULL
               AND (?1 IS NULL OR COALESCE(NULLIF(model, ''), 'unknown') = ?1)
             ORDER BY finished_at DESC, recording_id DESC, attempt_no DESC LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![model, RECENT_LATENCY_LIMIT], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Imports rows written by a pre-migration daemon during a rolling upgrade.
    fn sync_legacy_writes(&self) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        backfill_recordings(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn backfill_recordings(tx: &Transaction<'_>) -> Result<()> {
    // A pre-migration daemon uses INSERT OR REPLACE for repeated failures.
    // Relink that new legacy row to the existing canonical recording by path.
    let replaced_failures = {
        let mut stmt = tx.prepare(
            "SELECT f.id, f.duration_ms, f.audio_path
             FROM failed_transcriptions f
             WHERE NOT EXISTS (SELECT 1 FROM recordings r WHERE r.legacy_failed_id = f.id)",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (legacy_id, duration_ms, audio_path) in replaced_failures {
        tx.execute(
            "UPDATE recordings SET legacy_failed_id = ?, duration_ms = ?
             WHERE id = (SELECT id FROM recordings
                         WHERE status = 'failed' AND audio_path = ?
                         ORDER BY timestamp DESC, id DESC LIMIT 1)",
            params![legacy_id, duration_ms, audio_path],
        )?;
    }

    // An old daemon completes retry by inserting a transcript and deleting the
    // failed row. Match it by the retained audio path before generic backfill so
    // one capture remains one canonical recording.
    let legacy_retries = {
        let mut stmt = tx.prepare(
            "SELECT r.id, t.id, t.duration_ms, t.text, t.audio_path, t.model, t.timestamp
             FROM recordings r JOIN transcripts t ON t.audio_path = r.audio_path
             WHERE r.status = 'failed'
               AND NOT EXISTS (SELECT 1 FROM recordings done WHERE done.legacy_transcript_id = t.id)
               AND t.id = (SELECT MAX(candidate.id) FROM transcripts candidate
                           WHERE candidate.audio_path = r.audio_path)",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (recording_id, transcript_id, duration_ms, text, audio_path, model, timestamp) in
        legacy_retries
    {
        tx.execute(
            "UPDATE recordings SET duration_ms = ?, text = ?, audio_path = ?, model = ?,
             status = 'complete', error = NULL, current_revision = 0, legacy_transcript_id = ?
             WHERE id = ?",
            params![
                duration_ms,
                text,
                audio_path,
                model,
                transcript_id,
                recording_id
            ],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO transcript_revisions
             (recording_id, revision_no, text, created_at, source)
             VALUES (?, 0, ?, ?, 'model')",
            params![recording_id, text, timestamp],
        )?;
        tx.execute(
            "INSERT INTO transcription_attempts
             (recording_id, attempt_no, started_at, finished_at, status, model)
             VALUES (?, (SELECT COALESCE(MAX(attempt_no), 0) + 1
                         FROM transcription_attempts WHERE recording_id = ?),
                     ?, ?, 'complete', ?)",
            params![recording_id, recording_id, timestamp, timestamp, model],
        )?;
    }

    tx.execute(
        "INSERT INTO recordings
         (timestamp, duration_ms, text, audio_path, model, status, current_revision, legacy_transcript_id)
         SELECT t.timestamp, t.duration_ms, t.text, t.audio_path, t.model, 'complete', 0, t.id
         FROM transcripts t
         WHERE NOT EXISTS (
             SELECT 1 FROM recordings r WHERE r.legacy_transcript_id = t.id
         )",
        [],
    )?;
    tx.execute(
        "INSERT INTO recordings
         (timestamp, duration_ms, text, audio_path, status, error, current_revision, legacy_failed_id)
         SELECT f.timestamp, f.duration_ms, '', f.audio_path, 'failed', 'transcription failed', 0, f.id
         FROM failed_transcriptions f
         WHERE NOT EXISTS (
             SELECT 1 FROM recordings r WHERE r.legacy_failed_id = f.id
         )",
        [],
    )?;
    tx.execute(
        "INSERT INTO transcript_revisions (recording_id, revision_no, text, created_at, source)
         SELECT r.id, 0, r.text, r.timestamp, 'model' FROM recordings r
         WHERE r.status = 'complete'
           AND NOT EXISTS (
               SELECT 1 FROM transcript_revisions revisions
               WHERE revisions.recording_id = r.id AND revisions.revision_no = 0
           )",
        [],
    )?;
    tx.execute(
        "INSERT INTO transcription_attempts
         (recording_id, attempt_no, started_at, finished_at, status, error, model)
         SELECT r.id, 1, r.timestamp, r.timestamp,
                CASE r.status WHEN 'complete' THEN 'complete' ELSE 'error' END,
                r.error, r.model FROM recordings r
         WHERE NOT EXISTS (
             SELECT 1 FROM transcription_attempts attempts
             WHERE attempts.recording_id = r.id
         )",
        [],
    )?;
    Ok(())
}

fn insert_revision(
    tx: &Transaction<'_>,
    recording_id: i64,
    revision_no: i64,
    text: &str,
    source: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO transcript_revisions (recording_id, revision_no, text, source) VALUES (?, ?, ?, ?)",
        params![recording_id, revision_no, text, source],
    )?;
    Ok(())
}

fn insert_attempt(
    tx: &Transaction<'_>,
    recording_id: i64,
    latency_ms: Option<i64>,
    status: &str,
    error: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let finished_at = Utc::now();
    let started_at = latency_ms
        .and_then(|millis| {
            finished_at.checked_sub_signed(ChronoDuration::milliseconds(millis.max(0)))
        })
        .unwrap_or(finished_at);
    tx.execute(
        "INSERT INTO transcription_attempts
         (recording_id, attempt_no, started_at, finished_at, latency_ms, status, error, model)
         VALUES (?, (SELECT COALESCE(MAX(attempt_no), 0) + 1 FROM transcription_attempts WHERE recording_id = ?),
                 ?, ?, ?, ?, ?, ?)",
        params![
            recording_id, recording_id, sql_timestamp(started_at), sql_timestamp(finished_at),
            latency_ms, status, error, model
        ],
    )?;
    Ok(())
}

fn map_recording_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecordingSummary> {
    let status = match row.get::<_, String>(6)?.as_str() {
        "complete" => RecordingStatus::Complete,
        "failed" => RecordingStatus::Failed,
        other => {
            return Err(invalid_data(
                6,
                format!("invalid recording status: {other}"),
            ));
        }
    };
    Ok(RecordingSummary {
        id: row.get(0)?,
        timestamp: parse_timestamp(&row.get::<_, String>(1)?)?,
        duration_ms: row.get(2)?,
        text: row.get(3)?,
        audio_path: row.get(4)?,
        model: row.get(5)?,
        status,
        error: row.get(7)?,
        current_revision: row.get(8)?,
        attempt_count: row.get(9)?,
        edited: row.get(10)?,
    })
}

fn map_revision(row: &rusqlite::Row<'_>) -> rusqlite::Result<TranscriptRevision> {
    Ok(TranscriptRevision {
        recording_id: row.get(0)?,
        revision_no: row.get(1)?,
        text: row.get(2)?,
        created_at: parse_timestamp(&row.get::<_, String>(3)?)?,
        source: row.get(4)?,
    })
}

fn map_attempt(row: &rusqlite::Row<'_>) -> rusqlite::Result<TranscriptionAttempt> {
    Ok(TranscriptionAttempt {
        recording_id: row.get(0)?,
        attempt_no: row.get(1)?,
        started_at: parse_timestamp(&row.get::<_, String>(2)?)?,
        finished_at: parse_timestamp(&row.get::<_, String>(3)?)?,
        latency_ms: row.get(4)?,
        status: row.get(5)?,
        error: row.get(6)?,
        model: row.get(7)?,
    })
}

fn percentile(values: &[i64], fraction: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted
        .get(((sorted.len() - 1) as f64 * fraction).ceil() as usize)
        .copied()
}

fn sql_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.format("%Y-%m-%d %H:%M:%S%.f").to_string()
}

fn first_valid_local_instant(
    date: NaiveDate,
    mut resolve: impl FnMut(&NaiveDateTime) -> Option<DateTime<Utc>>,
) -> Result<DateTime<Utc>> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("invalid local date {date}"))?;
    for seconds in 0..86_400 {
        let local = midnight
            .checked_add_signed(ChronoDuration::seconds(seconds))
            .ok_or_else(|| anyhow!("local date {date} is out of range"))?;
        if let Some(timestamp) = resolve(&local) {
            return Ok(timestamp);
        }
    }
    bail!("local date {date} has no valid time")
}

fn invalid_data(column: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        std::io::Error::new(std::io::ErrorKind::InvalidData, message).into(),
    )
}

/// SQLite stores `CURRENT_TIMESTAMP` as `YYYY-MM-DD HH:MM:SS` in UTC.
fn parse_timestamp(raw: &str) -> rusqlite::Result<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Ok(naive.and_utc());
        }
    }
    Err(invalid_data(
        1,
        format!("invalid transcript timestamp: {raw:?}"),
    ))
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    use chrono::Timelike;

    use super::*;

    #[test]
    fn round_trips_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();

        assert!(db.get_last_transcript().unwrap().is_none());

        db.save_transcript(1500, "hello world", "/tmp/a.wav", "whisper-1")
            .unwrap();
        db.save_transcript(2500, "second", "/tmp/b.wav", "whisper-1")
            .unwrap();
        db.conn
            .execute(
                "UPDATE transcripts SET timestamp = ?",
                params!["2026-01-01 00:00:00"],
            )
            .unwrap();

        let all = db.get_transcripts(-1).unwrap();
        assert_eq!(all.len(), 2);

        let one = db.get_transcripts(1).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].text, "second");
        assert_eq!(one[0].model, "whisper-1");

        let last = db.get_last_transcript().unwrap().unwrap();
        assert_eq!(last.id, one[0].id);
    }

    #[test]
    fn rejects_malformed_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.conn
            .execute(
                "INSERT INTO transcripts (timestamp, duration_ms, text) VALUES (?, ?, ?)",
                params!["not-a-timestamp", 1, "bad row"],
            )
            .unwrap();

        let err = db.get_transcripts(1).unwrap_err().to_string();
        assert!(err.contains("failed to scan transcript"));
    }

    #[test]
    fn failed_transcriptions_persist_and_use_stable_latest_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        {
            let db = Db::open(&path).unwrap();
            assert!(db.get_last_failed_transcription().unwrap().is_none());
            db.save_failed_transcription(1_500, "/tmp/first.wav")
                .unwrap();
            db.save_failed_transcription(2_500, "/tmp/second.wav")
                .unwrap();
            db.conn
                .execute(
                    "UPDATE failed_transcriptions SET timestamp = ?",
                    params!["2026-01-01 00:00:00"],
                )
                .unwrap();
            let latest = db.get_last_failed_transcription().unwrap().unwrap();
            assert_eq!(latest.audio_path, "/tmp/second.wav");
        }

        let reopened = Db::open(&path).unwrap();
        let latest = reopened.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(latest.audio_path, "/tmp/second.wav");
        assert_eq!(latest.duration_ms, 2_500);
    }

    #[test]
    fn last_failed_lookup_imports_legacy_write_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let db = Db::open(&path).unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute(
                "INSERT INTO failed_transcriptions (duration_ms, audio_path) VALUES (?, ?)",
                params![1_750, "/tmp/late-failure.wav"],
            )
            .unwrap();

        let failed = db.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(failed.duration_ms, 1_750);
        assert_eq!(failed.audio_path, "/tmp/late-failure.wav");
    }

    #[test]
    fn failed_transcription_upsert_keeps_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_failed_transcription(1_500, "/tmp/retry.wav")
            .unwrap();
        db.save_failed_transcription(3_000, "/tmp/retry.wav")
            .unwrap();

        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM failed_transcriptions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        let failed = db.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(failed.duration_ms, 3_000);
    }

    #[test]
    fn resaving_failed_transcription_makes_it_latest() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_failed_transcription(1_500, "/tmp/first.wav")
            .unwrap();
        db.save_failed_transcription(2_500, "/tmp/second.wav")
            .unwrap();
        db.save_failed_transcription(3_000, "/tmp/first.wav")
            .unwrap();

        let latest = db.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(latest.audio_path, "/tmp/first.wav");
        assert_eq!(latest.duration_ms, 3_000);
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM failed_transcriptions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn failed_retry_becomes_the_latest_retry_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let first = db
            .save_failed_attempt(
                1_500,
                Some("/tmp/first.wav"),
                "first failure",
                Some("m"),
                Some(100),
            )
            .unwrap();
        db.save_failed_attempt(
            2_500,
            Some("/tmp/second.wav"),
            "second failure",
            Some("m"),
            Some(200),
        )
        .unwrap();

        db.record_retry_failure(first, "first failed again", "m", Some(300))
            .unwrap();

        let latest = db.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(latest.id, first);
        assert_eq!(latest.audio_path, "/tmp/first.wav");
    }

    #[test]
    fn retry_saves_transcript_and_removes_only_matching_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_failed_transcription(1_500, "/tmp/retry.wav")
            .unwrap();
        db.save_failed_transcription(2_500, "/tmp/other.wav")
            .unwrap();

        db.save_retried_transcript(
            1_500,
            "recovered text",
            "/tmp/retry.wav",
            "gpt-4o-transcribe",
        )
        .unwrap();

        let transcripts = db.get_transcripts(-1).unwrap();
        assert_eq!(transcripts.len(), 1);
        assert_eq!(transcripts[0].text, "recovered text");
        assert_eq!(transcripts[0].audio_path, "/tmp/retry.wav");

        let remaining: Vec<String> = db
            .conn
            .prepare("SELECT audio_path FROM failed_transcriptions ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(remaining, vec!["/tmp/other.wav"]);
    }

    #[test]
    fn failed_retry_keeps_pending_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_failed_transcription(1_500, "/tmp/retry.wav")
            .unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_transcript
                 BEFORE INSERT ON transcripts
                 BEGIN
                     SELECT RAISE(ABORT, 'forced insert failure');
                 END;",
            )
            .unwrap();

        assert!(
            db.save_retried_transcript(
                1_500,
                "recovered text",
                "/tmp/retry.wav",
                "gpt-4o-transcribe",
            )
            .is_err()
        );
        assert!(db.get_transcripts(-1).unwrap().is_empty());
        let pending = db.get_last_failed_transcription().unwrap().unwrap();
        assert_eq!(pending.audio_path, "/tmp/retry.wav");
    }

    #[test]
    fn migration_is_idempotent_and_backfills_revision_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE transcripts (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                 duration_ms INTEGER NOT NULL, text TEXT NOT NULL,
                 audio_path TEXT, model TEXT
             );
             CREATE TABLE failed_transcriptions (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 duration_ms INTEGER NOT NULL,
                 audio_path TEXT NOT NULL UNIQUE
             );",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO transcripts (timestamp, duration_ms, text, audio_path, model)
             VALUES ('2026-01-01 01:02:03', 1000, 'old text', '/tmp/old.wav', 'old-model')",
                [],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO failed_transcriptions (timestamp, duration_ms, audio_path)
             VALUES ('2026-01-02 01:02:03', 2000, '/tmp/fail.wav')",
                [],
            )
            .unwrap();
        drop(legacy);

        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let page = db.get_history(&HistoryQuery::default()).unwrap();
            assert_eq!(page.total, 2);
            let completed = page
                .recordings
                .iter()
                .find(|row| row.status == RecordingStatus::Complete)
                .unwrap();
            let detail = db.get_recording(completed.id).unwrap().unwrap();
            assert_eq!(detail.revisions.len(), 1);
            assert_eq!(detail.revisions[0].revision_no, 0);
            assert_eq!(detail.revisions[0].text, "old text");
            assert_eq!(detail.attempts.len(), 1);
        }
    }

    #[test]
    fn rejects_newer_schema_and_imports_legacy_writes_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let db = Db::open(&path).unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute(
                "INSERT INTO transcripts (duration_ms, text, audio_path, model)
             VALUES (1000, 'written by old daemon', '/tmp/late.wav', 'old')",
                [],
            )
            .unwrap();
        assert_eq!(db.get_history(&HistoryQuery::default()).unwrap().total, 1);
        drop(db);
        legacy
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(legacy);
        let error = Db::open(&path).err().unwrap();
        assert!(format!("{error:#}").contains("newer than supported"));
    }

    #[test]
    fn rolling_upgrade_reconciles_old_daemon_retry_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let db = Db::open(&path).unwrap();
        db.save_failed_transcription(1000, "/tmp/rolling.wav")
            .unwrap();
        let failed = db.get_history(&HistoryQuery::default()).unwrap().recordings[0].clone();
        let captured_at = failed.timestamp;

        let legacy = Connection::open(&path).unwrap();
        let tx = legacy.unchecked_transaction().unwrap();
        tx.execute(
            "INSERT INTO transcripts (duration_ms, text, audio_path, model)
             VALUES (1000, 'old daemon recovered', '/tmp/rolling.wav', 'old')",
            [],
        )
        .unwrap();
        tx.execute(
            "DELETE FROM failed_transcriptions WHERE audio_path = '/tmp/rolling.wav'",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(legacy);

        let page = db.get_history(&HistoryQuery::default()).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.recordings[0].id, failed.id);
        assert_eq!(page.recordings[0].timestamp, captured_at);
        assert_eq!(page.recordings[0].status, RecordingStatus::Complete);
        assert_eq!(page.recordings[0].text, "old daemon recovered");
        let detail = db.get_recording(failed.id).unwrap().unwrap();
        assert_eq!(detail.attempts.len(), 2);
    }

    #[test]
    fn repeated_read_reconciliation_does_not_consume_recording_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let first = db
            .save_transcript_attempt(1000, "first", "/tmp/first.wav", "m", Some(10))
            .unwrap();
        for _ in 0..20 {
            db.get_history(&HistoryQuery::default()).unwrap();
            db.get_stats().unwrap();
        }
        let second = db
            .save_transcript_attempt(1000, "second", "/tmp/second.wav", "m", Some(10))
            .unwrap();
        assert_eq!(second, first + 1);
    }

    #[test]
    fn retry_preserves_identity_timestamp_and_attempt_latencies() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let id = db
            .save_failed_attempt(
                1000,
                Some("/tmp/fail.wav"),
                "timeout",
                Some("m1"),
                Some(2100),
            )
            .unwrap();
        let captured_at = db.get_recording(id).unwrap().unwrap().recording.timestamp;
        db.record_retry_failure(id, "still down", "m2", Some(900))
            .unwrap();
        let recovered = db
            .save_retried_transcript_attempt(1000, "recovered", "/tmp/fail.wav", "m2", Some(450))
            .unwrap();
        assert_eq!(recovered, id);
        let detail = db.get_recording(id).unwrap().unwrap();
        assert_eq!(detail.recording.timestamp, captured_at);
        assert_eq!(detail.recording.status, RecordingStatus::Complete);
        assert_eq!(
            detail
                .attempts
                .iter()
                .map(|attempt| attempt.latency_ms)
                .collect::<Vec<_>>(),
            vec![Some(2100), Some(900), Some(450)],
        );
        assert_eq!(detail.revisions[0].text, "recovered");
    }

    #[test]
    fn revisions_are_immutable_and_conflicts_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let id = db
            .save_transcript_attempt(1000, "model text", "/tmp/a.wav", "m", Some(100))
            .unwrap();
        assert_eq!(
            db.append_revision(id, 0, "user edit", "user")
                .unwrap()
                .revision_no,
            1
        );
        assert!(
            db.append_revision(id, 0, "lost edit", "user")
                .unwrap_err()
                .to_string()
                .contains("revision conflict")
        );
        let restored = db.restore_revision(id, 0, 1).unwrap();
        assert_eq!(restored.revision_no, 2);
        assert_eq!(restored.text, "model text");
        let detail = db.get_recording(id).unwrap().unwrap();
        assert_eq!(detail.revisions[0].text, "model text");
        assert_eq!(detail.recording.current_revision, 2);
        assert_eq!(db.get_transcripts(1).unwrap()[0].text, "model text");
    }

    #[test]
    fn a_cleaned_transcript_keeps_the_heard_words_and_is_not_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let cleaned = Transcribed {
            heard: "um so we ship",
            cleaned: Some("So we ship."),
        };
        let id = db
            .save_transcript_attempt(1000, cleaned, "/tmp/a.wav", "m", Some(100))
            .unwrap();
        let plain = db
            .save_transcript_attempt(1000, "as heard", "/tmp/b.wav", "m", Some(100))
            .unwrap();
        let failed = db
            .save_failed_attempt(1000, Some("/tmp/c.wav"), "timeout", Some("m"), None)
            .unwrap();
        let retried = db
            .save_retried_recording_attempt(
                failed,
                1000,
                Transcribed {
                    heard: "uh retried",
                    cleaned: Some("Retried."),
                },
                "/tmp/c.wav",
                "m",
                Some(200),
            )
            .unwrap();
        assert_eq!(retried, failed);

        for (id, heard, pasted) in [
            (id, "um so we ship", "So we ship."),
            (failed, "uh retried", "Retried."),
        ] {
            let detail = db.get_recording(id).unwrap().unwrap();
            assert_eq!(detail.recording.text, pasted);
            assert_eq!(detail.recording.current_revision, 1);
            assert!(!detail.recording.edited);
            let revisions: Vec<_> = detail
                .revisions
                .iter()
                .map(|revision| {
                    (
                        revision.revision_no,
                        revision.text.as_str(),
                        revision.source.as_str(),
                    )
                })
                .collect();
            assert_eq!(revisions, [(0, heard, "model"), (1, pasted, "cleanup")]);
        }
        let plain_detail = db.get_recording(plain).unwrap().unwrap();
        assert_eq!(plain_detail.revisions.len(), 1);
        assert_eq!(plain_detail.recording.current_revision, 0);
        let legacy: Vec<_> = db
            .get_transcripts(10)
            .unwrap()
            .into_iter()
            .map(|transcript| transcript.text)
            .collect();
        assert!(legacy.contains(&"So we ship.".to_string()));
        assert!(legacy.contains(&"Retried.".to_string()));
        assert!(!legacy.iter().any(|text| text.starts_with("um")));

        let edited = HistoryQuery {
            filter: HistoryFilter::Edited,
            ..HistoryQuery::default()
        };
        assert_eq!(db.get_history(&edited).unwrap().total, 0);
        assert_eq!(db.get_stats().unwrap().edited_recordings, 0);

        db.append_revision(id, 1, "So we ship today.", "user")
            .unwrap();
        let page = db.get_history(&edited).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.recordings[0].id, id);
        assert!(page.recordings[0].edited);
        assert_eq!(db.get_stats().unwrap().edited_recordings, 1);
    }

    #[test]
    fn history_uses_bounded_keyset_pagination_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let first = db
            .save_transcript_attempt(1000, "alpha needle", "/tmp/a.wav", "m", Some(100))
            .unwrap();
        db.append_revision(first, 0, "alpha edited needle", "user")
            .unwrap();
        db.save_failed_attempt(0, None, "microphone unavailable", Some("m"), None)
            .unwrap();
        db.save_transcript_attempt(1000, "omega", "/tmp/b.wav", "m", Some(300))
            .unwrap();

        let page1 = db
            .get_history(&HistoryQuery {
                limit: 1,
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_eq!(page1.recordings.len(), 1);
        let page2 = db
            .get_history(&HistoryQuery {
                limit: 1,
                before: page1.next_cursor.clone(),
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_ne!(page1.recordings[0].id, page2.recordings[0].id);
        let edited = db
            .get_history(&HistoryQuery {
                filter: HistoryFilter::Edited,
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_eq!(edited.recordings[0].id, first);
        let failed = db
            .get_history(&HistoryQuery {
                search: Some("microphone".into()),
                filter: HistoryFilter::Failed,
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_eq!(failed.recordings.len(), 1);
        assert!(failed.recordings[0].audio_path.is_none());
    }

    #[test]
    fn stats_use_recent_successful_attempt_latencies() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        for latency in [100, 200, 300, 400] {
            db.save_transcript_attempt(
                60_000,
                "two words",
                &format!("/tmp/{latency}.wav"),
                "m",
                Some(latency),
            )
            .unwrap();
        }
        db.save_failed_attempt(0, None, "failed", Some("m"), Some(9999))
            .unwrap();
        let stats = db.get_stats().unwrap();
        assert_eq!(stats.total_recordings, 5);
        assert_eq!(stats.total_words, 8);
        assert_eq!(stats.today_words, 8);
        assert_eq!(stats.today_duration_ms, 240_000);
        assert_eq!(stats.latency.sample_count, 4);
        assert_eq!(stats.latency.p50_ms, Some(300));
        assert_eq!(stats.latency.p95_ms, Some(400));
        assert_eq!(stats.by_model[0].latency_p95_ms, Some(400));
        assert_eq!(stats.daily_last_7.len(), 7);
        assert_eq!(
            stats.daily_last_7.last().unwrap().date,
            Local::now().date_naive()
        );
        assert_eq!(stats.daily_last_7.last().unwrap().count, 4);
    }

    fn local_instant(date: NaiveDate, hour: u32, minute: u32) -> DateTime<Utc> {
        let naive = date.and_hms_opt(hour, minute, 0).unwrap();
        Local
            .from_local_datetime(&naive)
            .earliest()
            .expect("test hour exists in local time")
            .with_timezone(&Utc)
    }

    fn set_timestamp(db: &Db, id: i64, at: DateTime<Utc>) {
        db.conn
            .execute(
                "UPDATE recordings SET timestamp = ? WHERE id = ?",
                params![sql_timestamp(at), id],
            )
            .unwrap();
    }

    #[test]
    fn stats_bucket_activity_by_local_day_and_hour() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let today = Local::now().date_naive();
        let day = |back: u64| today.checked_sub_days(Days::new(back)).unwrap();
        struct Fixture {
            days_back: u64,
            hour: u32,
            text: &'static str,
            duration_ms: i64,
        }
        let fixtures = [
            Fixture {
                days_back: 0,
                hour: 9,
                text: "one two three",
                duration_ms: 1_000,
            },
            Fixture {
                days_back: 0,
                hour: 14,
                text: "four",
                duration_ms: 3_000,
            },
            Fixture {
                days_back: 1,
                hour: 9,
                text: "five six",
                duration_ms: 5_000,
            },
            Fixture {
                days_back: 8,
                hour: 21,
                text: "seven eight nine ten",
                duration_ms: 7_000,
            },
            Fixture {
                days_back: 29,
                hour: 21,
                text: "eleven",
                duration_ms: 9_000,
            },
            Fixture {
                days_back: 30,
                hour: 21,
                text: "outside window",
                duration_ms: 11_000,
            },
        ];
        for (index, fixture) in fixtures.iter().enumerate() {
            let id = db
                .save_transcript_attempt(
                    fixture.duration_ms,
                    fixture.text,
                    &format!("/tmp/{index}.wav"),
                    "m",
                    Some(10),
                )
                .unwrap();
            set_timestamp(
                &db,
                id,
                local_instant(day(fixture.days_back), fixture.hour, 30),
            );
        }
        let failed = db
            .save_failed_attempt(99_000, Some("/tmp/failed.wav"), "boom", Some("m"), None)
            .unwrap();
        set_timestamp(&db, failed, local_instant(today, 9, 45));

        let stats = db.get_stats().unwrap();

        assert_eq!(stats.daily_last_30.len(), 30);
        assert_eq!(stats.daily_last_30[0].date, day(29));
        assert_eq!(stats.daily_last_30[29].date, today);
        let expected = [
            (0, 2, 4, 4_000),
            (1, 1, 2, 5_000),
            (8, 1, 4, 7_000),
            (29, 1, 1, 9_000),
            (2, 0, 0, 0),
        ];
        for (back, recordings, words, duration_ms) in expected {
            let activity = &stats.daily_last_30[29 - back];
            assert_eq!(activity.date, day(back as u64), "{back} days back");
            assert_eq!(activity.recordings, recordings, "{back} days back");
            assert_eq!(activity.words, words, "{back} days back");
            assert_eq!(activity.duration_ms, duration_ms, "{back} days back");
        }
        assert_eq!(stats.by_hour.iter().sum::<i64>(), 6);
        assert_eq!(stats.by_hour[9], 2);
        assert_eq!(stats.by_hour[14], 1);
        assert_eq!(stats.by_hour[21], 3);
        assert_eq!(stats.this_week_words, 6);
        assert_eq!(stats.last_week_words, 4);
        assert_eq!(stats.average_duration_ms, Some(6_000));
        assert_eq!(stats.median_duration_ms, Some(7_000));
    }

    #[test]
    fn stats_duration_summary_is_empty_without_completed_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_failed_attempt(5_000, None, "boom", None, None)
            .unwrap();
        let stats = db.get_stats().unwrap();
        assert_eq!(stats.average_duration_ms, None);
        assert_eq!(stats.median_duration_ms, None);
        assert_eq!(stats.by_hour, [0; 24]);
        assert!(stats.daily_last_30.iter().all(|day| day.recordings == 0));
    }

    #[test]
    fn local_day_start_skips_a_nonexistent_midnight() {
        let date = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let first =
            first_valid_local_instant(date, |local| (local.hour() >= 1).then_some(local.and_utc()))
                .unwrap();

        assert_eq!(first, date.and_hms_opt(1, 0, 0).unwrap().and_utc());
    }

    fn try_lock_first_database_byte(file: &std::fs::File) -> std::io::Result<()> {
        let lock = libc::flock {
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 1,
            l_pid: 0,
        };
        // SAFETY: file owns a valid descriptor and lock points to a fully
        // initialized flock for the duration of this call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[test]
    #[ignore = "subprocess probe"]
    fn posix_lock_contender_probe_child() {
        let path = std::env::var_os("DICTATOR_LOCK_PROBE_DB").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let error = try_lock_first_database_byte(&file)
            .expect_err("another process should still hold the database lock");
        assert!(matches!(
            error.raw_os_error(),
            Some(code) if code == libc::EACCES || code == libc::EAGAIN
        ));
    }

    #[test]
    #[ignore = "subprocess probe"]
    fn existing_database_open_lock_probe_child() {
        let first = Db::new().unwrap();
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(first.path())
            .unwrap();
        try_lock_first_database_byte(&lock_file).unwrap();

        let second = Db::new().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests::posix_lock_contender_probe_child",
                "--ignored",
            ])
            .env("DICTATOR_LOCK_PROBE_DB", second.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "database lock was lost while opening a second connection:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn opening_existing_database_preserves_process_locks() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests::existing_database_open_lock_probe_child",
                "--ignored",
            ])
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "lock probe failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "subprocess probe"]
    fn private_database_probe_child() {
        let db = Db::new().unwrap();
        assert_eq!(
            std::fs::metadata(&*DATA_DIR).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(db.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn count(db: &Db, table: &str, column: &str, id: i64) -> i64 {
        db.conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?"),
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn deletes_recordings_with_related_rows() {
        struct Case {
            name: &'static str,
            save: fn(&Db) -> i64,
            legacy_table: &'static str,
        }
        let cases = [
            Case {
                name: "complete recording",
                save: |db| {
                    let id = db
                        .save_transcript_attempt(
                            1_500,
                            "hello",
                            "/tmp/delete-me.wav",
                            "m",
                            Some(10),
                        )
                        .unwrap();
                    db.append_revision(id, 0, "edited", "user").unwrap();
                    id
                },
                legacy_table: "transcripts",
            },
            Case {
                name: "failed recording",
                save: |db| {
                    let id = db
                        .save_failed_attempt(
                            1_500,
                            Some("/tmp/delete-me.wav"),
                            "boom",
                            Some("m"),
                            Some(10),
                        )
                        .unwrap();
                    db.record_retry_failure(id, "boom again", "m", Some(20))
                        .unwrap();
                    id
                },
                legacy_table: "failed_transcriptions",
            },
        ];
        for case in cases {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::open(&dir.path().join("app.db")).unwrap();
            let keep = db
                .save_transcript_attempt(900, "keep", "/tmp/keep.wav", "m", Some(5))
                .unwrap();
            let id = (case.save)(&db);
            assert!(
                count(&db, "transcript_revisions", "recording_id", id) > 0
                    || count(&db, "transcription_attempts", "recording_id", id) > 0
            );
            let legacy_rows: i64 = db
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {}", case.legacy_table),
                    [],
                    |row| row.get(0),
                )
                .unwrap();

            let removed = db.delete_recording(id).unwrap();

            assert_eq!(
                removed,
                Some(PathBuf::from("/tmp/delete-me.wav")),
                "{}",
                case.name
            );
            assert_eq!(count(&db, "recordings", "id", id), 0, "{}", case.name);
            assert_eq!(
                count(&db, "transcript_revisions", "recording_id", id),
                0,
                "{}",
                case.name
            );
            assert_eq!(
                count(&db, "transcription_attempts", "recording_id", id),
                0,
                "{}",
                case.name
            );
            let remaining_legacy: i64 = db
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {}", case.legacy_table),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(remaining_legacy, legacy_rows - 1, "{}", case.name);
            assert!(db.get_recording(keep).unwrap().is_some(), "{}", case.name);

            let page = db.get_history(&HistoryQuery::default()).unwrap();
            assert_eq!(page.total, 1, "{}", case.name);
            assert_eq!(page.recordings[0].id, keep, "{}", case.name);
            assert!(
                db.get_recording(id).unwrap().is_none(),
                "{}: legacy sync must not recreate the deleted recording",
                case.name
            );
        }
    }

    #[test]
    fn deleting_a_missing_recording_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.save_transcript(1_500, "hello", "/tmp/a.wav", "m")
            .unwrap();
        for id in [0, 42, -1] {
            assert_eq!(db.delete_recording(id).unwrap(), None, "id {id}");
        }
        assert_eq!(db.get_history(&HistoryQuery::default()).unwrap().total, 1);
    }

    #[test]
    fn deletion_returns_no_path_for_recordings_without_audio() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let id = db
            .save_failed_attempt(500, None, "capture failed", None, None)
            .unwrap();
        assert_eq!(db.delete_recording(id).unwrap(), None);
        assert!(db.get_recording(id).unwrap().is_none());
    }

    #[test]
    fn creates_private_database() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests::private_database_probe_child",
                "--ignored",
            ])
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
