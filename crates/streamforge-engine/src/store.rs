use std::{path::Path, time::Duration};

use serde_json::{Value, json};
use sqlx::{
    Connection, Row, Sqlite, SqliteConnection, SqlitePool, Transaction,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
    },
};
use streamforge_core::{
    Code, Error, Result,
    config::Limits,
    model::{Artifact, Format, Job, JobRequest, Progress, QualitySelection, State, now_ms},
};
use uuid::Uuid;

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    limits: Limits,
}

pub struct Work {
    pub job: Job,
    pub request: JobRequest,
}

pub struct Notification {
    pub id: String,
    pub tenant: String,
    pub payload: Value,
    pub attempts: u32,
}

fn db(err: sqlx::Error) -> Error {
    tracing::error!(db_code = ?err.as_database_error().and_then(|e| e.code()), "SQLite operation failed");
    Error::new(Code::Storage, "Database operation failed")
}

fn missing() -> Error {
    Error::new(Code::NotFound, "Job not found")
}

pub fn phase(name: &str) -> Progress {
    Progress {
        phase: name.to_owned(),
        downloaded_bytes: 0,
        total_bytes: None,
        processing_percent: None,
    }
}

pub fn decode(row: &SqliteRow) -> Result<Job> {
    let get = |name| row.try_get::<String, _>(name).map_err(db);
    let mut pinned: Vec<Value> = serde_json::from_str(&get("selected_formats")?)?;
    let quality_selection = pinned
        .first_mut()
        .and_then(Value::as_object_mut)
        .and_then(|first| first.remove("quality_selection"))
        .map(serde_json::from_value)
        .transpose()?;
    let selected_formats = pinned
        .into_iter()
        .map(serde_json::from_value)
        .collect::<std::result::Result<Vec<Format>, _>>()?;
    Ok(Job {
        id: Uuid::parse_str(&get("id")?).map_err(|_| Error::internal())?,
        state: get("state")?.parse()?,
        priority: row.try_get("priority").map_err(db)?,
        attempts: row.try_get("attempts").map_err(db)?,
        cancel_requested: row.try_get::<i64, _>("cancel_requested").map_err(db)? != 0,
        created_at_ms: row.try_get("created_at").map_err(db)?,
        updated_at_ms: row.try_get("updated_at").map_err(db)?,
        finished_at_ms: row.try_get("finished_at").map_err(db)?,
        expires_at_ms: row.try_get("expires_at").map_err(db)?,
        progress: serde_json::from_str(&get("progress")?)?,
        error: row
            .try_get::<Option<String>, _>("error")
            .map_err(db)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?,
        selected_formats,
        quality_selection,
        artifacts: serde_json::from_str(&get("artifacts")?)?,
    })
}

impl Store {
    pub async fn open(path: &Path, limits: Limits) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(4));
        // Migrate on one connection before building the pool. Other SQLite
        // sessions must not cache the v1 column layout across ALTER TABLE.
        let mut migration = SqliteConnection::connect_with(&options).await.map_err(db)?;
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut migration)
            .await
            .map_err(db)?;
        if version > 2 {
            return Err(Error::new(
                Code::Storage,
                "The database schema is newer than this binary",
            ));
        }
        if version < 2 {
            let mut tx = migration.begin().await.map_err(db)?;
            if version == 0 {
                sqlx::raw_sql(include_str!("schema.sql"))
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
            sqlx::query("ALTER TABLE jobs ADD COLUMN selected_formats TEXT NOT NULL DEFAULT '[]'")
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            sqlx::query("PRAGMA user_version=2")
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            tx.commit().await.map_err(db)?;
        }
        migration.close().await.map_err(db)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(6)
            .acquire_timeout(Duration::from_secs(6))
            .connect_with(options)
            .await
            .map_err(db)?;
        Ok(Self { pool, limits })
    }

    pub async fn healthy(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    pub async fn recover(&self) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // This is executed under the data directory's exclusive process lock.
        let now = now_ms();
        let cancelled = sqlx::query(
            "UPDATE jobs SET state='cancelled', finished_at=?, updated_at=?, progress=?, error=?,
             cleanup_needed=1 WHERE state='running' AND cancel_requested=1 RETURNING *",
        )
        .bind(now)
        .bind(now)
        .bind(serde_json::to_string(&phase("cancelled"))?)
        .bind(serde_json::to_string(&Error::cancelled())?)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        for row in cancelled {
            enqueue_event(&mut tx, &row).await?;
        }
        sqlx::query(
            "UPDATE jobs SET state='queued', updated_at=?, next_at=?, attempts=max(0,attempts-1),
             progress=?, error=NULL WHERE state='running'",
        )
        .bind(now)
        .bind(now)
        .bind(serde_json::to_string(&phase("recovered"))?)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    pub async fn put(
        &self,
        tenant: &str,
        request: &JobRequest,
        key: Option<&str>,
    ) -> Result<(Job, bool)> {
        let serialized = serde_json::to_string(request)?;
        // The reservation/quota predicates and the write are one SQLite statement.
        let row = sqlx::query(
            "INSERT INTO jobs (id,tenant,request,idempotency_key,state,priority,created_at,updated_at,next_at,progress)
             SELECT ?,?,?,?,'queued',?,?,?,?,?
             WHERE (SELECT count(*) FROM jobs WHERE tenant=? AND state IN ('queued','running')) < ?
               AND (SELECT count(*) FROM jobs WHERE state IN ('queued','running')) < ?
               AND (SELECT count(*) FROM jobs) < ?
             ON CONFLICT(tenant,idempotency_key) DO NOTHING RETURNING *")
            .bind(Uuid::new_v4().to_string()).bind(tenant).bind(&serialized).bind(key).bind(request.priority)
            .bind(now_ms()).bind(now_ms()).bind(now_ms()).bind(serde_json::to_string(&phase("queued"))?)
            .bind(tenant).bind(self.limits.per_tenant_queue).bind(self.limits.max_active_jobs).bind(self.limits.max_records)
            .fetch_optional(&self.pool).await.map_err(db)?;
        if let Some(row) = row {
            return Ok((decode(&row)?, true));
        }
        if let Some(key) = key
            && let Some(row) =
                sqlx::query("SELECT * FROM jobs WHERE tenant=? AND idempotency_key=?")
                    .bind(tenant)
                    .bind(key)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(db)?
        {
            if row.try_get::<String, _>("request").map_err(db)? != serialized {
                return Err(Error::new(
                    Code::Conflict,
                    "Idempotency key already used for a different request",
                ));
            }
            return Ok((decode(&row)?, false));
        }
        Err(Error::new(
            Code::RateLimited,
            "The job queue or retained history is at capacity",
        ))
    }

    pub async fn get(&self, tenant: &str, id: Uuid) -> Result<Job> {
        let row = sqlx::query("SELECT * FROM jobs WHERE tenant=? AND id=?")
            .bind(tenant)
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?
            .ok_or_else(missing)?;
        decode(&row)
    }

    pub async fn list(&self, tenant: &str, limit: u32, offset: u32) -> Result<Vec<Job>> {
        let rows = sqlx::query(
            "SELECT * FROM jobs WHERE tenant=? ORDER BY created_at DESC,id DESC LIMIT ? OFFSET ?",
        )
        .bind(tenant)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(decode).collect()
    }

    pub async fn claim(&self) -> Result<Option<Work>> {
        let now = now_ms();
        let reservation = self.limits.reservation_bytes() as i64;
        let row = sqlx::query(
            "UPDATE jobs SET state='running', updated_at=?, attempts=attempts+1, held_bytes=?, progress=?, error=NULL
             WHERE id=(SELECT j.id FROM jobs j WHERE j.state='queued' AND j.cancel_requested=0 AND j.next_at<=?
               AND (?+(SELECT COALESCE(sum(held_bytes),0) FROM jobs)-j.held_bytes <= ?)
               AND (SELECT count(*) FROM jobs a WHERE a.tenant=j.tenant AND a.state='running') < ?
               ORDER BY j.priority + ((? - j.created_at)/60000) DESC, j.created_at,j.id LIMIT 1)
             RETURNING *")
            .bind(now).bind(reservation).bind(serde_json::to_string(&phase("extracting"))?)
            .bind(now).bind(reservation).bind(self.limits.max_storage_bytes as i64)
            .bind(self.limits.per_tenant_running).bind(now)
            .fetch_optional(&self.pool).await.map_err(db)?;
        row.map(|row| {
            let job = decode(&row)?;
            let request: String = row.try_get("request").map_err(db)?;
            Ok(Work {
                job,
                request: serde_json::from_str(&request)?,
            })
        })
        .transpose()
    }

    pub async fn cancel(&self, tenant: &str, id: Uuid) -> Result<Job> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let now = now_ms();
        let row = sqlx::query(
            "UPDATE jobs SET cancel_requested=1, updated_at=?,
             finished_at=CASE WHEN state='queued' THEN ? ELSE finished_at END,
             cleanup_needed=CASE WHEN state='queued' AND held_bytes>0 THEN 1 ELSE cleanup_needed END,
             progress=CASE WHEN state='queued' THEN ? ELSE progress END,
             error=CASE WHEN state='queued' THEN ? ELSE error END,
             state=CASE WHEN state='queued' THEN 'cancelled' ELSE state END
             WHERE id=? AND tenant=? AND state IN ('queued','running') RETURNING *")
            .bind(now).bind(now).bind(serde_json::to_string(&phase("cancelled"))?).bind(serde_json::to_string(&Error::cancelled())?)
            .bind(id.to_string()).bind(tenant).fetch_optional(&mut *tx).await.map_err(db)?;
        if let Some(row) = row {
            let job = decode(&row)?;
            if job.state == State::Cancelled {
                enqueue_event(&mut tx, &row).await?;
            }
            tx.commit().await.map_err(db)?;
            return Ok(job);
        }
        tx.rollback().await.map_err(db)?;
        let existing = self.get(tenant, id).await?;
        if existing.state == State::Cancelled {
            Ok(existing)
        } else {
            Err(Error::new(
                Code::Conflict,
                "Job has already reached a terminal state",
            ))
        }
    }

    pub async fn pin_formats(
        &self,
        id: Uuid,
        formats: &[Format],
        quality_selection: Option<QualitySelection>,
    ) -> Result<()> {
        let mut pinned = serde_json::to_value(formats)?;
        if let Some(quality) = quality_selection {
            // Decorate the first descriptor in the existing JSON array. Legacy
            // rows and Format readers need no SQL or representation migration.
            let first = pinned
                .as_array_mut()
                .and_then(|formats| formats.first_mut())
                .and_then(Value::as_object_mut)
                .ok_or_else(Error::internal)?;
            first.insert("quality_selection".into(), serde_json::to_value(quality)?);
        }
        let result = sqlx::query(
            "UPDATE jobs SET selected_formats=?, updated_at=?
             WHERE state='running' AND cancel_requested=0 AND selected_formats='[]' AND id=?",
        )
        .bind(serde_json::to_string(&pinned)?)
        .bind(now_ms())
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        if result.rows_affected() != 1 {
            return Err(Error::cancelled());
        }
        Ok(())
    }

    pub async fn checkpoint(&self, id: Uuid, progress: &Progress) -> Result<bool> {
        let id = id.to_string();
        let payload = serde_json::to_string(progress)?;
        sqlx::query("UPDATE jobs SET progress=?,updated_at=? WHERE id=? AND state='running' AND progress<>?")
            .bind(&payload).bind(now_ms()).bind(&id).bind(&payload).execute(&self.pool).await.map_err(db)?;
        let value: i64 = sqlx::query_scalar("SELECT cancel_requested FROM jobs WHERE id=?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        Ok(value != 0)
    }

    pub async fn retry(&self, id: Uuid, error: Option<&Error>, delay_ms: i64) -> Result<bool> {
        let now = now_ms();
        let update = sqlx::query(
            "UPDATE jobs SET state='queued', updated_at=?, next_at=?, progress=?, error=?,
             attempts=CASE WHEN ? THEN max(0,attempts-1) ELSE attempts END
             WHERE id=? AND state='running' AND cancel_requested=0",
        )
        .bind(now)
        .bind(now + delay_ms)
        .bind(serde_json::to_string(&phase("retry_wait"))?)
        .bind(error.map(serde_json::to_string).transpose()?)
        .bind(error.is_none())
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(update.rows_affected() == 1)
    }

    pub async fn finish(
        &self,
        id: Uuid,
        attempt: u32,
        outcome: &Result<Vec<Artifact>>,
        progress: &Progress,
    ) -> Result<Option<State>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let now = now_ms();
        let expires_at = now + (self.limits.result_ttl_seconds * 1_000) as i64;
        let id = id.to_string();
        let mut progress = progress.clone();
        let row = match outcome {
            Ok(artifacts) => {
                let bytes = artifacts.iter().map(|a| a.bytes).sum::<u64>() as i64;
                progress.phase = "completed".into();
                progress.processing_percent = progress.processing_percent.map(|_| 100);
                sqlx::query(
                    "UPDATE jobs SET state='completed',finished_at=?,updated_at=?,expires_at=?,progress=?,
                     error=NULL,artifacts=?,held_bytes=? WHERE id=? AND state='running' AND attempts=? AND cancel_requested=0 RETURNING *")
                    .bind(now).bind(now).bind(expires_at).bind(serde_json::to_string(&progress)?)
                    .bind(serde_json::to_string(artifacts)?).bind(bytes).bind(&id).bind(attempt)
                    .fetch_optional(&mut *tx).await.map_err(db)?
            }
            Err(error) => {
                progress.phase = "failed".into();
                sqlx::query(
                    "UPDATE jobs SET state='failed',finished_at=?,updated_at=?,progress=?,error=?,cleanup_needed=1
                     WHERE id=? AND state='running' AND attempts=? AND cancel_requested=0 RETURNING *")
                    .bind(now).bind(now).bind(serde_json::to_string(&progress)?)
                    .bind(serde_json::to_string(error)?).bind(&id).bind(attempt)
                    .fetch_optional(&mut *tx).await.map_err(db)?
            }
        };
        let row = if row.is_some() {
            row
        } else {
            progress.phase = "cancelled".into();
            sqlx::query(
                "UPDATE jobs SET state='cancelled',finished_at=?,updated_at=?,progress=?,error=?,cleanup_needed=1
                 WHERE id=? AND state='running' AND attempts=? AND cancel_requested=1 RETURNING *")
                .bind(now).bind(now).bind(serde_json::to_string(&progress)?)
                .bind(serde_json::to_string(&Error::cancelled())?).bind(&id).bind(attempt)
                .fetch_optional(&mut *tx).await.map_err(db)?
        };
        let Some(row) = row else {
            // A commit acknowledgement can be lost. Do not write another
            // event or replace an already durable terminal result. A job that
            // has been requeued/reclaimed is no longer this attempt's to finish.
            let existing: Option<(String, u32)> =
                sqlx::query_as("SELECT state,attempts FROM jobs WHERE id=?")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db)?;
            let state = match existing {
                Some((state, attempts)) => {
                    let state: State = state.parse()?;
                    if state == State::Running && attempts == attempt {
                        return Err(Error::internal());
                    }
                    state.terminal().then_some(state)
                }
                None => None,
            };
            tx.commit().await.map_err(db)?;
            return Ok(state);
        };
        let state = decode(&row)?.state;
        enqueue_event(&mut tx, &row).await?;
        tx.commit().await.map_err(db)?;
        Ok(Some(state))
    }

    pub async fn expiring(&self) -> Result<Vec<Uuid>> {
        let now = now_ms();
        sqlx::query(
            "UPDATE jobs SET state='expired',updated_at=?,artifacts='[]',progress=?,cleanup_needed=1
             WHERE state='completed' AND expires_at<=?")
            .bind(now).bind(serde_json::to_string(&phase("expired"))?).bind(now)
            .execute(&self.pool).await.map_err(db)?;
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM jobs WHERE cleanup_needed=1 LIMIT 256")
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        ids.iter()
            .map(|s| Uuid::parse_str(s).map_err(|_| Error::internal()))
            .collect()
    }

    pub async fn cleaned(&self, id: Uuid) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET cleanup_needed=0,held_bytes=0 WHERE id=? AND cleanup_needed=1",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    pub async fn prune(&self) -> Result<()> {
        let cutoff = now_ms() - (self.limits.history_ttl_seconds * 1_000) as i64;
        sqlx::query("DELETE FROM jobs WHERE state IN ('cancelled','failed','expired') AND cleanup_needed=0 AND finished_at<?")
            .bind(cutoff).execute(&self.pool).await.map_err(db)?;
        Ok(())
    }

    pub async fn next_event(&self) -> Result<Option<Notification>> {
        let row = sqlx::query("SELECT job_id,tenant,payload,attempts FROM outbox WHERE next_at<=? ORDER BY next_at,job_id LIMIT 1")
            .bind(now_ms()).fetch_optional(&self.pool).await.map_err(db)?;
        row.map(|r| {
            let p: String = r.try_get("payload").map_err(db)?;
            Ok(Notification {
                id: r.try_get("job_id").map_err(db)?,
                tenant: r.try_get("tenant").map_err(db)?,
                payload: serde_json::from_str(&p)?,
                attempts: r.try_get("attempts").map_err(db)?,
            })
        })
        .transpose()
    }

    pub async fn event_result(&self, n: &Notification, retry: bool) -> Result<()> {
        if retry && n.attempts < 5 {
            let next_at = now_ms() + (5_000_i64 << n.attempts);
            sqlx::query("UPDATE outbox SET attempts=attempts+1,next_at=? WHERE job_id=?")
                .bind(next_at)
                .bind(&n.id)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        } else {
            sqlx::query("DELETE FROM outbox WHERE job_id=?")
                .bind(&n.id)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        }
        Ok(())
    }

    pub async fn metrics(&self) -> Result<(Vec<(String, i64)>, i64)> {
        let rows =
            sqlx::query_as::<_, (String, i64)>("SELECT state,count(*) FROM jobs GROUP BY state")
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        let occupied = sqlx::query_scalar("SELECT COALESCE(sum(held_bytes),0) FROM jobs")
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        Ok((rows, occupied))
    }
}

async fn enqueue_event(tx: &mut Transaction<'_, Sqlite>, row: &SqliteRow) -> Result<()> {
    let job = decode(row)?;
    let tenant: String = row.try_get("tenant").map_err(db)?;
    let payload =
        json!({"event": format!("job.{}", job.state.as_str()), "event_id": job.id, "job": job});
    sqlx::query("INSERT INTO outbox (job_id,tenant,payload,next_at) VALUES (?,?,?,?) ON CONFLICT DO NOTHING")
        .bind(job.id.to_string()).bind(tenant).bind(payload.to_string()).bind(now_ms())
        .execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamforge_core::model::Output;

    fn request(priority: i8) -> JobRequest {
        JobRequest {
            url: "https://fixtures.example.org/media.bin".into(),
            format_ids: vec![],
            output: Output::Original,
            max_output_bytes: None,
            audio_only: false,
            transcode: false,
            caption_ids: vec![],
            include_thumbnail: false,
            priority,
        }
    }

    async fn database() -> (std::path::PathBuf, Store) {
        let path = std::env::temp_dir().join(format!("streamforge-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&path).await.unwrap();
        let db = Store::open(&path.join("test.sqlite"), Limits::default())
            .await
            .unwrap();
        (path, db)
    }

    #[tokio::test]
    async fn quality_explanation_is_atomic_with_pins_and_old_requests_keep_idempotency() {
        use streamforge_core::model::{Protocol, QualitySelectionReason};

        let (path, store) = database().await;
        let old_json = r#"{"url":"https://fixtures.example.org/media.bin","format_ids":[],"output":"original","audio_only":false,"transcode":false,"caption_ids":[],"include_thumbnail":false,"priority":0}"#;
        let request = request(0);
        assert_eq!(serde_json::to_string(&request).unwrap(), old_json);
        assert!(serde_json::from_str::<JobRequest>(old_json).unwrap().max_output_bytes.is_none());
        let (job, _) = store.put("alpha", &request, Some("legacy")).await.unwrap();
        assert!(job.quality_selection.is_none());
        let (same, inserted) = store.put("alpha", &request, Some("legacy")).await.unwrap();
        assert_eq!(same.id, job.id);
        assert!(!inserted);
        let mut other_request = request.clone();
        other_request.max_output_bytes = Some(49_000_000);
        assert_eq!(request.media_limit(1_073_741_824), 1_073_741_824);
        assert_eq!(other_request.media_limit(1_073_741_824), 49_000_000);
        assert_eq!(other_request.media_limit(40_000_000), 40_000_000);
        assert_eq!(store.put("alpha", &other_request, Some("legacy")).await.unwrap_err().code, Code::Conflict);

        assert_eq!(store.claim().await.unwrap().unwrap().job.id, job.id);
        let info = QualitySelection {
            selected_resolution: 720,
            highest_compatible_resolution: 1080,
            max_output_bytes: 49_000_000,
            reason: QualitySelectionReason::SizeLimit,
        };
        let format = Format::new("ext-136", Protocol::Http);
        store.pin_formats(job.id, &[format], Some(info)).await.unwrap();
        let raw: String = sqlx::query_scalar("SELECT selected_formats FROM jobs WHERE id=?")
            .bind(job.id.to_string())
            .fetch_one(&store.pool)
            .await
            .unwrap();
        // An older reader of the selected-format data can still recover the pin.
        assert_eq!(serde_json::from_str::<Vec<Format>>(&raw).unwrap()[0].id, "ext-136");
        store.recover().await.unwrap();
        let recovered = store.claim().await.unwrap().unwrap();
        assert_eq!(recovered.job.quality_selection, Some(info));
        assert_eq!(recovered.job.selected_formats[0].id, "ext-136");
        assert!(serde_json::to_value(recovered.job).unwrap()["selected_formats"][0]
            .get("quality_selection").is_none());
        store.pool.close().await;
        tokio::fs::remove_dir_all(path).await.unwrap();
    }

    #[tokio::test]
    async fn queue_is_prioritized_and_claim_is_atomic() {
        let (path, db) = database().await;
        let low = db.put("alpha", &request(-5), None).await.unwrap().0;
        let high = db.put("alpha", &request(8), None).await.unwrap().0;
        let mid = db.put("alpha", &request(2), None).await.unwrap().0;
        assert_eq!(db.claim().await.unwrap().unwrap().job.id, high.id);
        let (a, b) = tokio::join!(db.claim(), db.claim());
        let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].job.id, mid.id);
        assert_eq!(db.get("alpha", low.id).await.unwrap().state, State::Queued);
        assert_eq!(
            db.get("beta", low.id).await.unwrap_err().code,
            Code::NotFound
        );
        db.pool.close().await;
        tokio::fs::remove_dir_all(path).await.unwrap();
    }

    #[tokio::test]
    async fn finishing_an_attempt_twice_does_not_replace_the_result_or_renotify() {
        let (path, db) = database().await;
        let job = db.put("alpha", &request(0), None).await.unwrap().0;
        let work = db.claim().await.unwrap().unwrap();
        let attempt = work.job.attempts;
        let outcome = Ok(vec![Artifact {
            id: "media".into(),
            name: "media.bin".into(),
            content_type: "application/octet-stream".into(),
            bytes: 42,
            media: None,
        }]);
        let progress = phase("publishing");
        assert_eq!(
            db.finish(job.id, attempt + 1, &outcome, &progress).await.unwrap(),
            None,
        );
        assert_eq!(db.get("alpha", job.id).await.unwrap().state, State::Running);
        assert_eq!(
            db.finish(job.id, attempt, &outcome, &progress).await.unwrap(),
            Some(State::Completed),
        );
        let notice = db.next_event().await.unwrap().unwrap();
        assert_eq!(notice.payload["event"], "job.completed");
        db.event_result(&notice, false).await.unwrap();

        assert_eq!(
            db.finish(job.id, attempt, &Err(Error::internal()), &progress).await.unwrap(),
            Some(State::Completed),
        );
        let finished = db.get("alpha", job.id).await.unwrap();
        assert_eq!(finished.artifacts[0].bytes, 42);
        assert!(finished.error.is_none());
        assert_eq!(db.metrics().await.unwrap().1, 42);
        assert!(db.next_event().await.unwrap().is_none());

        db.pool.close().await;
        tokio::fs::remove_dir_all(path).await.unwrap();
    }

    #[tokio::test]
    async fn reboot_requeues_a_running_job_and_finalizes_cancellation() {
        let (path, db) = database().await;
        let a = db.put("alpha", &request(0), Some("keep")).await.unwrap().0;
        let b = db.put("beta", &request(0), Some("cancel")).await.unwrap().0;
        assert!(db.claim().await.unwrap().is_some());
        assert!(db.claim().await.unwrap().is_some());
        let b = db.cancel("beta", b.id).await.unwrap();
        assert!(b.cancel_requested);
        db.pool.close().await;
        let reopened = Store::open(&path.join("test.sqlite"), Limits::default())
            .await
            .unwrap();
        reopened.recover().await.unwrap();
        let a = reopened.get("alpha", a.id).await.unwrap();
        assert_eq!(a.state, State::Queued);
        assert_eq!(a.attempts, 0);
        assert_eq!(
            reopened.get("beta", b.id).await.unwrap().state,
            State::Cancelled
        );
        let event = reopened.next_event().await.unwrap().unwrap();
        assert_eq!(event.id, b.id.to_string());
        assert_eq!(event.payload["event"], "job.cancelled");
        reopened.pool.close().await;
        tokio::fs::remove_dir_all(path).await.unwrap();
    }
}
