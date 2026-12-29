use crate::studio::model::{
    EpisodeSummary, Job, JobStatus, Project, ProjectSettings, Source, SourceSummary, StudioEpisode,
    StudioEpisodeStatus,
};
use rusqlite::types::Type;
use rusqlite::{params, Connection, OptionalExtension, Result};
use std::borrow::Borrow;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Configure une connexion SQLite pour un accès concurrent sûr (WAL, clés étrangères, busy_timeout).
pub fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

/// Crée les tables et index du module Studio sans modifier aucune table existante.
pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS studio_projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            settings_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_studio_projects_updated_at ON studio_projects(updated_at);

        CREATE TABLE IF NOT EXISTS studio_sources (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES studio_projects(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            origin TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_studio_sources_project_id ON studio_sources(project_id);

        CREATE TABLE IF NOT EXISTS studio_episodes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES studio_projects(id) ON DELETE CASCADE,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL,
            status TEXT NOT NULL,
            script_json TEXT,
            audio_path TEXT,
            library_episode_id INTEGER REFERENCES episodes(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_studio_episodes_project_id ON studio_episodes(project_id);
        CREATE INDEX IF NOT EXISTS idx_studio_episodes_library_id ON studio_episodes(library_episode_id);

        CREATE TABLE IF NOT EXISTS studio_jobs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES studio_projects(id) ON DELETE CASCADE,
            episode_id INTEGER REFERENCES studio_episodes(id) ON DELETE SET NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            current_step TEXT NOT NULL DEFAULT '',
            progress_done INTEGER NOT NULL DEFAULT 0,
            progress_total INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            checkpoint_json TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_studio_jobs_project_id ON studio_jobs(project_id);
        CREATE INDEX IF NOT EXISTS idx_studio_jobs_status ON studio_jobs(status);

        CREATE TABLE IF NOT EXISTS studio_project_state (
            project_id INTEGER PRIMARY KEY REFERENCES studio_projects(id) ON DELETE CASCADE,
            sources_fingerprint TEXT NOT NULL DEFAULT '',
            plan_fingerprint TEXT NOT NULL DEFAULT '',
            prepared_sources_json TEXT,
            series_plan_json TEXT,
            line_seed_overrides_json TEXT NOT NULL DEFAULT '{}',
            updated_at INTEGER NOT NULL
        );
        ",
    )?;
    Ok(())
}

/// État persistant d'un projet Studio partagé entre les tâches :
/// sources condensées, plan de série (avec empreintes d'invalidation) et surcharges de graines par réplique.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectStateRow {
    pub project_id: i64,
    pub sources_fingerprint: String,
    pub plan_fingerprint: String,
    pub prepared_sources_json: Option<String>,
    pub series_plan_json: Option<String>,
    pub line_seed_overrides_json: String,
    pub updated_at: i64,
}

/// Accès SQLite aux données Studio.
/// Peut posséder sa propre connexion (`StudioStore`) pour un fil de fond,
/// ou emprunter celle de `Database` (`StudioStore<&Connection>`).
pub struct StudioStore<C = Connection> {
    conn: C,
}

impl StudioStore<Connection> {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        configure_connection(&conn)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        migrate(&conn)?;
        Ok(Self { conn })
    }
}

#[cfg(test)]
impl<'a> StudioStore<&'a Connection> {
    pub fn from_ref(conn: &'a Connection) -> Self {
        Self { conn }
    }
}

impl<C: Borrow<Connection>> StudioStore<C> {
    fn conn(&self) -> &Connection {
        self.conn.borrow()
    }

    // --- Projets ---

    pub fn insert_project(&self, project: &Project) -> Result<i64> {
        let settings_json = serde_json::to_string(&project.settings).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Impossible de sérialiser les réglages du projet : {e}"),
            )))
        })?;
        self.conn().execute(
            "INSERT INTO studio_projects (title, description, settings_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project.title,
                project.description,
                settings_json,
                project.created_at,
                project.updated_at
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    pub fn get_project(&self, id: i64) -> Result<Option<Project>> {
        self.conn()
            .query_row(
                "SELECT id, title, description, settings_json, created_at, updated_at
                 FROM studio_projects WHERE id = ?1",
                params![id],
                Self::map_project,
            )
            .optional()
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, title, description, settings_json, created_at, updated_at
             FROM studio_projects ORDER BY updated_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], Self::map_project)?;
        rows.collect()
    }

    pub fn update_project(&self, project: &Project) -> Result<()> {
        let settings_json = serde_json::to_string(&project.settings).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Impossible de sérialiser les réglages du projet : {e}"),
            )))
        })?;
        self.conn().execute(
            "UPDATE studio_projects
             SET title = ?1, description = ?2, settings_json = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                project.title,
                project.description,
                settings_json,
                project.updated_at,
                project.id
            ],
        )?;
        Ok(())
    }

    /// Supprime le projet et, par cascade SQL, ses sources, épisodes Studio et tâches.
    /// Ne supprime jamais aucun fichier audio sur le disque.
    pub fn delete_project(&self, id: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM studio_projects WHERE id = ?1", params![id])?;
        Ok(())
    }

    // --- Sources ---

    pub fn insert_source(&self, source: &Source) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO studio_sources (project_id, kind, title, origin, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                source.project_id,
                source.kind.as_str(),
                source.title,
                source.origin,
                source.content,
                source.created_at
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    #[cfg(test)]
    pub fn get_source(&self, id: i64) -> Result<Option<Source>> {
        self.conn()
            .query_row(
                "SELECT id, project_id, kind, title, origin, content, created_at
                 FROM studio_sources WHERE id = ?1",
                params![id],
                Self::map_source,
            )
            .optional()
    }

    pub fn list_sources_for_project(&self, project_id: i64) -> Result<Vec<Source>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, project_id, kind, title, origin, content, created_at
             FROM studio_sources WHERE project_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![project_id], Self::map_source)?;
        rows.collect()
    }

    /// Liste légère des sources sans transférer leur colonne `content`.
    pub fn list_source_summaries_for_project(&self, project_id: i64) -> Result<Vec<SourceSummary>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, kind, title, LENGTH(content)
             FROM studio_sources WHERE project_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![project_id], |r| {
            let kind_raw: String = r.get(1)?;
            let chars_len: i64 = r.get(3)?;
            Ok(SourceSummary {
                id: r.get(0)?,
                kind: Self::parse_column(1, kind_raw)?,
                title: r.get(2)?,
                content_chars: usize::try_from(chars_len.max(0)).unwrap_or(0),
            })
        })?;
        rows.collect()
    }

    pub fn delete_source(&self, id: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM studio_sources WHERE id = ?1", params![id])?;
        Ok(())
    }

    // --- Épisodes Studio ---

    pub fn insert_episode(&self, ep: &StudioEpisode) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO studio_episodes
                (project_id, episode_number, title, status, script_json, audio_path,
                 library_episode_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                ep.project_id,
                ep.episode_number,
                ep.title,
                ep.status.as_str(),
                ep.script_json,
                ep.audio_path,
                ep.library_episode_id,
                ep.created_at,
                ep.updated_at
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    pub fn get_episode(&self, id: i64) -> Result<Option<StudioEpisode>> {
        self.conn()
            .query_row(
                "SELECT id, project_id, episode_number, title, status, script_json, audio_path,
                        library_episode_id, created_at, updated_at
                 FROM studio_episodes WHERE id = ?1",
                params![id],
                Self::map_episode,
            )
            .optional()
    }

    pub fn list_episodes_for_project(&self, project_id: i64) -> Result<Vec<StudioEpisode>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, project_id, episode_number, title, status, script_json, audio_path,
                    library_episode_id, created_at, updated_at
             FROM studio_episodes WHERE project_id = ?1 ORDER BY episode_number ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![project_id], Self::map_episode)?;
        rows.collect()
    }

    /// Liste légère des épisodes sans transférer `script_json`.
    pub fn list_episode_summaries_for_project(
        &self,
        project_id: i64,
    ) -> Result<Vec<EpisodeSummary>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, episode_number, title, status,
                    (script_json IS NOT NULL AND TRIM(script_json) != '') AS has_script,
                    audio_path, library_episode_id
             FROM studio_episodes WHERE project_id = ?1 ORDER BY episode_number ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![project_id], |r| {
            let status_raw: String = r.get(3)?;
            let has_script: i64 = r.get(4)?;
            Ok(EpisodeSummary {
                id: r.get(0)?,
                episode_number: r.get(1)?,
                title: r.get(2)?,
                status: Self::parse_column(3, status_raw)?,
                has_script: has_script != 0,
                audio_path: r.get(5)?,
                library_episode_id: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn update_episode(&self, ep: &StudioEpisode) -> Result<()> {
        self.conn().execute(
            "UPDATE studio_episodes
             SET episode_number = ?1, title = ?2, status = ?3, script_json = ?4,
                 audio_path = ?5, library_episode_id = ?6, updated_at = ?7
             WHERE id = ?8",
            params![
                ep.episode_number,
                ep.title,
                ep.status.as_str(),
                ep.script_json,
                ep.audio_path,
                ep.library_episode_id,
                ep.updated_at,
                ep.id
            ],
        )?;
        Ok(())
    }

    pub fn delete_episode(&self, id: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM studio_episodes WHERE id = ?1", params![id])?;
        Ok(())
    }

    // --- Tâches (Jobs) ---

    pub fn insert_job(&self, job: &Job) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO studio_jobs
                (project_id, episode_id, kind, status, current_step, progress_done,
                 progress_total, error, checkpoint_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                job.project_id,
                job.episode_id,
                job.kind.as_str(),
                job.status.as_str(),
                job.current_step,
                job.progress_done as i64,
                job.progress_total as i64,
                job.error,
                job.checkpoint_json,
                job.created_at,
                job.updated_at
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    pub fn get_job(&self, id: i64) -> Result<Option<Job>> {
        self.conn()
            .query_row(
                "SELECT id, project_id, episode_id, kind, status, current_step, progress_done,
                        progress_total, error, checkpoint_json, created_at, updated_at
                 FROM studio_jobs WHERE id = ?1",
                params![id],
                Self::map_job,
            )
            .optional()
    }

    pub fn list_jobs_for_project(&self, project_id: i64) -> Result<Vec<Job>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, project_id, episode_id, kind, status, current_step, progress_done,
                    progress_total, error, checkpoint_json, created_at, updated_at
             FROM studio_jobs WHERE project_id = ?1 ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![project_id], Self::map_job)?;
        rows.collect()
    }

    /// Liste légère des tâches pour l'interface (sans charger `checkpoint_json`).
    pub fn list_jobs_lightweight_for_project(&self, project_id: i64) -> Result<Vec<Job>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, project_id, episode_id, kind, status, current_step, progress_done,
                    progress_total, error, NULL, created_at, updated_at
             FROM studio_jobs WHERE project_id = ?1 ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![project_id], Self::map_job)?;
        rows.collect()
    }

    pub fn list_jobs_by_status(&self, status: JobStatus) -> Result<Vec<Job>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, project_id, episode_id, kind, status, current_step, progress_done,
                    progress_total, error, checkpoint_json, created_at, updated_at
             FROM studio_jobs WHERE status = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![status.as_str()], Self::map_job)?;
        rows.collect()
    }

    pub fn update_job_progress(
        &self,
        job_id: i64,
        current_step: &str,
        progress_done: u32,
        progress_total: u32,
        now: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE studio_jobs
             SET current_step = ?1, progress_done = ?2, progress_total = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                current_step,
                progress_done as i64,
                progress_total as i64,
                now,
                job_id
            ],
        )?;
        Ok(())
    }

    pub fn update_job_checkpoint(
        &self,
        job_id: i64,
        checkpoint_json: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE studio_jobs
             SET checkpoint_json = ?1, updated_at = ?2
             WHERE id = ?3",
            params![checkpoint_json, now, job_id],
        )?;
        Ok(())
    }

    /// Transition conditionnelle de statut d'une tâche (atomique côté SQLite).
    pub fn transition_job_status(
        &self,
        job_id: i64,
        expected_from: &[JobStatus],
        new_status: JobStatus,
        error: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        if expected_from.is_empty() {
            return Ok(false);
        }
        let placeholders = (0..expected_from.len())
            .map(|i| format!("?{}", i + 5))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE studio_jobs
             SET status = ?1, error = ?2, updated_at = ?3
             WHERE id = ?4 AND status IN ({placeholders})"
        );
        let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(4 + expected_from.len());
        values.push(new_status.as_str().to_string().into());
        values.push(error.map(|s| s.to_string()).into());
        values.push(now.into());
        values.push(job_id.into());
        for st in expected_from {
            values.push(st.as_str().to_string().into());
        }
        let changed = self
            .conn()
            .execute(&sql, rusqlite::params_from_iter(values))?;
        Ok(changed > 0)
    }

    // --- État durable du projet (sources condensées, plan, graines de répliques) ---

    pub fn get_project_state(&self, project_id: i64) -> Result<Option<ProjectStateRow>> {
        self.conn()
            .query_row(
                "SELECT project_id, sources_fingerprint, plan_fingerprint,
                        prepared_sources_json, series_plan_json, line_seed_overrides_json,
                        updated_at
                 FROM studio_project_state WHERE project_id = ?1",
                params![project_id],
                |r| {
                    Ok(ProjectStateRow {
                        project_id: r.get(0)?,
                        sources_fingerprint: r.get(1)?,
                        plan_fingerprint: r.get(2)?,
                        prepared_sources_json: r.get(3)?,
                        series_plan_json: r.get(4)?,
                        line_seed_overrides_json: r.get(5)?,
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()
    }

    pub fn upsert_project_state(&self, state: &ProjectStateRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO studio_project_state
                (project_id, sources_fingerprint, plan_fingerprint,
                 prepared_sources_json, series_plan_json, line_seed_overrides_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id) DO UPDATE SET
                 sources_fingerprint = excluded.sources_fingerprint,
                 plan_fingerprint = excluded.plan_fingerprint,
                 prepared_sources_json = excluded.prepared_sources_json,
                 series_plan_json = excluded.series_plan_json,
                 line_seed_overrides_json = excluded.line_seed_overrides_json,
                 updated_at = excluded.updated_at",
            params![
                state.project_id,
                state.sources_fingerprint,
                state.plan_fingerprint,
                state.prepared_sources_json,
                state.series_plan_json,
                state.line_seed_overrides_json,
                state.updated_at
            ],
        )?;
        Ok(())
    }

    /// Au démarrage, passe les tâches restées en `Running` à `Paused`
    /// tout en conservant leur checkpoint, étape et progression, et remet dans un état
    /// cohérent tout épisode resté bloqué sur `Scripting` ou `Synthesizing`.
    pub fn recover_interrupted_jobs(&self, now: i64) -> Result<usize> {
        let changed = self.conn().execute(
            "UPDATE studio_jobs
             SET status = ?1, updated_at = ?2
             WHERE status = ?3",
            params![JobStatus::Paused.as_str(), now, JobStatus::Running.as_str()],
        )?;
        self.recover_stuck_episodes(now)?;
        Ok(changed)
    }

    /// Remet dans un état stable tout épisode resté sur `Scripting` ou `Synthesizing`
    /// après un arrêt brutal ou un redémarrage.
    pub fn recover_stuck_episodes(&self, now: i64) -> Result<usize> {
        let mut stmt = self.conn().prepare(
            "SELECT id, (script_json IS NOT NULL AND TRIM(script_json) != ''), audio_path
             FROM studio_episodes
             WHERE status IN (?1, ?2)",
        )?;
        let stuck: Vec<(i64, bool, Option<String>)> = stmt
            .query_map(
                params![
                    StudioEpisodeStatus::Scripting.as_str(),
                    StudioEpisodeStatus::Synthesizing.as_str()
                ],
                |r| {
                    let has_script: i64 = r.get(1)?;
                    Ok((r.get(0)?, has_script != 0, r.get(2)?))
                },
            )?
            .collect::<Result<Vec<_>>>()?;
        drop(stmt);

        let mut recovered = 0usize;
        for (ep_id, has_script, audio_path) in stuck {
            let has_audio_file = audio_path
                .as_deref()
                .map(|p| !p.trim().is_empty() && Path::new(p).is_file())
                .unwrap_or(false);
            let target = if has_script && has_audio_file {
                StudioEpisodeStatus::Ready
            } else if has_script {
                StudioEpisodeStatus::ScriptReady
            } else {
                StudioEpisodeStatus::Draft
            };
            recovered += self.conn().execute(
                "UPDATE studio_episodes SET status = ?1, updated_at = ?2 WHERE id = ?3",
                params![target.as_str(), now, ep_id],
            )?;
        }
        Ok(recovered)
    }

    // --- Mapping lignes SQL ---

    fn parse_column<T: FromStr<Err = String>>(col_idx: usize, raw: String) -> Result<T> {
        T::from_str(&raw).map_err(|msg| {
            rusqlite::Error::FromSqlConversionFailure(
                col_idx,
                Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
            )
        })
    }

    fn map_project(r: &rusqlite::Row<'_>) -> Result<Project> {
        let settings_raw: String = r.get(3)?;
        let settings: ProjectSettings = serde_json::from_str(&settings_raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Réglages de projet Studio invalides : {e}"),
                )),
            )
        })?;
        Ok(Project {
            id: r.get(0)?,
            title: r.get(1)?,
            description: r.get(2)?,
            settings,
            created_at: r.get(4)?,
            updated_at: r.get(5)?,
        })
    }

    fn map_source(r: &rusqlite::Row<'_>) -> Result<Source> {
        let kind_raw: String = r.get(2)?;
        Ok(Source {
            id: r.get(0)?,
            project_id: r.get(1)?,
            kind: Self::parse_column(2, kind_raw)?,
            title: r.get(3)?,
            origin: r.get(4)?,
            content: r.get(5)?,
            created_at: r.get(6)?,
        })
    }

    fn map_episode(r: &rusqlite::Row<'_>) -> Result<StudioEpisode> {
        let status_raw: String = r.get(4)?;
        Ok(StudioEpisode {
            id: r.get(0)?,
            project_id: r.get(1)?,
            episode_number: r.get(2)?,
            title: r.get(3)?,
            status: Self::parse_column(4, status_raw)?,
            script_json: r.get(5)?,
            audio_path: r.get(6)?,
            library_episode_id: r.get(7)?,
            created_at: r.get(8)?,
            updated_at: r.get(9)?,
        })
    }

    fn map_job(r: &rusqlite::Row<'_>) -> Result<Job> {
        let kind_raw: String = r.get(3)?;
        let status_raw: String = r.get(4)?;
        let done: i64 = r.get(6)?;
        let total: i64 = r.get(7)?;
        Ok(Job {
            id: r.get(0)?,
            project_id: r.get(1)?,
            episode_id: r.get(2)?,
            kind: Self::parse_column(3, kind_raw)?,
            status: Self::parse_column(4, status_raw)?,
            current_step: r.get(5)?,
            progress_done: u32::try_from(done.max(0)).unwrap_or(u32::MAX),
            progress_total: u32::try_from(total.max(0)).unwrap_or(u32::MAX),
            error: r.get(8)?,
            checkpoint_json: r.get(9)?,
            created_at: r.get(10)?,
            updated_at: r.get(11)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::model::{Bookmark, Episode, PlaybackState, Podcast};
    use crate::studio::model::{JobKind, SourceKind, StudioEpisodeStatus};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "podvault_studio_store_{prefix}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn sample_project(title: &str) -> Project {
        Project {
            id: 0,
            title: title.to_string(),
            description: "Description de test".to_string(),
            settings: ProjectSettings::default(),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    #[test]
    fn migrates_existing_legacy_database_without_data_loss() {
        let dir = temp_test_dir("legacy_migration");
        let db_path = dir.join("podvault.db");

        // Crée manuellement une base à l'ancien schéma (avant l'ajout de Studio)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                PRAGMA journal_mode = WAL;
                PRAGMA foreign_keys = ON;
                CREATE TABLE podcasts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    title TEXT NOT NULL,
                    author TEXT,
                    description TEXT,
                    cover_uri TEXT,
                    folder_uri TEXT NOT NULL,
                    category TEXT,
                    group_key TEXT NOT NULL DEFAULT '',
                    user_title TEXT,
                    user_author TEXT,
                    user_cover_uri TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE episodes (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    podcast_id INTEGER NOT NULL REFERENCES podcasts(id) ON DELETE CASCADE,
                    title TEXT NOT NULL,
                    description TEXT,
                    audio_uri TEXT NOT NULL UNIQUE,
                    file_name TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    cover_uri TEXT,
                    publication_date INTEGER,
                    season_number INTEGER,
                    episode_number INTEGER,
                    codec TEXT,
                    bitrate INTEGER,
                    added_at INTEGER NOT NULL,
                    modified_at INTEGER NOT NULL,
                    last_modified_file INTEGER NOT NULL DEFAULT 0,
                    is_favorite INTEGER NOT NULL DEFAULT 0,
                    is_played INTEGER NOT NULL DEFAULT 0,
                    is_missing INTEGER NOT NULL DEFAULT 0,
                    user_title TEXT,
                    user_author TEXT,
                    user_cover_uri TEXT
                );
                CREATE TABLE playback_states (
                    episode_id INTEGER PRIMARY KEY REFERENCES episodes(id) ON DELETE CASCADE,
                    position_ms INTEGER NOT NULL,
                    last_played_at INTEGER NOT NULL,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    total_listened_ms INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE bookmarks (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    episode_id INTEGER NOT NULL REFERENCES episodes(id) ON DELETE CASCADE,
                    position_ms INTEGER NOT NULL,
                    title TEXT,
                    note TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE listening_days (
                    day TEXT PRIMARY KEY,
                    listened_ms INTEGER NOT NULL
                );

                INSERT INTO podcasts (id, title, author, folder_uri, group_key, created_at, updated_at)
                VALUES (1, 'Podcast Existant', 'Auteur', 'C:/Podcasts', 'folder:c:/podcasts', 100, 100);

                INSERT INTO episodes (id, podcast_id, title, audio_uri, file_name, file_size, duration_ms, added_at, modified_at)
                VALUES (10, 1, 'Épisode Existant', 'C:/Podcasts/ep1.mp3', 'ep1.mp3', 12345, 60000, 100, 100);

                INSERT INTO playback_states (episode_id, position_ms, last_played_at, play_count, completed, total_listened_ms)
                VALUES (10, 15000, 200, 1, 0, 15000);

                INSERT INTO bookmarks (episode_id, position_ms, title, note, created_at, updated_at)
                VALUES (10, 5000, 'Passage clé', 'À réécouter', 200, 200);

                INSERT INTO listening_days (day, listened_ms)
                VALUES ('2026-01-15', 15000);
                ",
            )
            .unwrap();
        }

        // Ouvre avec Database::open -> migre sans rien perdre
        let db = Database::open(&db_path).unwrap();

        let podcasts = db.get_all_podcasts().unwrap();
        assert_eq!(podcasts.len(), 1);
        assert_eq!(podcasts[0].title, "Podcast Existant");

        let episodes = db.get_all_episodes().unwrap();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].id, 10);
        assert_eq!(episodes[0].title, "Épisode Existant");

        let states = db.get_all_playback_states().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].position_ms, 15000);

        let bookmarks = db.get_all_bookmarks().unwrap();
        assert_eq!(bookmarks.len(), 1);
        assert_eq!(bookmarks[0].title.as_deref(), Some("Passage clé"));

        let days = db.get_all_listening_days().unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].day, "2026-01-15");

        // Vérifie que les tables Studio fonctionnent sur la base migrée
        let store = StudioStore::from_ref(db.conn());
        let project_id = store.insert_project(&sample_project("Nouveau Studio")).unwrap();
        let fetched = store.get_project(project_id).unwrap().unwrap();
        assert_eq!(fetched.title, "Nouveau Studio");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crud_cascade_delete_preserves_audio_files_and_handles_library_fk() {
        let dir = temp_test_dir("cascade");
        let db_path = dir.join("podvault.db");
        let audio_file = dir.join("episode_genere.mp3");
        std::fs::write(&audio_file, b"faux audio").unwrap();

        let db = Database::open(&db_path).unwrap();
        let podcast_id = db
            .insert_podcast(&Podcast {
                id: 0,
                title: "Biblio".into(),
                author: None,
                description: None,
                cover_uri: None,
                folder_uri: dir.to_string_lossy().into(),
                category: None,
                group_key: "biblio".into(),
                user_title: None,
                user_author: None,
                user_cover_uri: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let lib_ep_id = db
            .insert_episode(&Episode {
                id: 0,
                podcast_id,
                title: "Ep biblio".into(),
                description: None,
                audio_uri: audio_file.to_string_lossy().into(),
                file_name: "episode_genere.mp3".into(),
                file_size: 10,
                duration_ms: 1000,
                cover_uri: None,
                publication_date: None,
                season_number: None,
                episode_number: Some(1),
                codec: Some("MP3".into()),
                bitrate: None,
                added_at: 1,
                modified_at: 1,
                last_modified_file: 1,
                is_favorite: false,
                is_played: false,
                is_missing: false,
                user_title: None,
                user_author: None,
                user_cover_uri: None,
            })
            .unwrap();

        // Insère aussi un état et un marque-page juste pour couvrir les types importés
        db.upsert_playback_state(&PlaybackState {
            episode_id: lib_ep_id,
            position_ms: 500,
            last_played_at: 2,
            play_count: 0,
            completed: false,
            total_listened_ms: 500,
        })
        .unwrap();
        let _ = db
            .insert_bookmark(&Bookmark {
                id: 0,
                episode_id: lib_ep_id,
                position_ms: 100,
                title: Some("Note".into()),
                note: None,
                created_at: 2,
                updated_at: 2,
            })
            .unwrap();

        let store = StudioStore::from_ref(db.conn());

        // Projet + mise à jour
        let mut project = sample_project("Histoire du rail");
        project.id = store.insert_project(&project).unwrap();
        project.title = "Histoire du rail (V2)".into();
        project.updated_at = 1_700_000_001_000;
        store.update_project(&project).unwrap();
        assert_eq!(
            store.get_project(project.id).unwrap().unwrap().title,
            "Histoire du rail (V2)"
        );
        assert_eq!(store.list_projects().unwrap().len(), 1);

        // Source
        let src_id = store
            .insert_source(&Source {
                id: 0,
                project_id: project.id,
                kind: SourceKind::Text,
                title: "Notes".into(),
                origin: "saisie".into(),
                content: "Contenu de source".into(),
                created_at: 10,
            })
            .unwrap();
        assert_eq!(store.list_sources_for_project(project.id).unwrap().len(), 1);

        // Épisode Studio lié à l'épisode de la bibliothèque + chemin audio
        let ep_id = store
            .insert_episode(&StudioEpisode {
                id: 0,
                project_id: project.id,
                episode_number: 1,
                title: "Épisode 1".into(),
                status: StudioEpisodeStatus::Ready,
                script_json: Some(r#"{"lines":[]}"#.into()),
                audio_path: Some(audio_file.to_string_lossy().into()),
                library_episode_id: Some(lib_ep_id),
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();

        // Tâche associée
        let job_id = store
            .insert_job(&Job {
                id: 0,
                project_id: project.id,
                episode_id: Some(ep_id),
                kind: JobKind::GenerateScript,
                status: JobStatus::Queued,
                current_step: "attente".into(),
                progress_done: 0,
                progress_total: 4,
                error: None,
                checkpoint_json: None,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();

        // Supprimer l'épisode de la bibliothèque doit mettre library_episode_id à NULL (ON DELETE SET NULL)
        db.conn()
            .execute("DELETE FROM episodes WHERE id = ?1", params![lib_ep_id])
            .unwrap();
        let ep_after = store.get_episode(ep_id).unwrap().unwrap();
        assert_eq!(ep_after.library_episode_id, None);

        // Supprimer le projet doit cascader sur sources, épisodes Studio et tâches,
        // SANS supprimer le fichier audio sur le disque.
        store.delete_project(project.id).unwrap();
        assert!(store.get_project(project.id).unwrap().is_none());
        assert!(store.get_source(src_id).unwrap().is_none());
        assert!(store.get_episode(ep_id).unwrap().is_none());
        assert!(store.get_job(job_id).unwrap().is_none());
        assert!(audio_file.exists(), "Le fichier audio ne doit jamais être supprimé");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_interrupted_jobs_pauses_only_running_and_preserves_checkpoint() {
        let store = StudioStore::open_in_memory().unwrap();
        let project_id = store.insert_project(&sample_project("Reprise")).unwrap();

        let make_job = |status: JobStatus, step: &str, done: u32, ckpt: Option<&str>| Job {
            id: 0,
            project_id,
            episode_id: None,
            kind: JobKind::FullPipeline,
            status,
            current_step: step.to_string(),
            progress_done: done,
            progress_total: 10,
            error: None,
            checkpoint_json: ckpt.map(|s| s.to_string()),
            created_at: 100,
            updated_at: 100,
        };

        let running_id = store
            .insert_job(&make_job(
                JobStatus::Running,
                "synthèse segment 4",
                4,
                Some(r#"{"segment":4}"#),
            ))
            .unwrap();
        let queued_id = store
            .insert_job(&make_job(JobStatus::Queued, "", 0, None))
            .unwrap();
        let done_id = store
            .insert_job(&make_job(JobStatus::Done, "terminé", 10, None))
            .unwrap();
        let failed_id = store
            .insert_job(&make_job(JobStatus::Failed, "erreur", 2, None))
            .unwrap();

        let recovered = store.recover_interrupted_jobs(999).unwrap();
        assert_eq!(recovered, 1);

        let recovered_job = store.get_job(running_id).unwrap().unwrap();
        assert_eq!(recovered_job.status, JobStatus::Paused);
        assert_eq!(recovered_job.current_step, "synthèse segment 4");
        assert_eq!(recovered_job.progress_done, 4);
        assert_eq!(recovered_job.progress_total, 10);
        assert_eq!(
            recovered_job.checkpoint_json.as_deref(),
            Some(r#"{"segment":4}"#)
        );
        assert_eq!(recovered_job.updated_at, 999);

        assert_eq!(
            store.get_job(queued_id).unwrap().unwrap().status,
            JobStatus::Queued
        );
        assert_eq!(
            store.get_job(done_id).unwrap().unwrap().status,
            JobStatus::Done
        );
        assert_eq!(
            store.get_job(failed_id).unwrap().unwrap().status,
            JobStatus::Failed
        );
    }

    #[test]
    fn unknown_db_enum_value_returns_error_without_panic() {
        let store = StudioStore::open_in_memory().unwrap();
        let project_id = store.insert_project(&sample_project("Test")).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO studio_sources (project_id, kind, title, origin, content, created_at)
                 VALUES (?1, 'format_inconnu', 'T', '', 'C', 1)",
                params![project_id],
            )
            .unwrap();
        let err = store.list_sources_for_project(project_id);
        assert!(err.is_err());
    }

    #[test]
    fn second_thread_opens_concurrent_connection_with_busy_timeout() {
        let dir = temp_test_dir("concurrent");
        let db_path = dir.join("podvault.db");

        let db = Database::open(&db_path).unwrap();
        let main_store = StudioStore::from_ref(db.conn());
        let project_id = main_store.insert_project(&sample_project("Partagé")).unwrap();

        let worker_path = db_path.clone();
        let handle = std::thread::spawn(move || {
            let worker_store = StudioStore::open(&worker_path).unwrap();
            let job_id = worker_store
                .insert_job(&Job {
                    id: 0,
                    project_id,
                    episode_id: None,
                    kind: JobKind::AnalyzeSources,
                    status: JobStatus::Queued,
                    current_step: String::new(),
                    progress_done: 0,
                    progress_total: 1,
                    error: None,
                    checkpoint_json: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            job_id
        });

        // Lecture concurrente côté fil principal
        let _ = main_store.list_projects().unwrap();
        let job_id = handle.join().unwrap();
        assert!(main_store.get_job(job_id).unwrap().is_some());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
