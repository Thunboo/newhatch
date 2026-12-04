//! Source-wide JSONL exports. The export index and files have their own lifetime,
//! independent of capture retention. Only snapshot selection reads both indexes.
use std::{
    borrow::Cow,
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::mpsc::{sync_channel, SyncSender},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use crate::{
    domain::{FlagDirection, HttpMetadata, SessionPayload, SessionSummary},
    storage::{read_payload, Catalog},
};

#[derive(Clone)]
pub struct ExportStore {
    files: ExportFiles,
    wake: SyncSender<()>,
}

#[derive(Clone)]
struct ExportFiles {
    directory: PathBuf,
    catalog: Catalog,
    data_dir: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExportError {
    #[error("export not found")]
    Missing,
    #[error("export is still being prepared")]
    Active,
    #[error("export is not ready to download")]
    Unavailable,
}

#[derive(Serialize)]
pub(crate) struct Export {
    pub id: i64,
    pub source_name: String,
    pub period_start: Option<i64>,
    pub period_end: i64,
    pub status: String,
    pub total: u64,
    pub completed: u64,
    pub bytes: u64,
    pub error: Option<String>,
}

const SELECT_EXPORT: &str =
    "SELECT id, source_name, period_start, period_end, status, total, completed, bytes, error FROM exports";

fn export_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Export> {
    Ok(Export {
        id: row.get(0)?,
        source_name: row.get(1)?,
        period_start: row.get(2)?,
        period_end: row.get(3)?,
        status: row.get(4)?,
        total: row.get(5)?,
        completed: row.get(6)?,
        bytes: row.get(7)?,
        error: row.get(8)?,
    })
}

impl ExportStore {
    pub fn start(data_dir: &Path, catalog: Catalog) -> Result<Self> {
        let files = ExportFiles {
            directory: data_dir.join("exports"),
            catalog,
            data_dir: data_dir.to_owned(),
        };
        fs::create_dir_all(&files.directory)?;
        let db = files.connection()?;
        db.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS exports (
                id INTEGER PRIMARY KEY AUTOINCREMENT, source_name TEXT NOT NULL,
                period_start INTEGER, period_end INTEGER NOT NULL, status TEXT NOT NULL,
                total INTEGER NOT NULL DEFAULT 0, completed INTEGER NOT NULL DEFAULT 0,
                bytes INTEGER NOT NULL DEFAULT 0, error TEXT
            );
            CREATE INDEX IF NOT EXISTS exports_pending ON exports(id)
                WHERE status IN ('queued','running');
            CREATE TABLE IF NOT EXISTS members (
                seq INTEGER PRIMARY KEY, export_id INTEGER NOT NULL, session_id INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS members_export_seq ON members(export_id, seq);
            BEGIN;
            UPDATE exports SET status='failed', error='Analyzer restarted before export finished'
                WHERE status IN ('queued','running');
            DELETE FROM members;
            COMMIT;
        ",
        )?;
        // A crash between writing a file and publishing its ready state leaves
        // a private partial file. Previously published files survive restarts.
        let mut failed = db.prepare("SELECT id FROM exports WHERE status='failed'")?;
        for id in failed.query_map([], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if let Err(error) = files.unlink(id) {
                tracing::warn!(
                    ?error,
                    export_id = id,
                    "could not remove interrupted export"
                );
            }
        }
        let (wake, receiver) = sync_channel(1);
        let worker = files.clone();
        std::thread::Builder::new()
            .name("traffic-exports".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    loop {
                        match worker.run_next() {
                            Ok(true) => continue,
                            Ok(false) => break,
                            Err(error) => {
                                tracing::error!(?error, "export worker could not update its index");
                                // A busy or full index can recover without a new submission.
                                if matches!(
                                    receiver.recv_timeout(Duration::from_secs(1)),
                                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                                ) {
                                    return;
                                }
                            }
                        }
                    }
                }
            })?;
        Ok(Self { files, wake })
    }

    pub(crate) fn create(&self, source_id: i64, start: Option<i64>, end: i64) -> Result<Export> {
        let export = self.files.snapshot(source_id, start, end)?;
        match self.wake.try_send(()) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => Ok(export),
            Err(std::sync::mpsc::TrySendError::Disconnected(())) => {
                anyhow::bail!("export worker stopped")
            }
        }
    }

    pub(crate) fn list(&self, before: Option<i64>) -> Result<Vec<Export>> {
        let db = self.files.connection()?;
        let mut query = db.prepare(&format!(
            "{SELECT_EXPORT} WHERE id < ? ORDER BY id DESC LIMIT 51"
        ))?;
        let rows = query.query_map([before.unwrap_or(i64::MAX)], export_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn download(&self, id: i64) -> Result<File> {
        let db = self.files.connection()?;
        let status: String = db
            .query_row("SELECT status FROM exports WHERE id=?", [id], |r| r.get(0))
            .optional()?
            .ok_or(ExportError::Missing)?;
        if status != "ready" {
            return Err(ExportError::Unavailable.into());
        }
        match File::open(self.files.path(id)) {
            Err(e) if e.kind() == ErrorKind::NotFound => Err(ExportError::Missing.into()),
            result => Ok(result?),
        }
    }

    pub(crate) fn delete(&self, id: i64) -> Result<()> {
        let mut db = self.files.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: String = tx
            .query_row("SELECT status FROM exports WHERE id=?", [id], |r| r.get(0))
            .optional()?
            .ok_or(ExportError::Missing)?;
        if status == "running" || status == "queued" {
            return Err(ExportError::Active.into());
        }
        // Persist an unavailable state before unlinking, so interrupted deletion
        // can be retried without advertising a missing file as downloadable.
        tx.execute("UPDATE exports SET status='failed', error='File deletion incomplete; retry deletion' WHERE id=?", [id])?;
        tx.commit()?;
        self.files.unlink(id)?;
        db.execute("DELETE FROM exports WHERE id=?", [id])?;
        Ok(())
    }
}

impl ExportFiles {
    fn snapshot(&self, source_id: i64, start: Option<i64>, end: i64) -> Result<Export> {
        let mut db = self.connection()?;
        db.execute(
            "ATTACH DATABASE ? AS capture",
            [self
                .catalog
                .path()
                .to_str()
                .context("invalid catalog path")?],
        )?;
        let tx = db.transaction()?;
        // The first capture read pins membership, including backdated arrivals.
        let name: String = tx
            .query_row(
                "SELECT name FROM capture.sources WHERE id=? AND deleted=0",
                [source_id],
                |r| r.get(0),
            )
            .optional()?
            .context("source not found")?;
        tx.execute("INSERT INTO exports(source_name,period_start,period_end,status) VALUES (?,?,?,'queued')",
            params![name, start, end])?;
        let id = tx.last_insert_rowid();
        let total = tx.execute(
            "INSERT INTO members(export_id,session_id)
             SELECT ?1,id FROM capture.sessions WHERE source_id=?2
             AND ended_at BETWEEN ?3 AND ?4
             ORDER BY ended_at,id",
            params![
                id,
                source_id,
                start.unwrap_or(i64::MIN),
                if start.is_some() { end } else { i64::MAX }
            ],
        )?;
        // With no requested lower bound, show the range of actual capture times.
        if start.is_none() && total > 0 {
            tx.execute("UPDATE exports SET
                period_start=(SELECT s.ended_at FROM members m JOIN capture.sessions s ON s.id=m.session_id
                              WHERE m.export_id=?1 ORDER BY m.seq LIMIT 1),
                period_end=(SELECT s.ended_at FROM members m JOIN capture.sessions s ON s.id=m.session_id
                              WHERE m.export_id=?1 ORDER BY m.seq DESC LIMIT 1)
                WHERE id=?1", [id])?;
        }
        tx.execute("UPDATE exports SET total=? WHERE id=?", params![total, id])?;
        let export = tx.query_row(&format!("{SELECT_EXPORT} WHERE id=?"), [id], export_row)?;
        tx.commit()?;
        Ok(export)
    }

    fn connection(&self) -> Result<Connection> {
        let db = Connection::open(self.directory.join("index.sqlite"))?;
        db.busy_timeout(Duration::from_secs(30))?;
        Ok(db)
    }

    fn path(&self, id: i64) -> PathBuf {
        self.directory.join(format!("{id}.jsonl"))
    }

    fn unlink(&self, id: i64) -> Result<()> {
        match fs::remove_file(self.path(id)) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }

    fn run_next(&self) -> Result<bool> {
        let mut db = self.connection()?;
        let Some(job) = db
            .query_row(
                &format!(
                    "{SELECT_EXPORT} WHERE status IN ('queued','running') ORDER BY id LIMIT 1"
                ),
                [],
                export_row,
            )
            .optional()?
        else {
            return Ok(false);
        };
        db.execute(
            "UPDATE exports SET status='running',completed=0,bytes=0 WHERE id=?",
            [job.id],
        )?;
        let mut progress = Progress::default();
        let result = self.write_file(&db, &job, &mut progress);
        let (status, error) = match result {
            Ok(()) => ("ready", None),
            Err(error) => {
                if let Err(cleanup) = self.unlink(job.id) {
                    tracing::warn!(
                        ?cleanup,
                        export_id = job.id,
                        "could not remove partial export"
                    );
                }
                ("failed", Some(format!("{error:#}")))
            }
        };
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE exports SET status=?,error=?,completed=?,bytes=? WHERE id=?",
            params![status, error, progress.completed, progress.bytes, job.id],
        )?;
        tx.execute("DELETE FROM members WHERE export_id=?", [job.id])?;
        tx.commit()?;
        Ok(true)
    }

    fn write_file(&self, db: &Connection, job: &Export, progress: &mut Progress) -> Result<()> {
        let capture = self.catalog.connection()?;
        let mut file = File::create(self.path(job.id)).context("create export file")?;
        let mut members = db.prepare(
            "SELECT seq,session_id FROM members WHERE export_id=? AND seq>? ORDER BY seq LIMIT 200",
        )?;
        let mut checkpoint = Instant::now();
        let mut cursor = 0;
        let mut line = Vec::new();
        while progress.completed < job.total {
            let ids = members
                .query_map(params![job.id, cursor], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            anyhow::ensure!(!ids.is_empty(), "export membership is incomplete");
            for (seq, id) in ids {
                let session = Catalog::get_session_on(&capture, id)?
                    .with_context(|| format!("session {id} is no longer available"))?;
                let payload = read_payload(self.data_dir.clone(), &session)
                    .with_context(|| format!("cannot read session {id}"))?;
                line.clear();
                let record = ExportLine::new(&session.summary, &job.source_name, &payload);
                serde_json::to_writer(&mut line, &record)?;
                line.push(b'\n');
                file.write_all(&line).context("write JSONL file")?;
                progress.completed += 1;
                progress.bytes += line.len() as u64;
                cursor = seq;
                if checkpoint.elapsed() >= Duration::from_millis(250) {
                    db.execute(
                        "UPDATE exports SET completed=?,bytes=? WHERE id=?",
                        params![progress.completed, progress.bytes, job.id],
                    )?;
                    checkpoint = Instant::now();
                }
            }
        }
        file.sync_all().context("finish JSONL file")?;
        File::open(&self.directory)?
            .sync_all()
            .context("publish export file")?;
        Ok(())
    }
}

#[derive(Default)]
struct Progress {
    completed: u64,
    bytes: u64,
}

#[derive(Serialize)]
struct ExportLine<'a> {
    id: i64,
    source_id: i64,
    source_name: &'a str,
    collector_id: Option<&'a str>,
    connection_id: Option<&'a str>,
    started_at: i64,
    ended_at: i64,
    client_ip: std::net::IpAddr,
    client_port: u16,
    server_ip: std::net::IpAddr,
    server_port: u16,
    protocol: String,
    incomplete: bool,
    contains_flag: bool,
    flag_direction: FlagDirection,
    flag_count: u64,
    http: &'a HttpMetadata,
    c2s: Direction<'a>,
    s2c: Direction<'a>,
}

impl<'a> ExportLine<'a> {
    fn new(session: &'a SessionSummary, source: &'a str, payload: &'a SessionPayload) -> Self {
        Self {
            id: session.id,
            source_id: session.source_id,
            source_name: source,
            collector_id: session.collector_id.as_deref(),
            connection_id: session.connection_id.as_deref(),
            started_at: session.started_at,
            ended_at: session.ended_at,
            client_ip: session.client_ip,
            client_port: session.client_port,
            server_ip: session.server_ip,
            server_port: session.server_port,
            protocol: session.protocol.to_string(),
            incomplete: session.incomplete,
            contains_flag: session.contains_flag,
            flag_direction: session.flag_direction,
            flag_count: session.flag_count,
            http: &session.http,
            c2s: Direction::from_bytes(&payload.c2s),
            s2c: Direction::from_bytes(&payload.s2c),
        }
    }
}

#[derive(Serialize)]
struct Direction<'a> {
    encoding: &'static str,
    data: Cow<'a, str>,
}

impl<'a> Direction<'a> {
    fn from_bytes(bytes: &'a [u8]) -> Self {
        if let Ok(text) = std::str::from_utf8(bytes) {
            if text
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n'))
            {
                return Self {
                    encoding: "utf-8",
                    data: Cow::Borrowed(text),
                };
            }
        }
        Self {
            encoding: "base64",
            data: Cow::Owned(STANDARD.encode(bytes)),
        }
    }
}

#[cfg(test)]
mod tests;
