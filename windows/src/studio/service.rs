use crate::model::Preferences;
use crate::studio::agy::AgyEngine;
use crate::studio::jobs::{JobExecutor, JobQueue};
use crate::studio::model::{
    ChapterTimestamp, EpisodeSummary, Job, JobKind, JobStatus, Project, ProjectSettings, Source,
    SourceSummary, StudioEpisode, StudioEpisodeStatus,
};
use crate::studio::pipeline::{
    self, StudioPipeline, StudioPipelinePaths, StudioRuntimeConfig,
};
use crate::studio::script::{Cue, EpisodeScript};
use crate::studio::sources;
use crate::studio::store::StudioStore;
use crate::studio::voice::{
    self, InstallProgress, InstallState, PythonSource, VoiceError, PINNED_PYTHON_VERSION,
    PINNED_QWEN_TTS_VERSION,
};
use chrono::Utc;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

/// État du moteur de voix local exposé à l'interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceEngineState {
    NotInstalled {
        reason: String,
    },
    Incomplete {
        reason: String,
    },
    Installing {
        progress_label: String,
        done: u32,
        total: u32,
    },
    Ready {
        version: String,
    },
    Error(String),
}

/// Contrat d'intégration pour la gestion et l'installation du moteur de voix local.
pub trait VoiceEngineManager: Send + Sync + 'static {
    fn state(&self) -> VoiceEngineState;
    fn refresh(&self) -> VoiceEngineState {
        self.state()
    }
    fn start_install(&self) -> Result<(), String>;
    fn cancel_install(&self) -> Result<(), String>;
    fn is_installing(&self) -> bool {
        matches!(self.state(), VoiceEngineState::Installing { .. })
    }
}

type VoiceInstallerFn = Arc<
    dyn Fn(&Path, &AtomicBool, &mut dyn FnMut(InstallProgress)) -> Result<PathBuf, VoiceError>
        + Send
        + Sync,
>;

/// Gestionnaire réel du moteur de voix local (`voice.rs` : détection, installation en fil de fond
/// avec progression et annulation, explication en cas d'`uv` manquant).
pub struct LocalVoiceEngineManager {
    voice_root: PathBuf,
    state: Arc<Mutex<VoiceEngineState>>,
    cancel_flag: Arc<AtomicBool>,
    installer: VoiceInstallerFn,
}

impl LocalVoiceEngineManager {
    pub fn new(voice_root: PathBuf) -> Self {
        let installer: VoiceInstallerFn = Arc::new(|root, cancel, on_progress| {
            voice::install_voice_engine(root, cancel, on_progress)
        });
        Self::with_installer(voice_root, installer)
    }

    pub fn with_installer(voice_root: PathBuf, installer: VoiceInstallerFn) -> Self {
        let initial = detect_voice_engine_state(&voice_root);
        Self {
            voice_root,
            state: Arc::new(Mutex::new(initial)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            installer,
        }
    }
}

impl Drop for LocalVoiceEngineManager {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

impl VoiceEngineManager for LocalVoiceEngineManager {
    fn state(&self) -> VoiceEngineState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| detect_voice_engine_state(&self.voice_root))
    }

    fn refresh(&self) -> VoiceEngineState {
        let Ok(mut guard) = self.state.lock() else {
            return detect_voice_engine_state(&self.voice_root);
        };
        if matches!(*guard, VoiceEngineState::Installing { .. }) {
            return guard.clone();
        }
        let detected = detect_voice_engine_state(&self.voice_root);
        *guard = detected.clone();
        detected
    }

    fn start_install(&self) -> Result<(), String> {
        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| "État du moteur vocal indisponible.".to_string())?;
            if matches!(*guard, VoiceEngineState::Installing { .. }) {
                return Ok(());
            }
            self.cancel_flag.store(false, Ordering::SeqCst);
            *guard = VoiceEngineState::Installing {
                progress_label: "Préparation de l'installation du moteur de voix…".to_string(),
                done: 0,
                total: 5,
            };
        }

        let root = self.voice_root.clone();
        let state = Arc::clone(&self.state);
        let cancel = Arc::clone(&self.cancel_flag);
        let installer = Arc::clone(&self.installer);

        thread::Builder::new()
            .name("podvault-voice-install".to_string())
            .spawn(move || {
                let state_prog = Arc::clone(&state);
                let cancel_prog = Arc::clone(&cancel);
                let res = installer(&root, &cancel, &mut |prog| {
                    if let Ok(mut guard) = state_prog.lock() {
                        if cancel_prog.load(Ordering::Acquire) {
                            *guard = VoiceEngineState::Installing {
                                progress_label: "Annulation en cours…".to_string(),
                                done: prog.done,
                                total: prog.total.max(1),
                            };
                        } else {
                            *guard = VoiceEngineState::Installing {
                                progress_label: prog.step,
                                done: prog.done,
                                total: prog.total.max(1),
                            };
                        }
                    }
                });

                let next_state = match res {
                    Ok(_) => {
                        let detected = detect_voice_engine_state(&root);
                        if matches!(detected, VoiceEngineState::Ready { .. }) {
                            detected
                        } else {
                            VoiceEngineState::Ready {
                                version: format!(
                                    "Qwen3-TTS {PINNED_QWEN_TTS_VERSION} · Python {PINNED_PYTHON_VERSION}"
                                ),
                            }
                        }
                    }
                    Err(VoiceError::Cancelled) => detect_voice_engine_state(&root),
                    Err(err) => VoiceEngineState::Error(err.to_string()),
                };

                if let Ok(mut guard) = state.lock() {
                    *guard = next_state;
                }
            })
            .map_err(|e| format!("Impossible de démarrer le fil d'installation vocale : {e}"))?;

        Ok(())
    }

    fn cancel_install(&self) -> Result<(), String> {
        self.cancel_flag.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.state.lock() {
            if let VoiceEngineState::Installing { done, total, .. } = *guard {
                *guard = VoiceEngineState::Installing {
                    progress_label: "Annulation en cours…".to_string(),
                    done,
                    total,
                };
            }
        }
        Ok(())
    }
}

fn detect_voice_engine_state(root: &Path) -> VoiceEngineState {
    match voice::check_install_state(root) {
        InstallState::Ready { source, .. } => {
            let version = match source {
                PythonSource::EnvOverride => "Python configuré (PODVAULT_VOICE_PYTHON)".to_string(),
                PythonSource::ManagedVenv => {
                    format!("Qwen3-TTS {PINNED_QWEN_TTS_VERSION} · Python {PINNED_PYTHON_VERSION}")
                }
            };
            VoiceEngineState::Ready { version }
        }
        InstallState::NotInstalled { reason } => VoiceEngineState::NotInstalled { reason },
        InstallState::Incomplete { reason } => VoiceEngineState::Incomplete { reason },
    }
}

/// Entrée utilisateur pour l'import d'une source en fil de fond.
#[derive(Debug, Clone)]
pub enum SourceInput {
    File(PathBuf),
    Url(String),
    PastedText {
        title: String,
        text: String,
    },
    Topic {
        topic: String,
        extra_context: Option<String>,
    },
}

/// Instantané léger des données Studio mis en cache par l'interface.
/// Ne charge ni le contenu complet des sources, ni les `script_json`, ni les `checkpoint_json`.
#[derive(Debug, Clone, Default)]
pub struct StudioSnapshot {
    pub projects: Vec<Project>,
    pub sources_by_project: HashMap<i64, Vec<SourceSummary>>,
    pub episodes_by_project: HashMap<i64, Vec<EpisodeSummary>>,
    pub jobs_by_project: HashMap<i64, Vec<Job>>,
    pub chapters_by_episode: HashMap<i64, Vec<ChapterTimestamp>>,
}

/// Service métier du Studio, indépendant d'egui.
/// Coordonne l'accès SQLite, la file de tâches en fil de fond et l'import asynchrone des sources.
pub struct StudioService {
    queue: Arc<JobQueue>,
    store: Arc<Mutex<StudioStore>>,
    voice_engine: Arc<dyn VoiceEngineManager>,
    runtime_config: Option<Arc<RwLock<StudioRuntimeConfig>>>,
    voice_cache_dir: PathBuf,
}

impl StudioService {
    /// Initialise le service complet de production (vrai `StudioPipeline` + `LocalVoiceEngineManager`).
    pub fn new_production(
        paths: StudioPipelinePaths,
        initial_prefs: &Preferences,
    ) -> Result<Self, String> {
        let runtime_config = Arc::new(RwLock::new(StudioRuntimeConfig::from_preferences(
            initial_prefs,
        )));
        let voice_manager = Arc::new(LocalVoiceEngineManager::new(paths.voice_root.clone()));
        let cache_dir = paths.voice_cache_dir.clone();
        let db_path = paths.db_path.clone();
        let executor = StudioPipeline::new_default(paths, Arc::clone(&runtime_config));
        Self::with_components(
            db_path,
            executor,
            voice_manager,
            Some(runtime_config),
            cache_dir,
        )
    }

    /// Initialise le service Studio avec un exécuteur de tâches injecté (`impl JobExecutor` ou `Box<dyn JobExecutor>`).
    /// Au démarrage : passe les tâches interrompues (`Running`) en `Paused`, rétablit les épisodes bloqués,
    /// puis remet en file les tâches restées `Queued`.
    #[cfg(test)]
    pub fn new<E: JobExecutor>(db_path: PathBuf, executor: E) -> Result<Self, String> {
        let base_dir = db_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let voice_root = base_dir.join(voice::VOICE_SUBDIR_NAME);
        let cache_dir = base_dir.join("studio-cache");
        let voice_manager = Arc::new(LocalVoiceEngineManager::new(voice_root));
        Self::with_components(db_path, executor, voice_manager, None, cache_dir)
    }

    /// Initialise le service avec un exécuteur, un gestionnaire de moteur de voix,
    /// une configuration dynamique et un dossier de cache injectés.
    pub fn with_components<E: JobExecutor>(
        db_path: PathBuf,
        executor: E,
        voice_engine: Arc<dyn VoiceEngineManager>,
        runtime_config: Option<Arc<RwLock<StudioRuntimeConfig>>>,
        voice_cache_dir: PathBuf,
    ) -> Result<Self, String> {
        let store = StudioStore::open(&db_path)
            .map_err(|e| format!("Impossible d'ouvrir la base Studio : {e}"))?;

        let now = Utc::now().timestamp_millis();
        store
            .recover_interrupted_jobs(now)
            .map_err(|e| format!("Impossible de récupérer les tâches interrompues : {e}"))?;

        let queued_jobs = store
            .list_jobs_by_status(JobStatus::Queued)
            .map_err(|e| format!("Impossible de lister les tâches en attente : {e}"))?;

        let queue = JobQueue::new(db_path, executor)?;
        for job in queued_jobs {
            queue.enqueue_existing(job.id)?;
        }

        Ok(Self {
            queue: Arc::new(queue),
            store: Arc::new(Mutex::new(store)),
            voice_engine,
            runtime_config,
            voice_cache_dir,
        })
    }

    pub fn update_runtime_config(&self, prefs: &Preferences) {
        if let Some(cfg) = &self.runtime_config {
            if let Ok(mut guard) = cfg.write() {
                *guard = StudioRuntimeConfig::from_preferences(prefs);
            }
        }
    }

    pub fn voice_engine_state(&self) -> VoiceEngineState {
        self.voice_engine.state()
    }

    pub fn refresh_voice_engine_state(&self) -> VoiceEngineState {
        self.voice_engine.refresh()
    }

    pub fn start_voice_engine_install(&self) -> Result<(), String> {
        self.voice_engine.start_install()
    }

    pub fn cancel_voice_engine_install(&self) -> Result<(), String> {
        self.voice_engine.cancel_install()
    }

    pub fn is_voice_engine_installing(&self) -> bool {
        self.voice_engine.is_installing()
    }

    pub fn is_agy_available(&self) -> bool {
        AgyEngine::new().is_available()
    }

    pub fn audio_cache_size_bytes(&self) -> u64 {
        pipeline::audio_cache_size_bytes(&self.voice_cache_dir)
    }

    pub fn clear_audio_cache(&self) -> Result<u64, String> {
        if self.has_running_or_queued_jobs() {
            return Err(
                "Impossible de vider le cache audio pendant qu'une tâche Studio est active."
                    .to_string(),
            );
        }
        pipeline::clear_audio_cache(&self.voice_cache_dir)
    }

    /// Indique sans requête SQLite si au moins une tâche est active ou en file d'attente.
    pub fn has_running_or_queued_jobs(&self) -> bool {
        self.queue.is_busy()
    }

    /// Compteur incrémenté dès qu'une tâche se termine (permet de recharger la bibliothèque sans course).
    pub fn completion_revision(&self) -> u64 {
        self.queue.completion_revision()
    }

    /// Met proprement en pause toute tâche active à la fermeture sans bloquer longtemps.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.queue.shutdown_with_timeout(timeout)
    }

    // --- Instantané léger pour l'interface ---

    pub fn snapshot(&self) -> Result<StudioSnapshot, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;

        let projects = store
            .list_projects()
            .map_err(|e| format!("Impossible de lister les projets Studio : {e}"))?;

        let mut sources_by_project = HashMap::with_capacity(projects.len());
        let mut episodes_by_project = HashMap::with_capacity(projects.len());
        let mut jobs_by_project = HashMap::with_capacity(projects.len());
        let mut chapters_by_episode = HashMap::new();

        for proj in &projects {
            let srcs = store
                .list_source_summaries_for_project(proj.id)
                .map_err(|e| format!("Impossible de lire les sources du projet : {e}"))?;
            let eps = store
                .list_episode_summaries_for_project(proj.id)
                .map_err(|e| format!("Impossible de lire les épisodes du projet : {e}"))?;
            let jobs = store
                .list_jobs_lightweight_for_project(proj.id)
                .map_err(|e| format!("Impossible de lire les tâches du projet : {e}"))?;

            for ep in &eps {
                if ep.status == StudioEpisodeStatus::Ready {
                    if let Some(audio) = ep.audio_path.as_deref() {
                        if let Some(chapters) = pipeline::read_episode_chapters(Path::new(audio)) {
                            if !chapters.is_empty() {
                                chapters_by_episode.insert(ep.id, chapters);
                            }
                        }
                    }
                }
            }

            sources_by_project.insert(proj.id, srcs);
            episodes_by_project.insert(proj.id, eps);
            jobs_by_project.insert(proj.id, jobs);
        }

        Ok(StudioSnapshot {
            projects,
            sources_by_project,
            episodes_by_project,
            jobs_by_project,
            chapters_by_episode,
        })
    }

    // --- Projets ---

    pub fn create_project(
        &self,
        title: String,
        description: String,
        settings: ProjectSettings,
    ) -> Result<Project, String> {
        let clean_title = title.trim().to_string();
        if clean_title.is_empty() {
            return Err("Le titre du projet ne peut pas être vide.".to_string());
        }
        settings.validate()?;

        let now = Utc::now().timestamp_millis();
        let mut project = Project {
            id: 0,
            title: clean_title,
            description: description.trim().to_string(),
            settings,
            created_at: now,
            updated_at: now,
        };

        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        project.id = store
            .insert_project(&project)
            .map_err(|e| format!("Impossible de créer le projet : {e}"))?;

        let ep_count = project.settings.episode_count;
        for idx in 1..=ep_count {
            let ep_title = if ep_count == 1 {
                project.title.clone()
            } else {
                format!("Épisode {idx}")
            };
            let ep = StudioEpisode {
                id: 0,
                project_id: project.id,
                episode_number: idx as i32,
                title: ep_title,
                status: StudioEpisodeStatus::Draft,
                script_json: None,
                audio_path: None,
                library_episode_id: None,
                created_at: now,
                updated_at: now,
            };
            store
                .insert_episode(&ep)
                .map_err(|e| format!("Impossible de créer l'épisode {idx} : {e}"))?;
        }

        Ok(project)
    }

    #[cfg(test)]
    pub fn get_project(&self, project_id: i64) -> Result<Option<Project>, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .get_project(project_id)
            .map_err(|e| format!("Impossible de lire le projet : {e}"))
    }

    pub fn update_project(
        &self,
        project_id: i64,
        title: String,
        description: String,
        settings: ProjectSettings,
    ) -> Result<Project, String> {
        let clean_title = title.trim().to_string();
        if clean_title.is_empty() {
            return Err("Le titre du projet ne peut pas être vide.".to_string());
        }
        settings.validate()?;

        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let Some(mut project) = store
            .get_project(project_id)
            .map_err(|e| format!("Impossible de lire le projet : {e}"))?
        else {
            return Err("Projet Studio introuvable.".to_string());
        };

        let now = Utc::now().timestamp_millis();
        project.title = clean_title;
        project.description = description.trim().to_string();
        project.settings = settings;
        project.updated_at = now;

        store
            .update_project(&project)
            .map_err(|e| format!("Impossible de mettre à jour le projet : {e}"))?;

        // Synchronise les épisodes brouillons si le nombre d'épisodes a augmenté.
        let existing_eps = store
            .list_episodes_for_project(project.id)
            .map_err(|e| format!("Impossible de lire les épisodes du projet : {e}"))?;
        let current_max = existing_eps
            .iter()
            .map(|e| e.episode_number)
            .max()
            .unwrap_or(0);
        let desired = project.settings.episode_count as i32;
        if desired > current_max {
            for idx in (current_max + 1)..=desired {
                let ep = StudioEpisode {
                    id: 0,
                    project_id: project.id,
                    episode_number: idx,
                    title: format!("Épisode {idx}"),
                    status: StudioEpisodeStatus::Draft,
                    script_json: None,
                    audio_path: None,
                    library_episode_id: None,
                    created_at: now,
                    updated_at: now,
                };
                store
                    .insert_episode(&ep)
                    .map_err(|e| format!("Impossible d'ajouter l'épisode {idx} : {e}"))?;
            }
        } else if desired < current_max {
            // Retire uniquement les épisodes excédentaires encore vierges (Draft sans script/audio ni tâche active).
            let jobs = store
                .list_jobs_for_project(project.id)
                .map_err(|e| format!("Impossible de lire les tâches du projet : {e}"))?;
            for ep in existing_eps.iter().rev() {
                if ep.episode_number > desired
                    && ep.status == StudioEpisodeStatus::Draft
                    && ep.script_json.is_none()
                    && ep.audio_path.is_none()
                    && !jobs
                        .iter()
                        .any(|j| j.episode_id == Some(ep.id) && !j.status.is_terminal())
                {
                    let _ = store.delete_episode(ep.id);
                }
            }
        }

        Ok(project)
    }

    /// Supprime un projet Studio (les fichiers audio et la bibliothèque sont conservés).
    /// Refuse la suppression tant qu'une tâche du projet est active (`Running` ou `Queued`).
    #[cfg(test)]
    pub fn delete_project(&self, project_id: i64) -> Result<(), String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let jobs = store
            .list_jobs_for_project(project_id)
            .map_err(|e| format!("Impossible de vérifier les tâches du projet : {e}"))?;

        if jobs
            .iter()
            .any(|j| matches!(j.status, JobStatus::Running | JobStatus::Queued))
        {
            return Err(
                "Impossible de supprimer ce projet tant qu'une tâche est active. Annulez-la d'abord."
                    .to_string(),
            );
        }

        store
            .delete_project(project_id)
            .map_err(|e| format!("Impossible de supprimer le projet : {e}"))
    }

    /// Annule d'abord toute tâche active du projet, attend sa fin sans bloquer l'interface,
    /// puis supprime le projet en base (sans toucher aux fichiers audio).
    pub fn cancel_and_delete_project_async(
        &self,
        project_id: i64,
    ) -> mpsc::Receiver<Result<i64, String>> {
        let queue = Arc::clone(&self.queue);
        let store = Arc::clone(&self.store);
        let (tx, rx) = mpsc::channel();

        thread::Builder::new()
            .name(format!("podvault-studio-delete-{project_id}"))
            .spawn(move || {
                let res = (|| -> Result<i64, String> {
                    let jobs = {
                        let guard = store
                            .lock()
                            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
                        guard
                            .list_jobs_for_project(project_id)
                            .map_err(|e| format!("Impossible de lister les tâches : {e}"))?
                    };

                    let mut active_ids = Vec::new();
                    for job in jobs {
                        if !job.status.is_terminal() {
                            let _ = queue.cancel(job.id);
                            if matches!(job.status, JobStatus::Running | JobStatus::Queued) {
                                active_ids.push(job.id);
                            }
                        }
                    }

                    for job_id in active_ids {
                        queue.wait_for_job(job_id, Duration::from_secs(15))?;
                    }

                    let guard = store
                        .lock()
                        .map_err(|_| "Accès base Studio indisponible.".to_string())?;
                    let remaining = guard
                        .list_jobs_for_project(project_id)
                        .map_err(|e| format!("Impossible de vérifier les tâches : {e}"))?;
                    if remaining
                        .iter()
                        .any(|j| matches!(j.status, JobStatus::Running | JobStatus::Queued))
                    {
                        return Err(
                            "Une tâche active du projet n'a pas pu s'arrêter avant la suppression."
                                .to_string(),
                        );
                    }
                    guard
                        .delete_project(project_id)
                        .map_err(|e| format!("Impossible de supprimer le projet : {e}"))?;
                    Ok(project_id)
                })();
                let _ = tx.send(res);
            })
            .ok();

        rx
    }

    // --- Sources (en fil de fond) ---

    /// Extrait une source en fil de fond sans encore l'enregistrer en base
    /// (utile lors de la création d'un nouveau projet avant validation).
    pub fn extract_source_async(input: SourceInput) -> mpsc::Receiver<Result<Source, String>> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("podvault-studio-source-extract".to_string())
            .spawn(move || {
                let res = extract_source_sync(input);
                let _ = tx.send(res);
            })
            .ok();
        rx
    }

    /// Extrait puis enregistre une source pour un projet existant, en fil de fond.
    pub fn add_source_async(
        &self,
        project_id: i64,
        input: SourceInput,
    ) -> mpsc::Receiver<Result<Source, String>> {
        let store = Arc::clone(&self.store);
        let (tx, rx) = mpsc::channel();

        thread::Builder::new()
            .name(format!("podvault-studio-source-{project_id}"))
            .spawn(move || {
                let res = extract_source_sync(input).and_then(|src| {
                    let mut source = src.with_project(project_id);
                    let guard = store
                        .lock()
                        .map_err(|_| "Accès base Studio indisponible.".to_string())?;
                    source.id = guard
                        .insert_source(&source)
                        .map_err(|e| format!("Impossible d'enregistrer la source : {e}"))?;
                    Ok(source)
                });
                let _ = tx.send(res);
            })
            .ok();

        rx
    }

    pub fn insert_prepared_source(
        &self,
        project_id: i64,
        source: Source,
    ) -> Result<Source, String> {
        let mut src = source.with_project(project_id);
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        src.id = store
            .insert_source(&src)
            .map_err(|e| format!("Impossible d'enregistrer la source : {e}"))?;
        Ok(src)
    }

    #[cfg(test)]
    pub fn list_sources(&self, project_id: i64) -> Result<Vec<Source>, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .list_sources_for_project(project_id)
            .map_err(|e| format!("Impossible de lister les sources : {e}"))
    }

    pub fn delete_source(&self, source_id: i64) -> Result<(), String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .delete_source(source_id)
            .map_err(|e| format!("Impossible de supprimer la source : {e}"))
    }

    // --- Épisodes et script ---

    #[cfg(test)]
    pub fn list_episodes(&self, project_id: i64) -> Result<Vec<StudioEpisode>, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .list_episodes_for_project(project_id)
            .map_err(|e| format!("Impossible de lister les épisodes Studio : {e}"))
    }

    /// Charge un épisode complet (avec `script_json`) à la demande, à l'ouverture de l'éditeur.
    pub fn get_episode(&self, episode_id: i64) -> Result<Option<StudioEpisode>, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        store
            .get_episode(episode_id)
            .map_err(|e| format!("Impossible de lire l'épisode Studio : {e}"))
    }

    /// Enregistre un script modifié sur l'épisode Studio.
    pub fn save_episode_script(
        &self,
        episode_id: i64,
        script: &EpisodeScript,
    ) -> Result<StudioEpisode, String> {
        let json = serde_json::to_string_pretty(script)
            .map_err(|e| format!("Impossible de sérialiser le script : {e}"))?;

        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let Some(mut ep) = store
            .get_episode(episode_id)
            .map_err(|e| format!("Impossible de lire l'épisode : {e}"))?
        else {
            return Err("Épisode Studio introuvable.".to_string());
        };

        let jobs = store
            .list_jobs_for_project(ep.project_id)
            .map_err(|e| format!("Impossible de vérifier les tâches de l'épisode : {e}"))?;
        if jobs.iter().any(|j| {
            j.episode_id == Some(episode_id)
                && matches!(j.status, JobStatus::Running | JobStatus::Queued)
        }) {
            return Err(
                "Une tâche est en cours sur cet épisode. Mettez-la en pause ou annulez-la avant d'enregistrer le script."
                    .to_string(),
            );
        }

        ep.script_json = Some(json);
        if !script.title.trim().is_empty() {
            ep.title = script.title.trim().to_string();
        }
        if matches!(
            ep.status,
            StudioEpisodeStatus::Draft | StudioEpisodeStatus::Failed
        ) {
            ep.status = StudioEpisodeStatus::ScriptReady;
        }
        ep.updated_at = Utc::now().timestamp_millis();

        store
            .update_episode(&ep)
            .map_err(|e| format!("Impossible d'enregistrer le script : {e}"))?;
        Ok(ep)
    }

    // --- Tâches (Jobs) ---

    fn enqueue_checked(
        &self,
        project_id: i64,
        episode_id: Option<i64>,
        kind: JobKind,
        initial_step: String,
        initial_checkpoint: Option<String>,
    ) -> Result<Job, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;

        if store
            .get_project(project_id)
            .map_err(|e| format!("Impossible de lire le projet : {e}"))?
            .is_none()
        {
            return Err("Projet Studio introuvable.".to_string());
        }

        if let Some(eid) = episode_id {
            match store
                .get_episode(eid)
                .map_err(|e| format!("Impossible de lire l'épisode : {e}"))?
            {
                Some(ep) if ep.project_id == project_id => {}
                _ => return Err("Épisode Studio introuvable dans ce projet.".to_string()),
            }
        }

        let existing = store
            .list_jobs_for_project(project_id)
            .map_err(|e| format!("Impossible de vérifier les tâches existantes : {e}"))?;
        if has_non_terminal_conflict(&existing, episode_id, None) {
            return Err(
                "Une tâche non terminée existe déjà pour cet épisode. Reprenez-la ou annulez-la avant d'en lancer une nouvelle."
                    .to_string(),
            );
        }

        let now = Utc::now().timestamp_millis();
        let mut job = Job {
            id: 0,
            project_id,
            episode_id,
            kind,
            status: JobStatus::Queued,
            current_step: initial_step,
            progress_done: 0,
            progress_total: 0,
            error: None,
            checkpoint_json: initial_checkpoint,
            created_at: now,
            updated_at: now,
        };

        job.id = self.queue.enqueue(&job)?;
        Ok(job)
    }

    pub fn start_generate_script(
        &self,
        project_id: i64,
        episode_id: Option<i64>,
    ) -> Result<Job, String> {
        self.enqueue_checked(
            project_id,
            episode_id,
            JobKind::GenerateScript,
            "Écriture du script en attente".to_string(),
            None,
        )
    }

    pub fn start_synthesize_audio(
        &self,
        project_id: i64,
        episode_id: Option<i64>,
    ) -> Result<Job, String> {
        self.enqueue_checked(
            project_id,
            episode_id,
            JobKind::SynthesizeAudio,
            "Production audio en attente".to_string(),
            None,
        )
    }

    pub fn start_full_pipeline(
        &self,
        project_id: i64,
        episode_id: Option<i64>,
    ) -> Result<Job, String> {
        self.enqueue_checked(
            project_id,
            episode_id,
            JobKind::FullPipeline,
            "Production complète en attente".to_string(),
            None,
        )
    }

    /// Lance la régénération audio d'une seule réplique identifiée par `(chapter_idx, cue_idx)`.
    pub fn regenerate_line(
        &self,
        project_id: i64,
        episode_id: i64,
        chapter_idx: usize,
        cue_idx: usize,
    ) -> Result<Job, String> {
        {
            let store = self
                .store
                .lock()
                .map_err(|_| "Accès base Studio indisponible.".to_string())?;
            let Some(ep) = store
                .get_episode(episode_id)
                .map_err(|e| format!("Impossible de lire l'épisode : {e}"))?
            else {
                return Err("Épisode Studio introuvable.".to_string());
            };
            if ep.project_id != project_id {
                return Err("L'épisode n'appartient pas à ce projet.".to_string());
            }
            let Some(raw_script) = ep.script_json.as_deref() else {
                return Err("Aucun script enregistré pour cet épisode.".to_string());
            };
            let script: EpisodeScript = serde_json::from_str(raw_script)
                .map_err(|e| format!("Script d'épisode invalide : {e}"))?;
            let cue = script
                .chapters
                .get(chapter_idx)
                .and_then(|c| c.cues.get(cue_idx));
            if !matches!(cue, Some(Cue::Line { .. })) {
                return Err("La réplique sélectionnée est introuvable dans le script.".to_string());
            }
        }

        let checkpoint = serde_json::json!({
            "mode": "regenerate_line",
            "chapter_index": chapter_idx,
            "cue_index": cue_idx,
        })
        .to_string();

        self.enqueue_checked(
            project_id,
            Some(episode_id),
            JobKind::SynthesizeAudio,
            format!(
                "Régénération de la réplique (chapitre {}, repère {})",
                chapter_idx + 1,
                cue_idx + 1
            ),
            Some(checkpoint),
        )
    }

    pub fn pause_job(&self, job_id: i64) -> Result<bool, String> {
        self.queue.pause(job_id)
    }

    pub fn resume_job(&self, job_id: i64) -> Result<bool, String> {
        self.queue.resume(job_id)
    }

    pub fn cancel_job(&self, job_id: i64) -> Result<bool, String> {
        self.queue.cancel(job_id)
    }

    /// Relance une tâche en échec (`Failed` -> `Queued` atomique) en conservant son checkpoint.
    /// Vérifie qu'aucune autre tâche non terminée n'existe déjà pour le même épisode.
    pub fn retry_job(&self, job_id: i64) -> Result<bool, String> {
        let store = self
            .store
            .lock()
            .map_err(|_| "Accès base Studio indisponible.".to_string())?;
        let Some(job) = store
            .get_job(job_id)
            .map_err(|e| format!("Impossible de lire la tâche : {e}"))?
        else {
            return Err("Tâche Studio introuvable.".to_string());
        };
        if job.status != JobStatus::Failed {
            return Ok(false);
        }

        let existing = store
            .list_jobs_for_project(job.project_id)
            .map_err(|e| format!("Impossible de vérifier les tâches existantes : {e}"))?;
        if has_non_terminal_conflict(&existing, job.episode_id, Some(job_id)) {
            return Err(
                "Une autre tâche non terminée est déjà présente pour cet épisode.".to_string(),
            );
        }

        self.queue.retry(job_id)
    }

    #[cfg(test)]
    pub fn get_job(&self, job_id: i64) -> Result<Option<Job>, String> {
        self.queue.get_job(job_id)
    }

    #[cfg(test)]
    pub(crate) fn wait_for_job(
        &self,
        job_id: i64,
        timeout: Duration,
    ) -> Result<Option<Job>, String> {
        self.queue.wait_for_job(job_id, timeout)
    }
}

fn has_non_terminal_conflict(
    jobs: &[Job],
    episode_id: Option<i64>,
    ignore_job_id: Option<i64>,
) -> bool {
    jobs.iter().any(|j| {
        Some(j.id) != ignore_job_id
            && !j.status.is_terminal()
            && (j.episode_id == episode_id || j.episode_id.is_none() || episode_id.is_none())
    })
}

fn extract_source_sync(input: SourceInput) -> Result<Source, String> {
    match input {
        SourceInput::File(path) => sources::from_file(&path),
        SourceInput::Url(url) => sources::from_web_url(&url),
        SourceInput::PastedText { title, text } => sources::from_pasted_text(&title, &text),
        SourceInput::Topic {
            topic,
            extra_context,
        } => sources::from_topic(&topic, extra_context.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::jobs::{JobAbort, JobContext};
    use crate::studio::model::SourceKind;
    use crate::studio::script::{Chapter, SCRIPT_VERSION};
    use std::sync::atomic::{AtomicU64, AtomicU8};

    static SVC_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_db(name: &str) -> (PathBuf, PathBuf) {
        let n = SVC_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "podvault_studio_service_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("studio.db");
        let _ = crate::db::Database::open(&db_path).unwrap();
        (dir, db_path)
    }

    struct FnExec<F>(F);

    fn fn_exec<F>(f: F) -> FnExec<F>
    where
        F: Fn(&Job, &JobContext<'_>) -> Result<(), JobAbort> + Send + Sync + 'static,
    {
        FnExec(f)
    }

    impl<F> JobExecutor for FnExec<F>
    where
        F: Fn(&Job, &JobContext<'_>) -> Result<(), JobAbort> + Send + Sync + 'static,
    {
        fn execute(&self, job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort> {
            (self.0)(job, ctx)
        }
    }

    #[test]
    fn startup_recovers_running_jobs_to_paused_and_requeues_queued_jobs() {
        let (dir, db_path) = temp_db("startup_recovery");

        let (running_id, queued_id, stuck_script_ep_id, stuck_synth_ep_id) = {
            let store = StudioStore::open(&db_path).unwrap();
            let project_id = store
                .insert_project(&Project {
                    id: 0,
                    title: "Projet reprise".into(),
                    description: String::new(),
                    settings: ProjectSettings::default(),
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();

            let ep1 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id,
                    episode_number: 1,
                    title: "Ep 1".into(),
                    status: StudioEpisodeStatus::Scripting,
                    script_json: None,
                    audio_path: None,
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            let ep2 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id,
                    episode_number: 2,
                    title: "Ep 2".into(),
                    status: StudioEpisodeStatus::Synthesizing,
                    script_json: Some(r#"{"version":1,"title":"Ep 2","summary":"","chapters":[]}"#.into()),
                    audio_path: None,
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();

            let running_id = store
                .insert_job(&Job {
                    id: 0,
                    project_id,
                    episode_id: None,
                    kind: JobKind::FullPipeline,
                    status: JobStatus::Running,
                    current_step: "synthèse 3/6".into(),
                    progress_done: 3,
                    progress_total: 6,
                    error: None,
                    checkpoint_json: Some(r#"{"segment":3}"#.into()),
                    created_at: 10,
                    updated_at: 10,
                })
                .unwrap();

            let queued_id = store
                .insert_job(&Job {
                    id: 0,
                    project_id,
                    episode_id: None,
                    kind: JobKind::GenerateScript,
                    status: JobStatus::Queued,
                    current_step: "en attente".into(),
                    progress_done: 0,
                    progress_total: 1,
                    error: None,
                    checkpoint_json: None,
                    created_at: 20,
                    updated_at: 20,
                })
                .unwrap();

            (running_id, queued_id, ep1, ep2)
        };

        let executor: Box<dyn JobExecutor> = Box::new(fn_exec(|_job, ctx| {
            ctx.report_progress("terminé", 1, 1)
                .map_err(JobAbort::Failed)?;
            Ok(())
        }));

        let service = StudioService::new(db_path, executor).unwrap();

        // Aucun épisode ne doit rester bloqué sur Scripting / Synthesizing après redémarrage.
        assert_eq!(
            service.get_episode(stuck_script_ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::Draft
        );
        assert_eq!(
            service.get_episode(stuck_synth_ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );

        let queued_after = service
            .wait_for_job(queued_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(queued_after.status, JobStatus::Done);

        let running_after = service.get_job(running_id).unwrap().unwrap();
        assert_eq!(running_after.status, JobStatus::Paused);
        assert_eq!(
            running_after.checkpoint_json.as_deref(),
            Some(r#"{"segment":3}"#)
        );

        assert!(service.resume_job(running_id).unwrap());
        let resumed_done = service
            .wait_for_job(running_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(resumed_done.status, JobStatus::Done);

        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_single_non_terminal_job_per_episode_and_retries_failed_from_checkpoint() {
        let (dir, db_path) = temp_db("single_job_and_retry");

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let attempt = Arc::new(AtomicU8::new(0));
        let attempt_worker = Arc::clone(&attempt);

        let service = StudioService::new(
            db_path,
            fn_exec(move |job, ctx| {
                let n = attempt_worker.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    ctx.save_checkpoint(r#"{"chapter":1}"#)
                        .map_err(JobAbort::Failed)?;
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                    return Err(JobAbort::Failed("Échec simulé".to_string()));
                }
                if n == 1 {
                    assert_eq!(job.checkpoint_json.as_deref(), Some(r#"{"chapter":1}"#));
                }
                Ok(())
            }),
        )
        .unwrap();

        let project = service
            .create_project("Test".into(), String::new(), ProjectSettings::default())
            .unwrap();
        let episodes = service.list_episodes(project.id).unwrap();
        assert_eq!(episodes.len(), 1);
        let ep_id = episodes[0].id;

        let job = service
            .start_generate_script(project.id, Some(ep_id))
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let dup = service.start_full_pipeline(project.id, Some(ep_id));
        assert!(dup.is_err());

        release_tx.send(()).unwrap();
        let failed = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, JobStatus::Failed);
        assert_eq!(failed.checkpoint_json.as_deref(), Some(r#"{"chapter":1}"#));

        assert!(service.retry_job(job.id).unwrap());
        let done = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);

        let next_job = service
            .start_synthesize_audio(project.id, Some(ep_id))
            .unwrap();
        let next_done = service
            .wait_for_job(next_job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(next_done.status, JobStatus::Done);

        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_deleting_project_with_active_job_and_cancels_async_before_deleting() {
        let (dir, db_path) = temp_db("delete_active");

        let (started_tx, started_rx) = mpsc::channel::<()>();
        let service = StudioService::new(
            db_path,
            fn_exec(move |_job, ctx| {
                let _ = started_tx.send(());
                loop {
                    ctx.check_stop()?;
                    thread::sleep(Duration::from_millis(10));
                }
            }),
        )
        .unwrap();

        let project = service
            .create_project("À supprimer".into(), String::new(), ProjectSettings::default())
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let _job = service
            .start_full_pipeline(project.id, Some(ep_id))
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        assert!(service.delete_project(project.id).is_err());

        let rx = service.cancel_and_delete_project_async(project.id);
        let deleted_id = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(deleted_id, project.id);
        assert!(service.get_project(project.id).unwrap().is_none());

        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_source_import_and_script_save_and_regenerate_line_and_lightweight_snapshot() {
        let (dir, db_path) = temp_db("sources_and_script");
        let service = StudioService::new(
            db_path,
            fn_exec(|job, _ctx| {
                assert_eq!(job.kind, JobKind::SynthesizeAudio);
                let ckpt = job.checkpoint_json.as_deref().unwrap_or("");
                assert!(ckpt.contains("regenerate_line"));
                Ok(())
            }),
        )
        .unwrap();

        let project = service
            .create_project("Sources".into(), String::new(), ProjectSettings::default())
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let text_body = "Un texte de source intéressant.";
        let rx = service.add_source_async(
            project.id,
            SourceInput::PastedText {
                title: "Notes".into(),
                text: text_body.into(),
            },
        );
        let src = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(src.kind, SourceKind::Text);
        assert_eq!(service.list_sources(project.id).unwrap().len(), 1);

        // Snapshot léger avant sauvegarde du script
        let snap1 = service.snapshot().unwrap();
        let src_summaries = &snap1.sources_by_project[&project.id];
        assert_eq!(src_summaries.len(), 1);
        assert_eq!(src_summaries[0].content_chars, text_body.chars().count());
        let ep_summaries1 = &snap1.episodes_by_project[&project.id];
        assert!(!ep_summaries1[0].has_script);

        // Enregistrement d'un script modifié
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Mon épisode".into(),
            summary: "Résumé".into(),
            chapters: vec![Chapter {
                title: "Introduction".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Bonjour à toutes et à tous.".into(),
                    tone: "chaleureux".into(),
                    pan: 0.0,
                }],
            }],
        };
        let saved_ep = service.save_episode_script(ep_id, &script).unwrap();
        assert_eq!(saved_ep.status, StudioEpisodeStatus::ScriptReady);
        assert!(saved_ep.script_json.is_some());

        // Snapshot léger reflète has_script = true sans charger le JSON complet
        let snap2 = service.snapshot().unwrap();
        assert!(snap2.episodes_by_project[&project.id][0].has_script);

        let job = service.regenerate_line(project.id, ep_id, 0, 0).unwrap();
        let done = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);

        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_voice_engine_manager_progress_cancel_and_uv_error() {
        let (dir, _db_path) = temp_db("voice_mgr");
        let voice_root = dir.join("studio-voix");

        // 1. Erreur uv manquant lisible
        let mgr_uv = LocalVoiceEngineManager::with_installer(
            voice_root.clone(),
            Arc::new(|_root, _cancel, _prog| {
                Err(VoiceError::UvNotFound(voice::uv_missing_instructions()))
            }),
        );
        assert!(matches!(
            mgr_uv.state(),
            VoiceEngineState::NotInstalled { .. }
        ));
        mgr_uv.start_install().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mgr_uv.is_installing() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        match mgr_uv.state() {
            VoiceEngineState::Error(msg) => assert!(msg.contains("uv")),
            other => panic!("Attendu Error(uv), reçu : {other:?}"),
        }

        // 2. Progression + annulation en fil de fond
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let mgr_cancel = LocalVoiceEngineManager::with_installer(
            voice_root.clone(),
            Arc::new(move |_root, cancel, prog| {
                prog(InstallProgress {
                    step: "Étape de test".into(),
                    done: 1,
                    total: 5,
                });
                let _ = entered_tx.send(());
                while !cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(VoiceError::Cancelled)
            }),
        );
        mgr_cancel.start_install().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(mgr_cancel.is_installing());
        mgr_cancel.cancel_install().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mgr_cancel.is_installing() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            mgr_cancel.state(),
            VoiceEngineState::NotInstalled { .. }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
