//! One writer for the app API's rows, with group commit.
//!
//! SQLite allows one writer at a time. When every request writes in its own
//! transaction, requests queue for the write lock, each paying for its own
//! commit, and under load some wait out the busy timeout and fail. Here
//! resolve's assignments and impressions and `POST /events` hand their rows to
//! one task instead. It takes everything waiting, up to [`MAX_ROWS`], and
//! writes it in one transaction, so a busy server makes few large commits
//! rather than many small ones, and its writers never contend with each other.
//!
//! A batch is written with one multi-row INSERT per table; if that fails, it
//! is written again with a savepoint per job, so a job that fails (a row
//! whose variation was deleted meanwhile) fails alone. A request that needs its
//! rows stored waits for its batch to commit ([`DbWriter::write`]);
//! impressions from resolve don't wait ([`DbWriter::write_later`]), and a
//! crash can lose the few that are still queued.

use std::sync::OnceLock;

use tokio::sync::{mpsc, oneshot};

use crate::db::{self, Db, Write};

/// Rows per transaction, at most (one job is never split).
const MAX_ROWS: usize = 10_000;
/// Jobs waiting before senders have to wait too.
const QUEUE: usize = 4_096;

type Reply = oneshot::Sender<Result<(), String>>;

struct Job {
    rows: Vec<Write>,
    reply: Option<Reply>,
}

/// Started on first use, with the database it is first used with.
#[derive(Default)]
pub struct DbWriter {
    queue: OnceLock<mpsc::Sender<Job>>,
}

impl std::fmt::Debug for DbWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbWriter")
            .field("started", &self.queue.get().is_some())
            .finish()
    }
}

impl DbWriter {
    /// Write rows and wait until they are committed.
    pub async fn write(&self, db: &Db, rows: Vec<Write>) -> sqlx::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (reply, done) = oneshot::channel();
        self.send(
            db,
            Job {
                rows,
                reply: Some(reply),
            },
        )
        .await?;
        match done.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(sqlx::Error::Protocol(e)),
            Err(_) => Err(stopped()),
        }
    }

    /// Queue rows without waiting for them to be written.
    pub async fn write_later(&self, db: &Db, rows: Vec<Write>) -> sqlx::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.send(db, Job { rows, reply: None }).await
    }

    /// Wait until everything queued so far is written (on shutdown).
    pub async fn flush(&self, db: &Db) -> sqlx::Result<()> {
        if self.queue.get().is_none() {
            return Ok(());
        }
        let (reply, done) = oneshot::channel();
        self.send(
            db,
            Job {
                rows: Vec::new(),
                reply: Some(reply),
            },
        )
        .await?;
        done.await
            .map_err(|_| stopped())?
            .map_err(sqlx::Error::Protocol)
    }

    async fn send(&self, db: &Db, job: Job) -> sqlx::Result<()> {
        let queue = self.queue.get_or_init(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            tokio::spawn(run(db.clone(), rx));
            tx
        });
        queue.send(job).await.map_err(|_| stopped())
    }
}

fn stopped() -> sqlx::Error {
    sqlx::Error::Protocol("the database writer has stopped".into())
}

async fn run(db: Db, mut queue: mpsc::Receiver<Job>) {
    while let Some(first) = queue.recv().await {
        let mut rows = first.rows.len();
        let mut jobs = vec![first];
        while rows < MAX_ROWS {
            match queue.try_recv() {
                Ok(job) => {
                    rows += job.rows.len();
                    jobs.push(job);
                }
                Err(_) => break,
            }
        }
        commit(&db, jobs).await;
    }
}

/// Write a batch of jobs in one transaction. All rows go in together, with
/// one multi-row INSERT per table per 500 rows; if that fails, the batch is
/// written again with a savepoint per job, so only the failing job is lost.
async fn commit(db: &Db, jobs: Vec<Job>) {
    let rows: Vec<&Write> = jobs.iter().flat_map(|j| &j.rows).collect();
    let together: sqlx::Result<()> = async {
        let mut tx = db.begin().await?;
        db::insert_writes(&mut tx, &rows).await?;
        tx.commit().await
    }
    .await;
    drop(rows);
    let result = match together {
        Ok(()) => Ok(vec![Ok(()); jobs.len()]),
        Err(_) => one_by_one(db, &jobs).await,
    };
    let outcomes = match result {
        Ok(outcomes) => outcomes,
        Err(e) => {
            tracing::error!(error = %e, jobs = jobs.len(), "writing a batch failed");
            vec![Err(e.to_string()); jobs.len()]
        }
    };
    for (job, outcome) in jobs.into_iter().zip(outcomes) {
        match job.reply {
            Some(reply) => {
                let _ = reply.send(outcome);
            }
            None => {
                if let Err(e) = outcome {
                    tracing::warn!(error = %e, rows = job.rows.len(), "impressions dropped");
                }
            }
        }
    }
}

/// The batch again, each job under its own savepoint.
async fn one_by_one(db: &Db, jobs: &[Job]) -> sqlx::Result<Vec<Result<(), String>>> {
    let mut tx = db.begin().await?;
    let mut outcomes = Vec::with_capacity(jobs.len());
    for job in jobs {
        if job.rows.is_empty() {
            outcomes.push(Ok(()));
            continue;
        }
        sqlx::query("SAVEPOINT job").execute(&mut *tx).await?;
        match db::insert_writes(&mut tx, &job.rows.iter().collect::<Vec<_>>()).await {
            Ok(()) => {
                sqlx::query("RELEASE job").execute(&mut *tx).await?;
                outcomes.push(Ok(()));
            }
            Err(e) => {
                sqlx::query("ROLLBACK TO job").execute(&mut *tx).await?;
                sqlx::query("RELEASE job").execute(&mut *tx).await?;
                outcomes.push(Err(e.to_string()));
            }
        }
    }
    tx.commit().await?;
    Ok(outcomes)
}
