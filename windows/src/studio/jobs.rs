use crate::studio::model::{Job, JobStatus};
use crate::studio::store::StudioStore;
use chrono::Utc;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STOP_NONE: u8 = 0;
const STOP_PAUSE: u8 = 1;
const STOP_CANCEL: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopRequest {
    Pause,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobAbort {
    Paused,
    Cancelled,
    Failed(String),
}

pub trait JobExecutor: Send + Sync + 'static {
    fn execute(&self, job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort>;
}

impl JobExecutor for Box<dyn JobExecutor> {
    fn execute(&self, job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort> {
        (**self).execute(job, ctx)
    }
}

/// Contexte passé à l'exécuteur pendant l'exécution d'une tâche (sans aucun verrou tenu).
pub struct JobContext<'a> {
    job_id: i64,
    store: &'a StudioStore,
    stop: &'a AtomicU8,
    stop_flag: &'a AtomicBool,
}

impl<'a> JobContext<'a> {
    pub fn job_id(&self) -> i64 {
        self.job_id
    }

    pub fn store(&self) -> &'a StudioStore {
        self.store
    }

    pub fn report_progress(&self, step: &str, done: u32, total: u32) -> Result<(), String> {
        let now = Utc::now().timestamp_millis();
        self.store
            .update_job_progress(self.job_id, step, done, total, now)
            .map_err(|e| format!("Impossible d'enregistrer la progression de la tâche : {e}"))
    }

    pub fn save_checkpoint(&self, checkpoint_json: &str) -> Result<(), String> {
        let now = Utc::now().timestamp_millis();
        self.store
            .update_job_checkpoint(self.job_id, Some(checkpoint_json), now)
            .map_err(|e| format!("Impossible d'enregistrer le point de reprise : {e}"))
    }

    pub fn clear_checkpoint(&self) -> Result<(), String> {
        let now = Utc::now().timestamp_millis();
        self.store
            .update_job_checkpoint(self.job_id, None, now)
            .map_err(|e| format!("Impossible d'effacer le point de reprise : {e}"))
    }

    /// Drapeau atomique passé directement aux moteurs (voix, mixage) sans fil d'attente active.
    /// Passe à `true` dès qu'une pause ou une annulation est demandée.
    pub fn stop_flag(&self) -> &'a AtomicBool {
        self.stop_flag
    }

    pub fn is_stopping(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    pub fn stop_request(&self) -> Option<StopRequest> {
        decode_stop(self.stop.load(Ordering::Acquire))
    }

    pub fn check_stop(&self) -> Result<(), JobAbort> {
        match self.stop_request() {
            None => Ok(()),
            Some(StopRequest::Pause) => Err(JobAbort::Paused),
            Some(StopRequest::Cancel) => Err(JobAbort::Cancelled),
        }
    }
}

struct ActiveJob {
    job_id: i64,
    stop: Arc<AtomicU8>,
    stop_flag: Arc<AtomicBool>,
}

struct QueueState {
    pending: VecDeque<i64>,
    active: Option<ActiveJob>,
    shutdown: bool,
    generation: u64,
}

struct QueueShared {
    state: Mutex<QueueState>,
    cv: Condvar,
    completion_revision: AtomicU64,
}

/// File de tâches Studio exécutées une à une sur un unique fil dédié.
pub struct JobQueue {
    shared: Arc<QueueShared>,
    control_store: Mutex<StudioStore>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl JobQueue {
    pub fn new<E: JobExecutor>(db_path: PathBuf, executor: E) -> Result<Self, String> {
        let control_store = StudioStore::open(&db_path)
            .map_err(|e| format!("Impossible d'ouvrir la base Studio : {e}"))?;
        let worker_store = StudioStore::open(&db_path)
            .map_err(|e| format!("Impossible d'ouvrir la connexion du fil Studio : {e}"))?;

        let shared = Arc::new(QueueShared {
            state: Mutex::new(QueueState {
                pending: VecDeque::new(),
                active: None,
                shutdown: false,
                generation: 0,
            }),
            cv: Condvar::new(),
            completion_revision: AtomicU64::new(0),
        });

        let worker_shared = Arc::clone(&shared);
        let executor: Arc<dyn JobExecutor> = Arc::new(executor);

        let worker = thread::Builder::new()
            .name("podvault-studio-jobs".to_string())
            .spawn(move || worker_loop(worker_shared, worker_store, executor))
            .map_err(|e| format!("Impossible de démarrer le fil de tâches Studio : {e}"))?;

        Ok(Self {
            shared,
            control_store: Mutex::new(control_store),
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Insère une nouvelle tâche en base au statut `Queued` et l'ajoute à la file.
    pub fn enqueue(&self, job: &Job) -> Result<i64, String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;
        if state.shutdown {
            return Err("La file de tâches Studio est arrêtée.".to_string());
        }

        let mut queued_job = job.clone();
        queued_job.status = JobStatus::Queued;
        queued_job.error = None;

        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let job_id = store
            .insert_job(&queued_job)
            .map_err(|e| format!("Impossible d'enregistrer la tâche Studio : {e}"))?;
        drop(store);

        state.pending.push_back(job_id);
        state.generation = state.generation.wrapping_add(1);
        self.shared.cv.notify_all();
        Ok(job_id)
    }

    /// Ajoute à la file une tâche déjà présente en base au statut `Queued`.
    pub fn enqueue_existing(&self, job_id: i64) -> Result<(), String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;
        if state.shutdown {
            return Err("La file de tâches Studio est arrêtée.".to_string());
        }
        if state.active.as_ref().map(|a| a.job_id) == Some(job_id)
            || state.pending.contains(&job_id)
        {
            return Ok(());
        }

        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let Some(job) = store
            .get_job(job_id)
            .map_err(|e| format!("Impossible de lire la tâche Studio : {e}"))?
        else {
            return Err(format!("Tâche Studio introuvable (id {job_id})."));
        };
        if job.status != JobStatus::Queued {
            return Err("Seule une tâche en attente peut être ajoutée à la file.".to_string());
        }
        drop(store);

        state.pending.push_back(job_id);
        state.generation = state.generation.wrapping_add(1);
        self.shared.cv.notify_all();
        Ok(())
    }

    /// Demande la mise en pause coopérative d'une tâche active, ou met immédiatement
    /// en pause une tâche encore en file d'attente.
    pub fn pause(&self, job_id: i64) -> Result<bool, String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;

        if let Some(active) = &state.active {
            if active.job_id == job_id {
                request_stop(&active.stop, &active.stop_flag, StopRequest::Pause);
                return Ok(true);
            }
        }

        if let Some(pos) = state.pending.iter().position(|&id| id == job_id) {
            state.pending.remove(pos);
            let now = Utc::now().timestamp_millis();
            let store = self
                .control_store
                .lock()
                .map_err(|_| "Accès base Studio indisponible.".to_string())?;
            let changed = store
                .transition_job_status(job_id, &[JobStatus::Queued], JobStatus::Paused, None, now)
                .map_err(|e| format!("Impossible de mettre la tâche en pause : {e}"))?;
            state.generation = state.generation.wrapping_add(1);
            self.shared.cv.notify_all();
            return Ok(changed);
        }

        Ok(false)
    }

    /// Reprend une tâche en pause (`Paused` -> `Queued`) en conservant son checkpoint.
    pub fn resume(&self, job_id: i64) -> Result<bool, String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;
        if state.shutdown {
            return Err("La file de tâches Studio est arrêtée.".to_string());
        }

        if state.active.as_ref().map(|a| a.job_id) == Some(job_id)
            || state.pending.contains(&job_id)
        {
            return Ok(false);
        }

        let now = Utc::now().timestamp_millis();
        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let changed = store
            .transition_job_status(job_id, &[JobStatus::Paused], JobStatus::Queued, None, now)
            .map_err(|e| format!("Impossible de reprendre la tâche Studio : {e}"))?;
        drop(store);

        if changed {
            state.pending.push_back(job_id);
            state.generation = state.generation.wrapping_add(1);
            self.shared.cv.notify_all();
        }
        Ok(changed)
    }

    /// Relance une tâche en échec (`Failed` -> `Queued` atomique) en conservant son checkpoint
    /// et en effaçant le message d'erreur précédent.
    pub fn retry(&self, job_id: i64) -> Result<bool, String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;
        if state.shutdown {
            return Err("La file de tâches Studio est arrêtée.".to_string());
        }

        if state.active.as_ref().map(|a| a.job_id) == Some(job_id)
            || state.pending.contains(&job_id)
        {
            return Ok(false);
        }

        let now = Utc::now().timestamp_millis();
        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let changed = store
            .transition_job_status(job_id, &[JobStatus::Failed], JobStatus::Queued, None, now)
            .map_err(|e| format!("Impossible de relancer la tâche Studio : {e}"))?;
        drop(store);

        if changed {
            state.pending.push_back(job_id);
            state.generation = state.generation.wrapping_add(1);
            self.shared.cv.notify_all();
        }
        Ok(changed)
    }

    /// Indique sans accès SQLite si une tâche est en cours d'exécution ou en file d'attente.
    pub fn is_busy(&self) -> bool {
        self.shared
            .state
            .lock()
            .map(|state| state.active.is_some() || !state.pending.is_empty())
            .unwrap_or(false)
    }

    /// Compteur incrémenté à chaque fin d'exécution de tâche (terminée, en pause, annulée ou en échec).
    pub fn completion_revision(&self) -> u64 {
        self.shared.completion_revision.load(Ordering::Acquire)
    }

    /// Demande l'annulation coopérative d'une tâche active, ou annule immédiatement
    /// une tâche en file d'attente ou en pause.
    pub fn cancel(&self, job_id: i64) -> Result<bool, String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;

        if let Some(active) = &state.active {
            if active.job_id == job_id {
                request_stop(&active.stop, &active.stop_flag, StopRequest::Cancel);
                return Ok(true);
            }
        }

        if let Some(pos) = state.pending.iter().position(|&id| id == job_id) {
            state.pending.remove(pos);
        }

        let now = Utc::now().timestamp_millis();
        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let changed = store
            .transition_job_status(
                job_id,
                &[JobStatus::Queued, JobStatus::Paused],
                JobStatus::Cancelled,
                None,
                now,
            )
            .map_err(|e| format!("Impossible d'annuler la tâche Studio : {e}"))?;
        if changed {
            state.generation = state.generation.wrapping_add(1);
            self.shared.cv.notify_all();
        }
        Ok(changed)
    }

    pub fn get_job(&self, job_id: i64) -> Result<Option<Job>, String> {
        let store = self
            .control_store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .get_job(job_id)
            .map_err(|e| format!("Impossible de lire la tâche Studio : {e}"))
    }

    /// Attend sans polling actif que la tâche ne soit plus ni active ni en file d'attente.
    pub fn wait_for_job(&self, job_id: i64, timeout: Duration) -> Result<Option<Job>, String> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "État interne de la file indisponible.".to_string())?;

        while state.active.as_ref().map(|a| a.job_id) == Some(job_id)
            || state.pending.contains(&job_id)
        {
            let now = Instant::now();
            if now >= deadline {
                return Err("Délai d'attente dépassé pour la tâche Studio.".to_string());
            }
            let (guard, wait_res) = self
                .shared
                .cv
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .map_err(|_| "Attente sur la file Studio interrompue.".to_string())?;
            state = guard;
            if wait_res.timed_out()
                && (state.active.as_ref().map(|a| a.job_id) == Some(job_id)
                    || state.pending.contains(&job_id))
            {
                return Err("Délai d'attente dépassé pour la tâche Studio.".to_string());
            }
        }
        drop(state);
        self.get_job(job_id)
    }

    /// Attend que la file n'ait plus aucune tâche active ni en attente.
    #[cfg(test)]
    pub fn wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let Ok(mut state) = self.shared.state.lock() else {
            return false;
        };
        while state.active.is_some() || !state.pending.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let Ok((guard, _)) = self
                .shared
                .cv
                .wait_timeout(state, deadline.saturating_duration_since(now))
            else {
                return false;
            };
            state = guard;
        }
        true
    }

    /// Demande l'arrêt propre du fil dédié (en demandant une pause à la tâche active si besoin).
    pub fn shutdown(&self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            if let Some(active) = &state.active {
                request_stop(&active.stop, &active.stop_flag, StopRequest::Pause);
            }
            self.shared.cv.notify_all();
        }
        if let Ok(mut slot) = self.worker.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }

    /// Demande la mise en pause propre et attend au plus `timeout` que la tâche active s'arrête,
    /// sans bloquer longtemps l'interface à la fermeture de l'application.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let stopped_in_time = if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            if let Some(active) = &state.active {
                request_stop(&active.stop, &active.stop_flag, StopRequest::Pause);
            }
            self.shared.cv.notify_all();
            let mut stopped = state.active.is_none();
            while !stopped {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let Ok((guard, _)) = self
                    .shared
                    .cv
                    .wait_timeout(state, deadline.saturating_duration_since(now))
                else {
                    break;
                };
                state = guard;
                stopped = state.active.is_none();
            }
            stopped
        } else {
            false
        };

        if let Ok(mut slot) = self.worker.lock() {
            if let Some(handle) = slot.take() {
                if stopped_in_time {
                    let _ = handle.join();
                }
            }
        }
        stopped_in_time
    }
}

impl Drop for JobQueue {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn decode_stop(raw: u8) -> Option<StopRequest> {
    match raw {
        STOP_PAUSE => Some(StopRequest::Pause),
        STOP_CANCEL => Some(StopRequest::Cancel),
        _ => None,
    }
}

/// Enregistre une demande d'arrêt sans jamais rétrograder `Cancel` vers `Pause`.
fn request_stop(slot: &AtomicU8, flag: &AtomicBool, req: StopRequest) {
    let target = match req {
        StopRequest::Pause => STOP_PAUSE,
        StopRequest::Cancel => STOP_CANCEL,
    };
    let mut current = slot.load(Ordering::Acquire);
    while current < target {
        match slot.compare_exchange_weak(current, target, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
    flag.store(true, Ordering::Release);
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "erreur interne sans message".to_string()
    }
}

fn worker_loop(shared: Arc<QueueShared>, store: StudioStore, executor: Arc<dyn JobExecutor>) {
    loop {
        // 1. Sélectionne la prochaine tâche sous verrou, puis libère immédiatement le verrou.
        let (job_id, stop_slot, stop_flag) = {
            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            while state.pending.is_empty() && !state.shutdown {
                let Ok(guard) = shared.cv.wait(state) else {
                    return;
                };
                state = guard;
            }
            if state.shutdown {
                return;
            }
            let Some(next_id) = state.pending.pop_front() else {
                continue;
            };
            let stop = Arc::new(AtomicU8::new(STOP_NONE));
            let stop_flag = Arc::new(AtomicBool::new(false));
            state.active = Some(ActiveJob {
                job_id: next_id,
                stop: Arc::clone(&stop),
                stop_flag: Arc::clone(&stop_flag),
            });
            (next_id, stop, stop_flag)
        };

        // 2. Charge la tâche et la passe en `Running` (aucun verrou de file tenu).
        let now = Utc::now().timestamp_millis();
        let loaded_job = match store.get_job(job_id) {
            Ok(Some(mut job)) if job.status == JobStatus::Queued => {
                match store.transition_job_status(
                    job_id,
                    &[JobStatus::Queued],
                    JobStatus::Running,
                    None,
                    now,
                ) {
                    Ok(true) => {
                        job.status = JobStatus::Running;
                        job.error = None;
                        job.updated_at = now;
                        Some(job)
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        let Some(job) = loaded_job else {
            if let Ok(mut state) = shared.state.lock() {
                state.active = None;
                state.generation = state.generation.wrapping_add(1);
                shared.cv.notify_all();
            }
            continue;
        };

        // 3. Exécute la tâche SANS aucun verrou de file tenu, avec protection contre les panics.
        let ctx = JobContext {
            job_id,
            store: &store,
            stop: &stop_slot,
            stop_flag: &stop_flag,
        };
        let exec_result = catch_unwind(AssertUnwindSafe(|| executor.execute(&job, &ctx)));

        // 4. Commit atomique de l'état final sous verrou de file avant de libérer `active`,
        //    empêchant toute course entre pause/annulation et fin de tâche.
        if let Ok(mut state) = shared.state.lock() {
            let requested = decode_stop(stop_slot.load(Ordering::Acquire));
            let (final_status, final_error) = match exec_result {
                Err(payload) => (
                    JobStatus::Failed,
                    Some(format!(
                        "Le traitement a échoué de manière inattendue : {}",
                        panic_payload_message(payload)
                    )),
                ),
                Ok(Err(JobAbort::Failed(msg))) => (JobStatus::Failed, Some(msg)),
                Ok(Err(JobAbort::Cancelled)) => (JobStatus::Cancelled, None),
                Ok(Err(JobAbort::Paused)) => {
                    if requested == Some(StopRequest::Cancel) {
                        (JobStatus::Cancelled, None)
                    } else {
                        (JobStatus::Paused, None)
                    }
                }
                Ok(Ok(())) => (JobStatus::Done, None),
            };

            let finished_at = Utc::now().timestamp_millis();
            let _ = store.transition_job_status(
                job_id,
                &[JobStatus::Running],
                final_status,
                final_error.as_deref(),
                finished_at,
            );
            state.active = None;
            state.generation = state.generation.wrapping_add(1);
            shared.completion_revision.fetch_add(1, Ordering::Release);
            shared.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::model::{JobKind, Project, ProjectSettings};
    use std::sync::atomic::AtomicU64;
    use std::sync::{mpsc, Barrier};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn setup_db(name: &str) -> (PathBuf, PathBuf, i64) {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "podvault_studio_jobs_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("studio.db");
        let store = StudioStore::open(&db_path).unwrap();
        let project_id = store
            .insert_project(&Project {
                id: 0,
                title: "Projet test".into(),
                description: String::new(),
                settings: ProjectSettings::default(),
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        (dir, db_path, project_id)
    }

    fn new_job(project_id: i64, kind: JobKind) -> Job {
        Job {
            id: 0,
            project_id,
            episode_id: None,
            kind,
            status: JobStatus::Queued,
            current_step: String::new(),
            progress_done: 0,
            progress_total: 0,
            error: None,
            checkpoint_json: None,
            created_at: 10,
            updated_at: 10,
        }
    }

    struct FnExecutor<F>(F);

    fn fn_executor<F>(f: F) -> FnExecutor<F>
    where
        F: Fn(&Job, &JobContext<'_>) -> Result<(), JobAbort> + Send + Sync + 'static,
    {
        FnExecutor(f)
    }

    impl<F> JobExecutor for FnExecutor<F>
    where
        F: Fn(&Job, &JobContext<'_>) -> Result<(), JobAbort> + Send + Sync + 'static,
    {
        fn execute(&self, job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort> {
            (self.0)(job, ctx)
        }
    }

    #[test]
    fn executes_job_to_completion_and_records_progress() {
        let (dir, db_path, project_id) = setup_db("success");
        let queue = JobQueue::new(
            db_path,
            fn_executor(|_job, ctx| {
                ctx.report_progress("analyse", 1, 2)
                    .map_err(JobAbort::Failed)?;
                ctx.report_progress("finalisation", 2, 2)
                    .map_err(JobAbort::Failed)?;
                Ok(())
            }),
        )
        .unwrap();

        let id = queue
            .enqueue(&new_job(project_id, JobKind::AnalyzeSources))
            .unwrap();
        let finished = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, JobStatus::Done);
        assert_eq!(finished.current_step, "finalisation");
        assert_eq!(finished.progress_done, 2);
        assert_eq!(finished.progress_total, 2);
        assert_eq!(finished.error, None);

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_failed_status_on_executor_error() {
        let (dir, db_path, project_id) = setup_db("error");
        let queue = JobQueue::new(
            db_path,
            fn_executor(|_job, _ctx| Err(JobAbort::Failed("Quota dépassé.".to_string()))),
        )
        .unwrap();

        let id = queue
            .enqueue(&new_job(project_id, JobKind::GenerateScript))
            .unwrap();
        let finished = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, JobStatus::Failed);
        assert_eq!(finished.error.as_deref(), Some("Quota dépassé."));

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn survives_executor_panic_and_processes_next_job() {
        let (dir, db_path, project_id) = setup_db("panic");
        let queue = JobQueue::new(
            db_path,
            fn_executor(|job, _ctx| {
                if job.kind == JobKind::GenerateOutline {
                    panic!("explosion volontaire");
                }
                Ok(())
            }),
        )
        .unwrap();

        let bad_id = queue
            .enqueue(&new_job(project_id, JobKind::GenerateOutline))
            .unwrap();
        let good_id = queue
            .enqueue(&new_job(project_id, JobKind::GenerateScript))
            .unwrap();

        let bad = queue
            .wait_for_job(bad_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(bad.status, JobStatus::Failed);
        assert!(bad
            .error
            .as_deref()
            .unwrap_or("")
            .contains("explosion volontaire"));

        let good = queue
            .wait_for_job(good_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(good.status, JobStatus::Done);

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pauses_and_resumes_from_saved_checkpoint() {
        let (dir, db_path, project_id) = setup_db("pause_resume");

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let proceed_rx = Mutex::new(proceed_rx);

        let queue = JobQueue::new(
            db_path,
            fn_executor(move |job, ctx| {
                let start_step: u32 = job
                    .checkpoint_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .and_then(|v| v.get("next_step").and_then(|n| n.as_u64()))
                    .map(|n| n as u32)
                    .unwrap_or(0);

                if start_step == 0 {
                    ctx.report_progress("étape 1", 1, 2)
                        .map_err(JobAbort::Failed)?;
                    ctx.save_checkpoint(r#"{"next_step":1}"#)
                        .map_err(JobAbort::Failed)?;
                    let _ = entered_tx.send(());
                    // Attend que le test ait appelé pause() avant de vérifier check_stop()
                    let _ = proceed_rx.lock().unwrap().recv();
                    ctx.check_stop()?;
                }

                // Reprise depuis le checkpoint (next_step == 1)
                assert_eq!(start_step, 1);
                ctx.report_progress("étape 2", 2, 2)
                    .map_err(JobAbort::Failed)?;
                ctx.clear_checkpoint().map_err(JobAbort::Failed)?;
                Ok(())
            }),
        )
        .unwrap();

        let id = queue
            .enqueue(&new_job(project_id, JobKind::FullPipeline))
            .unwrap();

        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(queue.pause(id).unwrap());
        proceed_tx.send(()).unwrap();

        let paused = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, JobStatus::Paused);
        assert_eq!(paused.progress_done, 1);
        assert_eq!(paused.checkpoint_json.as_deref(), Some(r#"{"next_step":1}"#));

        assert!(queue.resume(id).unwrap());
        let done = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);
        assert_eq!(done.progress_done, 2);
        assert_eq!(done.current_step, "étape 2");
        assert_eq!(done.checkpoint_json, None);

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancels_running_queued_and_paused_jobs() {
        let (dir, db_path, project_id) = setup_db("cancel");

        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);

        let queue = JobQueue::new(
            db_path,
            fn_executor(move |_job, ctx| {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                ctx.check_stop()?;
                Ok(())
            }),
        )
        .unwrap();

        let running_id = queue
            .enqueue(&new_job(project_id, JobKind::SynthesizeAudio))
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let queued_id = queue
            .enqueue(&new_job(project_id, JobKind::MixAudio))
            .unwrap();
        let paused_id = queue
            .enqueue(&new_job(project_id, JobKind::AnalyzeSources))
            .unwrap();

        // Met en pause la 3e tâche pendant qu'elle est en attente, puis l'annule
        assert!(queue.pause(paused_id).unwrap());
        assert_eq!(
            queue.get_job(paused_id).unwrap().unwrap().status,
            JobStatus::Paused
        );
        assert!(queue.cancel(paused_id).unwrap());
        assert_eq!(
            queue.get_job(paused_id).unwrap().unwrap().status,
            JobStatus::Cancelled
        );

        // Annule la 2e tâche pendant qu'elle est en file
        assert!(queue.cancel(queued_id).unwrap());
        assert_eq!(
            queue.get_job(queued_id).unwrap().unwrap().status,
            JobStatus::Cancelled
        );

        // Annule la 1re tâche en cours d'exécution
        assert!(queue.cancel(running_id).unwrap());
        release_tx.send(()).unwrap();

        let cancelled = queue
            .wait_for_job(running_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(queue.wait_until_idle(Duration::from_secs(5)));

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shuts_down_cleanly_on_drop_and_preserves_queued_jobs() {
        let (dir, db_path, project_id) = setup_db("shutdown");

        let (started_tx, started_rx) = mpsc::channel::<()>();

        let queue = JobQueue::new(
            db_path.clone(),
            fn_executor(move |_job, ctx| {
                ctx.save_checkpoint(r#"{"saved":true}"#)
                    .map_err(JobAbort::Failed)?;
                let _ = started_tx.send(());
                loop {
                    ctx.check_stop()?;
                    thread::yield_now();
                }
            }),
        )
        .unwrap();

        let active_id = queue
            .enqueue(&new_job(project_id, JobKind::FullPipeline))
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let waiting_id = queue
            .enqueue(&new_job(project_id, JobKind::AnalyzeSources))
            .unwrap();

        // La destruction de la file doit demander la pause, joindre le fil proprement et quitter.
        drop(queue);

        let store = StudioStore::open(&db_path).unwrap();
        let active_after = store.get_job(active_id).unwrap().unwrap();
        assert_eq!(active_after.status, JobStatus::Paused);
        assert_eq!(
            active_after.checkpoint_json.as_deref(),
            Some(r#"{"saved":true}"#)
        );

        let waiting_after = store.get_job(waiting_id).unwrap().unwrap();
        assert_eq!(waiting_after.status, JobStatus::Queued);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_cancel_near_completion_keeps_coherent_state() {
        let (dir, db_path, project_id) = setup_db("race_cancel_done");

        let barrier = Arc::new(Barrier::new(2));
        let worker_barrier = Arc::clone(&barrier);

        let queue = JobQueue::new(
            db_path,
            fn_executor(move |_job, _ctx| {
                worker_barrier.wait();
                // Termine juste après la barrière pendant que le fil principal tente cancel()
                Ok(())
            }),
        )
        .unwrap();

        for _ in 0..20 {
            let id = queue
                .enqueue(&new_job(project_id, JobKind::AnalyzeSources))
                .unwrap();
            barrier.wait();
            let _ = queue.cancel(id).unwrap();
            let job = queue
                .wait_for_job(id, Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert!(
                matches!(job.status, JobStatus::Done | JobStatus::Cancelled),
                "Statut incohérent après course cancel/fin : {:?}",
                job.status
            );
        }

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_failed_job_atomically_from_saved_checkpoint() {
        let (dir, db_path, project_id) = setup_db("retry_failed");
        let attempts = Arc::new(AtomicU8::new(0));
        let attempts_worker = Arc::clone(&attempts);

        let queue = JobQueue::new(
            db_path,
            fn_executor(move |job, ctx| {
                let n = attempts_worker.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    ctx.report_progress("synthèse", 2, 4)
                        .map_err(JobAbort::Failed)?;
                    ctx.save_checkpoint(r#"{"segment":2}"#)
                        .map_err(JobAbort::Failed)?;
                    return Err(JobAbort::Failed("Erreur réseau temporaire.".to_string()));
                }
                assert_eq!(job.checkpoint_json.as_deref(), Some(r#"{"segment":2}"#));
                assert_eq!(job.error, None);
                ctx.report_progress("synthèse", 4, 4)
                    .map_err(JobAbort::Failed)?;
                ctx.clear_checkpoint().map_err(JobAbort::Failed)?;
                Ok(())
            }),
        )
        .unwrap();

        let id = queue
            .enqueue(&new_job(project_id, JobKind::SynthesizeAudio))
            .unwrap();
        let failed = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, JobStatus::Failed);
        assert_eq!(failed.error.as_deref(), Some("Erreur réseau temporaire."));
        assert_eq!(failed.checkpoint_json.as_deref(), Some(r#"{"segment":2}"#));

        // Relance atomique Failed -> Queued en gardant le checkpoint
        assert!(queue.retry(id).unwrap());
        let done = queue
            .wait_for_job(id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);
        assert_eq!(done.progress_done, 4);
        assert_eq!(done.error, None);
        assert_eq!(done.checkpoint_json, None);

        // Relancer une tâche terminée renvoie false sans la modifier
        assert!(!queue.retry(id).unwrap());

        drop(queue);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
