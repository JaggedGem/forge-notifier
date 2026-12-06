use std::{
    fs::{File, OpenOptions},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions, types::Json};

use crate::{
    hypixel::Snapshot,
    timing::{Durations, SavedRecipe},
};

pub struct Store {
    connection: SqliteConnection,
    _lock: File,
}

#[derive(sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub profile_name: String,
    pub slot: i64,
    pub item_id: String,
    pub start_ms: i64,
    first_seen_ms: i64,
    baseline: bool,
    pub quick_forge_level: i64,
    pub recipe: Option<Json<SavedRecipe>>,
    pub api_finish_ms: Option<i64>,
    missing_ms: Option<i64>,
    pub attempts: u32,
}

impl Job {
    pub fn finish_ms(&self) -> Option<i64> {
        let recipe = &self.recipe.as_ref()?.recipe;
        self.api_finish_ms.or_else(|| {
            self.start_ms
                .checked_add(recipe.adjusted_ms(self.quick_forge_level))
        })
    }
}

impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5));
        let mut connection = SqliteConnection::connect_with(&options)
            .await
            .context("open SQLite database")?;
        let mut lock_path = path
            .canonicalize()
            .context("resolve SQLite database path")?
            .into_os_string();
        lock_path.push(".forge-notifier-lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .context("open notifier lock file")?;
        lock.try_lock()
            .context("lock the database for this notifier instance")?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut connection)
            .await?;
        Ok(Self {
            connection,
            _lock: lock,
        })
    }

    pub async fn observe(
        &mut self,
        player_uuid: &str,
        snapshot: &Snapshot,
        durations: &Durations,
        now: i64,
    ) -> Result<()> {
        let mut tx = self.connection.begin().await?;
        let baseline =
            sqlx::query("INSERT INTO observed_profiles VALUES (?, ?) ON CONFLICT DO NOTHING")
                .bind(player_uuid)
                .bind(&snapshot.profile_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1;

        for observed in snapshot.jobs.values() {
            let recipe = durations.get(&observed.id);
            let inserted = sqlx::query(
                "INSERT INTO forge_jobs (player_uuid, profile_id, profile_name, slot, item_id, start_ms,
                  first_seen_ms, baseline, quick_forge_level, recipe, api_finish_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(player_uuid).bind(&snapshot.profile_id).bind(&snapshot.profile_name)
            .bind(i64::from(observed.slot)).bind(&observed.id).bind(observed.start_ms)
            .bind(now).bind(baseline).bind(snapshot.quick_forge_level)
            .bind(recipe.as_ref().map(Json)).bind(observed.api_finish_ms)
            .execute(&mut *tx).await?.rows_affected() == 1;
            if inserted && recipe.is_none() {
                eprintln!(
                    "Unknown Forge duration for item ID {:?}. Waiting for a duration table update.",
                    observed.id
                );
            }
        }

        let tracking = sqlx::query_as::<_, Job>(
            "SELECT * FROM forge_jobs WHERE player_uuid = ? AND profile_id = ? AND state = 'tracking'",
        ).bind(player_uuid).bind(&snapshot.profile_id).fetch_all(&mut *tx).await?;
        for mut job in tracking {
            let observed = snapshot.jobs.get(&job.slot);
            if let Some(same) =
                observed.filter(|same| same.id == job.item_id && same.start_ms == job.start_ms)
            {
                job.missing_ms = None;
                job.api_finish_ms = same.api_finish_ms.or(job.api_finish_ms);
            } else {
                // A replacement can expose early slot reuse even after a poll gap or restart.
                let absent_since = observed
                    .filter(|other| other.start_ms >= job.start_ms)
                    .map_or(now, |other| now.min(other.start_ms));
                job.missing_ms = Some(
                    job.missing_ms
                        .map_or(absent_since, |first| first.min(absent_since)),
                );
            }
            if job.recipe.is_none() {
                job.recipe = durations.get(&job.item_id).map(Json);
            }

            let state = match job.finish_ms() {
                Some(finish) if job.baseline && finish <= job.first_seen_ms => "skipped",
                Some(finish)
                    if finish <= now && job.missing_ms.is_none_or(|missing| finish <= missing) =>
                {
                    "ready"
                }
                _ => "tracking",
            };
            sqlx::query("UPDATE forge_jobs SET profile_name = ?, recipe = ?, api_finish_ms = ?, missing_ms = ?, state = ? WHERE id = ?")
                .bind(&snapshot.profile_name).bind(&job.recipe).bind(job.api_finish_ms)
                .bind(job.missing_ms).bind(state).bind(job.id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn snapshot_jobs(&mut self, player: &str, snapshot: &Snapshot) -> Result<Vec<Job>> {
        let mut jobs = Vec::with_capacity(snapshot.jobs.len());
        for observed in snapshot.jobs.values() {
            let job = sqlx::query_as::<_, Job>(
                "SELECT * FROM forge_jobs WHERE player_uuid = ? AND profile_id = ? AND slot = ?
                 AND item_id = ? AND start_ms = ?",
            )
            .bind(player)
            .bind(&snapshot.profile_id)
            .bind(i64::from(observed.slot))
            .bind(&observed.id)
            .bind(observed.start_ms)
            .fetch_one(&mut self.connection)
            .await?;
            jobs.push(job);
        }
        Ok(jobs)
    }

    pub async fn next_job_attempt(&mut self, player: &str, dry_run: bool) -> Result<Option<i64>> {
        let next: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(retry_at_ms) FROM forge_jobs WHERE player_uuid = ? AND state = 'ready'
             AND (? = 0 OR previewed_at_ms IS NULL)",
        )
        .bind(player)
        .bind(dry_run)
        .fetch_one(&mut self.connection)
        .await?;
        Ok(if dry_run { next.map(|_| 0) } else { next })
    }

    pub async fn discord_resume_ms(&mut self) -> Result<i64> {
        let resume: Option<i64> =
            sqlx::query_scalar("SELECT resume_ms FROM discord_throttle WHERE singleton = 1")
                .fetch_optional(&mut self.connection)
                .await?;
        Ok(resume.unwrap_or_default())
    }

    pub async fn due_job(&mut self, player: &str, dry_run: bool, now: i64) -> Result<Option<Job>> {
        Ok(sqlx::query_as::<_, Job>(
            "SELECT * FROM forge_jobs WHERE player_uuid = ? AND state = 'ready'
              AND CASE WHEN ? THEN previewed_at_ms IS NULL ELSE retry_at_ms <= ? END
             ORDER BY retry_at_ms, start_ms, id LIMIT 1",
        )
        .bind(player)
        .bind(dry_run)
        .bind(now)
        .fetch_optional(&mut self.connection)
        .await?)
    }

    pub async fn throttle_discord(&mut self, resume: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO discord_throttle VALUES (1, ?) ON CONFLICT(singleton)
             DO UPDATE SET resume_ms = MAX(resume_ms, excluded.resume_ms)",
        )
        .bind(resume)
        .execute(&mut self.connection)
        .await?;
        Ok(())
    }

    pub async fn reserve_mention(
        &mut self,
        user_id: &str,
        dry_run: bool,
        now: i64,
        resume: i64,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO discord_mentions VALUES (?, ?, ?) ON CONFLICT(user_id, dry_run)
             DO UPDATE SET resume_ms = excluded.resume_ms WHERE discord_mentions.resume_ms <= ?",
        )
        .bind(user_id)
        .bind(dry_run)
        .bind(resume)
        .bind(now)
        .execute(&mut self.connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn settle_mention(
        &mut self,
        user_id: &str,
        reservation: i64,
        resume: i64,
    ) -> Result<()> {
        sqlx::query("UPDATE discord_mentions SET resume_ms = ? WHERE user_id = ? AND dry_run = 0 AND resume_ms = ?")
            .bind(resume).bind(user_id).bind(reservation).execute(&mut self.connection).await?;
        Ok(())
    }

    pub async fn retry(&mut self, id: i64, at: i64) -> Result<()> {
        sqlx::query("UPDATE forge_jobs SET attempts = attempts + 1, retry_at_ms = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(&mut self.connection)
            .await?;
        Ok(())
    }

    pub async fn delivered(&mut self, id: i64, message_id: &str, now: i64) -> Result<()> {
        sqlx::query("UPDATE forge_jobs SET state = 'delivered', discord_message_id = ?, delivered_at_ms = ? WHERE id = ?")
            .bind(message_id).bind(now).bind(id).execute(&mut self.connection).await?;
        Ok(())
    }

    pub async fn previewed(&mut self, id: i64, now: i64) -> Result<()> {
        sqlx::query("UPDATE forge_jobs SET previewed_at_ms = ? WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(&mut self.connection)
            .await?;
        Ok(())
    }
}
