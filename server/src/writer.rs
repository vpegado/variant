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
//!
//! The writer also owns the WAL's checkpoints; see [`checkpoints`].

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sqlx::SqliteConnection;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::db::{self, Db, Write};

/// Rows per transaction, at most (one job is never split).
const MAX_ROWS: usize = 10_000;
/// Jobs waiting before senders have to wait too.
const QUEUE: usize = 4_096;
/// The pause between checkpoints, once they have caught up.
const CHECKPOINT_EVERY: Duration = Duration::from_millis(250);
/// WAL size, in pages, past which it is started over (64 MB of 4 KiB pages).
const RESTART_WAL_AT: i64 = 16_384;
/// A checkpoint that copied at most this many new pages has caught up.
const CAUGHT_UP: i64 = 1_000;
/// The writer's wait before each batch, per 1,000 pages the WAL is past
/// [`RESTART_WAL_AT`], and at most.
const DELAY_PER_1000_PAGES: Duration = Duration::from_millis(2);
const MAX_DELAY: Duration = Duration::from_secs(1);
/// WAL size past which the writer is paused for a RESTART even if
/// checkpoints are behind (1 GB): a last resort, if waiting isn't enough.
const FORCE_RESTART_AT: i64 = 262_144;
/// The longest a RESTART checkpoint waits for readers, with the writer paused.
const RESTART_WAIT: &str = "PRAGMA busy_timeout = 100";

type Reply = oneshot::Sender<Result<(), String>>;

struct Job {
    rows: Vec<Write>,
    reply: Option<Reply>,
}

/// Started by [`DbWriter::start`], or on first use, with the database it is
/// first used with.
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
    /// Start the writer and its checkpoints, if not yet started.
    pub fn start(&self, db: &Db) {
        self.queue.get_or_init(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            let wal = Arc::new(Wal::default());
            tokio::spawn(run(db.clone(), rx, wal.clone()));
            tokio::spawn(checkpoints(db.clone(), wal));
            tx
        });
    }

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
        self.start(db);
        let queue = self.queue.get().expect("started");
        queue.send(job).await.map_err(|_| stopped())
    }
}

fn stopped() -> sqlx::Error {
    sqlx::Error::Protocol("the database writer has stopped".into())
}

/// What the writer and the checkpoints share.
#[derive(Default)]
struct Wal {
    /// Held by the writer while it writes a batch, and by a checkpoint that
    /// needs the writer to pause.
    gate: Mutex<()>,
    /// The WAL's size in pages, as the last checkpoint found it.
    pages: AtomicI64,
}

impl Wal {
    /// How long the writer waits before a batch: nothing while the WAL is
    /// small, then more the further checkpoints fall behind.
    fn delay(&self) -> Duration {
        let over = self.pages.load(Ordering::Relaxed) - RESTART_WAL_AT;
        if over <= 0 {
            return Duration::ZERO;
        }
        DELAY_PER_1000_PAGES
            .mul_f64(over as f64 / 1000.0)
            .min(MAX_DELAY)
    }
}

async fn run(db: Db, mut queue: mpsc::Receiver<Job>, wal: Arc<Wal>) {
    while let Some(first) = queue.recv().await {
        // Waiting here, rather than after taking the batch, lets more
        // requests join it.
        let delay = wal.delay();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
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
        let _writing = wal.gate.lock().await;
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

/// Copy the WAL back into the database file, and start it over when it grows.
///
/// SQLite's automatic checkpoint runs inside the commit that finds the WAL
/// past its threshold, so every request waiting on the writer waits for the
/// disk too: about 100 ms on a SATA SSD. Here PASSIVE checkpoints copy what
/// they can without blocking the writer or readers.
///
/// That alone is not enough. The WAL is only started over once a checkpoint
/// has copied all of it, which under steady writes never happens, and as it
/// grows reads and checkpoints slow down. So once it passes
/// [`RESTART_WAL_AT`], checkpoints run back to back until one finds little new
/// to copy, and then the writer is paused between batches while a RESTART
/// checkpoint copies the rest, so the next commit starts the WAL from the
/// beginning.
///
/// When writes come faster than the disk can copy them back, the WAL keeps
/// growing, so past [`RESTART_WAL_AT`] the writer also waits a little before
/// each batch, longer the further it is behind (see [`Wal::delay`]). That slows
/// writes down to the disk's pace gradually, and the larger batches it causes
/// write the same hot pages fewer times. At [`FORCE_RESTART_AT`] the writer is
/// paused for a RESTART regardless.
///
/// A long read, such as the results of a large experiment, keeps the pages
/// it started with, so no checkpoint can copy what was written after it began
/// and the WAL can't be started over until it ends. Neither waiting nor
/// pausing writes helps then, so the writer isn't slowed down, and a RESTART
/// gives up on readers after 100 ms ([`RESTART_WAIT`]) rather than holding the
/// writer for SQLite's usual 5 s.
async fn checkpoints(db: Db, wal: Arc<Wal>) {
    let mut conn: Option<SqliteConnection> = None;
    let mut copied = 0;
    loop {
        if db.is_closed() {
            return;
        }
        let result = match conn.as_mut() {
            Some(c) => checkpoint(c, &wal, &mut copied).await,
            None => match own_connection(&db).await {
                Ok(c) => {
                    conn = Some(c);
                    continue;
                }
                Err(e) => Err(e),
            },
        };
        match result {
            Ok(true) => tokio::task::yield_now().await,
            Ok(false) => tokio::time::sleep(CHECKPOINT_EVERY).await,
            Err(e) => {
                if db.is_closed() {
                    return;
                }
                tracing::warn!(error = %e, "WAL checkpoint failed");
                conn = None;
                tokio::time::sleep(CHECKPOINT_EVERY).await;
            }
        }
    }
}

/// A connection for checkpoints alone, taken out of the pool, so its busy
/// timeout can be [`RESTART_WAIT`].
async fn own_connection(db: &Db) -> sqlx::Result<SqliteConnection> {
    let mut conn = db.acquire().await?.detach();
    sqlx::query(RESTART_WAIT).execute(&mut conn).await?;
    Ok(conn)
}

/// One round; true if another should follow at once. `copied` is how many of
/// the WAL's pages had been copied after the last round.
async fn checkpoint(
    conn: &mut SqliteConnection,
    shared: &Wal,
    copied: &mut i64,
) -> sqlx::Result<bool> {
    let (_, wal, done): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(PASSIVE)")
        .fetch_one(&mut *conn)
        .await?;
    // Fewer than before means the WAL has been started over meanwhile.
    let new = if done >= *copied {
        done - *copied
    } else {
        done
    };
    *copied = done;
    if new == 0 && done < wal {
        // Pages are left that couldn't be copied, and nothing could since
        // the last round: a long read holds them back.
        shared.pages.store(0, Ordering::Relaxed);
        return Ok(false);
    }
    shared.pages.store(wal, Ordering::Relaxed);
    if wal < RESTART_WAL_AT {
        return Ok(false);
    }
    if new > CAUGHT_UP {
        if wal < FORCE_RESTART_AT {
            return Ok(true);
        }
        tracing::warn!(
            wal_pages = wal,
            "WAL checkpoints are far behind; pausing writes to catch up"
        );
    }
    let _paused = shared.gate.lock().await;
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(RESTART)")
        .fetch_one(&mut *conn)
        .await?;
    // Busy: a reader was still using the WAL, so it isn't started over yet.
    if busy == 0 {
        *copied = 0;
        shared.pages.store(0, Ordering::Relaxed);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_writer_waits_longer_the_further_checkpoints_are_behind() {
        let wal = Wal::default();
        let delay_at = |pages| {
            wal.pages.store(pages, Ordering::Relaxed);
            wal.delay()
        };
        assert_eq!(delay_at(-1), Duration::ZERO);
        assert_eq!(delay_at(RESTART_WAL_AT), Duration::ZERO);
        assert_eq!(delay_at(RESTART_WAL_AT + 10_000), Duration::from_millis(20));
        assert_eq!(
            delay_at(RESTART_WAL_AT + 50_000),
            Duration::from_millis(100)
        );
        assert_eq!(delay_at(FORCE_RESTART_AT * 10), MAX_DELAY);
    }
}
