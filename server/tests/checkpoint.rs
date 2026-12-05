//! WAL checkpoints run in the writer's background task, not inside commits.

use variant_server::db;
use variant_server::writer::DbWriter;

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn the_wal_is_checkpointed_in_the_background() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("variant-checkpoint-test-{}", uuid::Uuid::new_v4())),
    );
    std::fs::create_dir_all(&dir.0).unwrap();
    let file = dir.0.join("test.db");
    let pool = db::connect(&format!("sqlite://{}", file.display()))
        .await
        .unwrap();
    DbWriter::default().start(&pool);

    // No commit checkpoints by itself.
    let (pages,): (i64,) = sqlx::query_as("PRAGMA wal_autocheckpoint")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pages, 0);

    // 4 MB that only reach the database file through a checkpoint.
    let before = std::fs::metadata(&file).unwrap().len();
    sqlx::query("CREATE TABLE filler (b BLOB)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4096) \
         INSERT INTO filler SELECT randomblob(1024) FROM n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let size = std::fs::metadata(&file).unwrap().len();
        if size >= before + 4 * 1024 * 1024 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the database file is still {size} bytes, from {before}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
