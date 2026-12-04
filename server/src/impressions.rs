//! Impressions from resolve, written in batches.
//!
//! A resolve that records impressions writes one row per experiment the unit
//! is in. Each lands on a different page of the event indexes, so writing them
//! per request costs about 35 µs a row: most of a resolve on a service with
//! many experiments. Here they wait in memory and a background task writes
//! everything pending in one transaction, every `interval` or as soon as
//! [`BATCH`] rows are waiting.
//!
//! What it costs: impressions show in results up to `interval` later, and a
//! crash (not a graceful shutdown, which flushes) loses at most that window.
//! Assignments are not buffered: stickiness and conversions depend on them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use crate::db::{self, Db, Write};

/// Write as soon as this many rows wait.
const BATCH: usize = 2_000;
/// Past this many waiting rows (the database is not keeping up), a resolve
/// writes its own rows, which slows it down rather than growing memory.
const MAX_PENDING: usize = 100_000;

#[derive(Debug, Clone)]
pub struct Impression {
    pub variation_id: i64,
    pub variant_id: i64,
    pub unit_id: String,
    pub at: i64,
}

#[derive(Debug, Default)]
pub struct ImpressionBuffer {
    /// None: write at once, in the request (the default, used by tests).
    interval: Option<Duration>,
    pending: std::sync::Mutex<Vec<Impression>>,
    wake: Notify,
    started: AtomicBool,
    /// Held while writing, so [`flush`](Self::flush) waits for a write in progress.
    writing: tokio::sync::Mutex<()>,
}

impl ImpressionBuffer {
    /// Buffer for `interval` (zero writes at once).
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: (!interval.is_zero()).then_some(interval),
            ..Self::default()
        }
    }

    pub async fn record(self: &Arc<Self>, db: &Db, rows: Vec<Impression>) -> sqlx::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let Some(interval) = self.interval else {
            return write(db, &rows).await;
        };
        self.start(db, interval);
        let waiting = {
            let mut pending = self.lock();
            if pending.len() >= MAX_PENDING {
                None
            } else {
                pending.extend(rows.iter().cloned());
                Some(pending.len())
            }
        };
        match waiting {
            None => write(db, &rows).await,
            Some(n) => {
                if n >= BATCH {
                    self.wake.notify_one();
                }
                Ok(())
            }
        }
    }

    /// Write everything pending now, and wait for a write in progress.
    pub async fn flush(&self, db: &Db) {
        let _writing = self.writing.lock().await;
        let rows = std::mem::take(&mut *self.lock());
        if rows.is_empty() {
            return;
        }
        if let Err(e) = write(db, &rows).await {
            // Most likely a row whose variation was deleted meanwhile, which
            // fails the whole insert: write the rows one by one instead.
            tracing::warn!(error = %e, rows = rows.len(), "writing buffered impressions; retrying row by row");
            let mut lost = 0;
            for row in &rows {
                if write(db, std::slice::from_ref(row)).await.is_err() {
                    lost += 1;
                }
            }
            if lost > 0 {
                tracing::warn!(lost, "impressions dropped");
            }
        }
    }

    pub fn pending(&self) -> usize {
        self.lock().len()
    }

    fn start(self: &Arc<Self>, db: &Db, interval: Duration) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let (this, db) = (self.clone(), db.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = this.wake.notified() => {}
                }
                this.flush(&db).await;
            }
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Impression>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

async fn write(db: &Db, rows: &[Impression]) -> sqlx::Result<()> {
    let writes: Vec<Write> = rows
        .iter()
        .map(|r| Write::Impression {
            variation_id: r.variation_id,
            variant_id: r.variant_id,
            unit_id: &r.unit_id,
            at: r.at,
        })
        .collect();
    db::apply_writes(db, &writes).await
}
