//! Exécuteur réel du pipeline Studio : rédaction (agy/writer), synthèse vocale,
//! mixage, encodage MP3, étiquetage ID3v2 + pochette, fichiers compagnons et
//! intégration dans la bibliothèque PodVault.

use crate::db::Database;
use crate::model::{Episode, Podcast, Preferences};
use crate::studio::agy::{AgyEngine, EngineError, TextEngine};
use crate::studio::jobs::{JobAbort, JobContext, JobExecutor, StopRequest};
use crate::studio::mix::{self, MixError, MixSettings};
use crate::studio::model::{
    ChapterTimestamp, EpisodeChaptersFile, Job, JobKind, Project, ProjectSettings, Source,
    SourceKind, StudioEpisode, StudioEpisodeStatus,
};
use crate::studio::script::{Cue, EpisodeScript};
use crate::studio::sounds::{default_user_sounds_dir, SoundCatalogue};
use crate::studio::store::{ProjectStateRow, StudioStore};
use crate::studio::voice::{
    self, EncodeMp3Request, EpisodeSynthOptions, InstallState, ProcessVoiceEngine, VoiceEngine,
    VoiceError, WorkerTimeouts,
};
use crate::studio::writer::{
    self, EpisodePlan, PreparedSources, SeriesPlan, WriterCheckpoint, WriterConfig, WriterError,
};
use chrono::{Datelike, NaiveDate, Utc};
use image::{ImageFormat, Rgb, RgbImage};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, Tag, TagExt, TagType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STUDIO_COMMENT_TAG: &str = "Créé avec PodVault Studio (voix de synthèse)";
pub const VOICE_NOT_INSTALLED_MARKER: &str = "Moteur vocal local non installé";

const MP3_BITRATE_KBPS: u32 = 160;
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(250); // 4 écritures/s maximum
const MIN_FREE_DISK_BYTES: u64 = 32 * 1024 * 1024; // 32 Mo de marge minimale
const MAX_PROJECT_DIR_CHARS: usize = 60;
const MAX_EPISODE_TITLE_CHARS: usize = 80;
const COVER_SIZE_PX: u32 = 512;

pub type TextEngineFactory =
    Arc<dyn Fn() -> Result<Box<dyn TextEngine>, EngineError> + Send + Sync>;
pub type VoiceEngineFactory =
    Arc<dyn Fn() -> Result<Box<dyn VoiceEngine>, VoiceError> + Send + Sync>;

/// Réglages dynamiques issus des `Preferences`, lus à chaque production.
#[derive(Debug, Clone)]
pub struct StudioRuntimeConfig {
    pub output_root: PathBuf,
    pub voice_volume: f32,
    pub sfx_volume: f32,
    pub music_volume: f32,
}

impl StudioRuntimeConfig {
    pub fn from_preferences(prefs: &Preferences) -> Self {
        Self {
            output_root: resolve_output_root(prefs.studio_output_dir.as_deref()),
            voice_volume: prefs.studio_voice_volume.clamp(0.0, 2.0),
            sfx_volume: prefs.studio_sfx_volume.clamp(0.0, 2.0),
            music_volume: prefs.studio_music_volume.clamp(0.0, 2.0),
        }
    }
}

/// Chemins techniques injectables (isolés en dossier temporaire pendant les tests).
#[derive(Debug, Clone)]
pub struct StudioPipelinePaths {
    pub db_path: PathBuf,
    pub covers_dir: PathBuf,
    pub voice_root: PathBuf,
    pub voice_cache_dir: PathBuf,
    pub user_sounds_dir: PathBuf,
}

impl StudioPipelinePaths {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let voice_root = data_dir.join(voice::VOICE_SUBDIR_NAME);
        let voice_cache_dir = data_dir.join("studio-cache");
        let covers_dir = data_dir.join("covers");
        let user_sounds_dir = default_user_sounds_dir();
        Self {
            db_path: data_dir.join("podvault.db"),
            covers_dir,
            voice_root,
            voice_cache_dir,
            user_sounds_dir,
        }
    }
}

/// Dossier de sortie par défaut : `<Musique de l'utilisateur>/PodVault Studio`.
pub fn default_studio_output_root() -> PathBuf {
    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(music_dir) = user_dirs.audio_dir() {
            return music_dir.join("PodVault Studio");
        }
        return user_dirs.home_dir().join("Music").join("PodVault Studio");
    }
    PathBuf::from("PodVault Studio")
}

/// Résout le dossier de sortie configuré dans `Preferences`, ou le dossier par défaut.
pub fn resolve_output_root(custom: Option<&str>) -> PathBuf {
    match custom.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => PathBuf::from(raw).components().collect(),
        None => default_studio_output_root(),
    }
}

/// Indique si un message d'erreur de tâche signale un moteur vocal local absent.
pub fn is_voice_not_installed_error(err: &str) -> bool {
    err.contains(VOICE_NOT_INSTALLED_MARKER)
}

/// Retourne le chemin du fichier compagnon `.chapitres.json` associé à un MP3 Studio.
pub fn chapters_path_for_audio(audio_path: &Path) -> PathBuf {
    sibling_with_suffix(audio_path, ".chapitres.json")
}

/// Retourne le chemin du fichier compagnon `.txt` associé à un MP3 Studio.
#[cfg(test)]
pub fn transcript_path_for_audio(audio_path: &Path) -> PathBuf {
    sibling_with_suffix(audio_path, ".txt")
}

fn sibling_with_suffix(audio_path: &Path, suffix: &str) -> PathBuf {
    let parent = audio_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = audio_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("episode");
    let stem = strip_extension_ci(file_name, ".mp3").unwrap_or(file_name);
    parent.join(format!("{stem}{suffix}"))
}

fn strip_extension_ci<'a>(name: &'a str, ext: &str) -> Option<&'a str> {
    if name.len() >= ext.len() {
        let split = name.len() - ext.len();
        if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(ext) {
            return Some(&name[..split]);
        }
    }
    None
}

/// Lit les chapitres horodatés depuis `<ep>.chapitres.json` s'il existe et est valide.
pub fn read_episode_chapters(audio_path: &Path) -> Option<Vec<ChapterTimestamp>> {
    let path = chapters_path_for_audio(audio_path);
    let raw = fs::read_to_string(&path).ok()?;
    let parsed: EpisodeChaptersFile = serde_json::from_str(&raw).ok()?;
    Some(parsed.chapters)
}

/// Calcule la taille totale (en octets) du cache audio Studio (`voices/`, `lines/`, `tmp/`).
pub fn audio_cache_size_bytes(cache_dir: &Path) -> u64 {
    if !cache_dir.exists() {
        return 0;
    }
    walkdir::WalkDir::new(cache_dir)
        .follow_links(false)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum()
}

/// Vide le cache audio Studio (voix de référence, répliques et temporaires) sans toucher aux MP3 publiés.
pub fn clear_audio_cache(cache_dir: &Path) -> Result<u64, String> {
    let freed = audio_cache_size_bytes(cache_dir);
    if !cache_dir.exists() {
        return Ok(0);
    }
    for sub in ["voices", "lines", "tmp"] {
        let dir = cache_dir.join(sub);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| {
                format!(
                    "Impossible de vider le dossier de cache « {} » : {e}",
                    dir.display()
                )
            })?;
        }
    }
    Ok(freed)
}

/// Point de reprise sérialisé dans `studio_jobs.checkpoint_json`.
/// Compatible avec le format initial créé par `StudioService::regenerate_line`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PipelineCheckpoint {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    chapter_index: Option<usize>,
    #[serde(default)]
    cue_index: Option<usize>,
    #[serde(default)]
    regen_seed_applied: bool,
    #[serde(default)]
    current_episode_id: Option<i64>,
    #[serde(default)]
    completed_episode_ids: Vec<i64>,
    #[serde(default)]
    writer_checkpoint: Option<WriterCheckpoint>,
    #[serde(default)]
    stage: Option<String>,
}

/// Exécuteur réel du pipeline Studio (écriture, voix, mixage, encodage, tags et bibliothèque).
pub struct StudioPipeline {
    paths: StudioPipelinePaths,
    runtime_config: Arc<RwLock<StudioRuntimeConfig>>,
    writer_config: WriterConfig,
    text_factory: TextEngineFactory,
    voice_factory: VoiceEngineFactory,
}

impl StudioPipeline {
    pub fn new(
        paths: StudioPipelinePaths,
        runtime_config: Arc<RwLock<StudioRuntimeConfig>>,
        text_factory: TextEngineFactory,
        voice_factory: VoiceEngineFactory,
    ) -> Self {
        Self {
            paths,
            runtime_config,
            writer_config: WriterConfig::default(),
            text_factory,
            voice_factory,
        }
    }

    pub fn new_default(
        paths: StudioPipelinePaths,
        runtime_config: Arc<RwLock<StudioRuntimeConfig>>,
    ) -> Self {
        let text_factory: TextEngineFactory = Arc::new(|| {
            let engine = AgyEngine::new();
            engine.resolve_executable()?;
            Ok(Box::new(engine))
        });

        let voice_root = paths.voice_root.clone();
        let voice_factory: VoiceEngineFactory = Arc::new(move || match voice::check_install_state(
            &voice_root,
        ) {
            InstallState::Ready { python_path, .. } => {
                let proc =
                    ProcessVoiceEngine::spawn(&python_path, &voice_root, WorkerTimeouts::default())?;
                Ok(Box::new(proc))
            }
            InstallState::NotInstalled { reason } | InstallState::Incomplete { reason } => {
                Err(VoiceError::NotInstalled(format!(
                    "{VOICE_NOT_INSTALLED_MARKER} : {reason} \
                     Utilisez le bouton « Installer le moteur de voix » (dans les réglages Studio ou ci-dessous) \
                     puis relancez la tâche. Votre script est conservé."
                )))
            }
        });

        Self::new(paths, runtime_config, text_factory, voice_factory)
    }

    #[cfg(test)]
    pub fn with_writer_config(mut self, config: WriterConfig) -> Self {
        self.writer_config = config;
        self
    }

    fn current_runtime_config(&self) -> StudioRuntimeConfig {
        self.runtime_config
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| StudioRuntimeConfig {
                output_root: default_studio_output_root(),
                voice_volume: 1.0,
                sfx_volume: 1.0,
                music_volume: 1.0,
            })
    }

    fn resolve_target_episodes(
        &self,
        store: &StudioStore,
        job: &Job,
    ) -> Result<Vec<StudioEpisode>, JobAbort> {
        let all = store
            .list_episodes_for_project(job.project_id)
            .map_err(|e| JobAbort::Failed(format!("Impossible de lister les épisodes : {e}")))?;

        if let Some(target_id) = job.episode_id {
            let found = all.into_iter().find(|e| e.id == target_id).ok_or_else(|| {
                JobAbort::Failed("Épisode Studio introuvable dans ce projet.".to_string())
            })?;
            Ok(vec![found])
        } else {
            if all.is_empty() {
                return Err(JobAbort::Failed(
                    "Ce projet ne contient aucun épisode à produire.".to_string(),
                ));
            }
            Ok(all)
        }
    }

    fn ensure_prepared_sources(
        &self,
        project: &Project,
        sources: &[Source],
        ctx: &JobContext<'_>,
        progress: &mut ThrottledProgress<'_>,
        voice_session: &mut VoiceSession<'_>,
    ) -> Result<(PreparedSources, String), JobAbort> {
        ctx.check_stop()?;
        let store = ctx.store();
        let sources_fp = compute_sources_fingerprint(&project.settings, sources, &self.writer_config);

        let existing = load_or_default_project_state(store, project.id)?;
        if existing.sources_fingerprint == sources_fp {
            if let Some(raw) = existing.prepared_sources_json.as_deref() {
                if let Ok(parsed) = serde_json::from_str::<PreparedSources>(raw) {
                    if !parsed.items.is_empty() {
                        return Ok((parsed, sources_fp));
                    }
                }
            }
        }

        if sources.iter().all(|s| s.content.trim().is_empty()) {
            return Err(JobAbort::Failed(
                "Ajoutez au moins une source non vide avant de lancer la rédaction.".to_string(),
            ));
        }

        // Ne jamais laisser le worker GPU tourner pendant un appel agy.
        voice_session.shutdown();

        progress.report("Analyse et préparation des sources", 0, 1);
        let text_engine = (self.text_factory)().map_err(|e| map_engine_error(e, ctx))?;
        let cancel_fn = || ctx.is_stopping();
        let prepared = writer::prepare_sources(
            text_engine.as_ref(),
            &project.settings,
            sources,
            &self.writer_config,
            &cancel_fn,
        )
        .map_err(|e| map_writer_error(e, ctx))?;
        drop(text_engine);

        let prepared_json = serde_json::to_string(&prepared).map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible de sérialiser les sources condensées : {e}"
            ))
        })?;

        let mut updated = existing;
        if updated.sources_fingerprint != sources_fp {
            // Invalide aussi le plan si les sources ont changé.
            updated.plan_fingerprint.clear();
            updated.series_plan_json = None;
        }
        updated.sources_fingerprint = sources_fp.clone();
        updated.prepared_sources_json = Some(prepared_json);
        updated.updated_at = Utc::now().timestamp_millis();
        store.upsert_project_state(&updated).map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible d'enregistrer les sources condensées : {e}"
            ))
        })?;

        progress.report("Sources prêtes", 1, 1);
        Ok((prepared, sources_fp))
    }

    fn ensure_plan_and_sources(
        &self,
        project: &Project,
        sources: &[Source],
        update_existing_titles: bool,
        ctx: &JobContext<'_>,
        progress: &mut ThrottledProgress<'_>,
        voice_session: &mut VoiceSession<'_>,
    ) -> Result<(PreparedSources, SeriesPlan), JobAbort> {
        let (prepared, sources_fp) =
            self.ensure_prepared_sources(project, sources, ctx, progress, voice_session)?;
        ctx.check_stop()?;

        let store = ctx.store();
        let plan_fp = compute_plan_fingerprint(&sources_fp, &project.settings, &self.writer_config);
        let existing = load_or_default_project_state(store, project.id)?;

        if existing.plan_fingerprint == plan_fp {
            if let Some(raw) = existing.series_plan_json.as_deref() {
                if let Ok(plan) = serde_json::from_str::<SeriesPlan>(raw) {
                    if plan.episodes.len() == project.settings.episode_count as usize {
                        return Ok((prepared, plan));
                    }
                }
            }
        }

        voice_session.shutdown();

        let step_label = if project.settings.is_series() {
            "Création du plan de la série"
        } else {
            "Création du plan de l'épisode"
        };
        progress.report(step_label, 0, 1);

        let text_engine = (self.text_factory)().map_err(|e| map_engine_error(e, ctx))?;
        let cancel_fn = || ctx.is_stopping();
        let plan = writer::plan_series_with_prepared(
            text_engine.as_ref(),
            &project.settings,
            &prepared,
            &self.writer_config,
            &cancel_fn,
        )
        .map_err(|e| map_writer_error(e, ctx))?;
        drop(text_engine);

        let plan_json = serde_json::to_string(&plan).map_err(|e| {
            JobAbort::Failed(format!("Impossible de sérialiser le plan de la série : {e}"))
        })?;

        let mut updated = existing;
        updated.sources_fingerprint = sources_fp;
        updated.plan_fingerprint = plan_fp;
        updated.series_plan_json = Some(plan_json);
        updated.updated_at = Utc::now().timestamp_millis();
        store.upsert_project_state(&updated).map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible d'enregistrer le plan de la série : {e}"
            ))
        })?;

        // Met à jour les titres des épisodes du projet depuis le plan.
        sync_episode_titles_from_plan(store, project.id, &plan, update_existing_titles)?;

        progress.report("Plan prêt", 1, 1);
        Ok((prepared, plan))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_script_for_episode(
        &self,
        project: &Project,
        sources: &[Source],
        prepared_sources: &PreparedSources,
        series_plan: &SeriesPlan,
        ep_id: i64,
        checkpoint: &mut PipelineCheckpoint,
        ctx: &JobContext<'_>,
        progress: &mut ThrottledProgress<'_>,
        voice_session: &mut VoiceSession<'_>,
    ) -> Result<EpisodeScript, JobAbort> {
        ctx.check_stop()?;
        voice_session.shutdown();

        let store = ctx.store();
        let mut ep = store
            .get_episode(ep_id)
            .map_err(|e| JobAbort::Failed(format!("Impossible de lire l'épisode : {e}")))?
            .ok_or_else(|| JobAbort::Failed("Épisode Studio introuvable.".to_string()))?;

        let ep_number = ep.episode_number.max(1) as u32;
        let ep_plan = series_plan
            .episodes
            .iter()
            .find(|p| p.episode_number == ep_number)
            .ok_or_else(|| {
                JobAbort::Failed(format!(
                    "L'épisode n°{ep_number} est absent du plan du projet."
                ))
            })?;

        let total_chapters = ep_plan.chapters.len().max(1) as u32;
        let prev_status = ep.status;

        // Calcule le résumé cumulatif des épisodes précédents pour la continuité de série.
        let prev_summary = build_previous_episodes_summary(store, project.id, ep.episode_number, series_plan)?;

        // Reprend le checkpoint de chapitres si compatible avec cet épisode et ce plan.
        let initial_wcp = match checkpoint.writer_checkpoint.take() {
            Some(mut existing)
                if checkpoint.current_episode_id == Some(ep.id)
                    && existing.episode_number == ep_number
                    && existing.total_chapters == ep_plan.chapters.len()
                    && existing.completed_chapters.len() <= ep_plan.chapters.len() =>
            {
                existing.prepared_sources = Some(prepared_sources.clone());
                existing
            }
            _ => WriterCheckpoint {
                episode_number: ep_number,
                total_chapters: ep_plan.chapters.len(),
                completed_chapters: Vec::new(),
                cumulative_summary: prev_summary.clone(),
                recent_lines: Vec::new(),
                active_ambiences: Vec::new(),
                active_music: Vec::new(),
                prepared_sources: Some(prepared_sources.clone()),
            },
        };

        let already_done = initial_wcp.completed_chapters.len() as u32;
        checkpoint.current_episode_id = Some(ep.id);
        checkpoint.stage = Some("script".to_string());

        ep.status = StudioEpisodeStatus::Scripting;
        ep.updated_at = Utc::now().timestamp_millis();
        store.update_episode(&ep).map_err(|e| {
            JobAbort::Failed(format!("Impossible de mettre à jour le statut d'épisode : {e}"))
        })?;

        let ep_prefix = episode_progress_prefix(&project.settings, ep.episode_number);
        progress.report(
            format!(
                "{ep_prefix}Écriture du script — chapitre {}/{}",
                (already_done + 1).min(total_chapters),
                total_chapters
            ),
            already_done,
            total_chapters,
        );

        let (catalogue, _) = SoundCatalogue::with_user_dir(&self.paths.user_sounds_dir);
        let sounds = catalogue.list();

        let text_engine = match (self.text_factory)() {
            Ok(eng) => eng,
            Err(err) => {
                let abort = map_engine_error(err, ctx);
                set_episode_status_on_abort(store, &mut ep, prev_status, &abort);
                return Err(abort);
            }
        };

        let cancel_fn = || ctx.is_stopping();
        let write_result = writer::write_episode(
            text_engine.as_ref(),
            &project.settings,
            sources,
            series_plan,
            ep_number,
            &sounds,
            &prev_summary,
            Some(initial_wcp),
            &self.writer_config,
            &cancel_fn,
            |wcp| {
                // Conserve un checkpoint compact (prepared_sources est déjà dans studio_project_state).
                let mut compact = wcp.clone();
                compact.prepared_sources = None;
                checkpoint.current_episode_id = Some(ep.id);
                checkpoint.stage = Some("script".to_string());
                checkpoint.writer_checkpoint = Some(compact);
                if let Ok(json) = serde_json::to_string(checkpoint) {
                    let _ = ctx.save_checkpoint(&json);
                }
                let done = wcp.completed_chapters.len() as u32;
                let step = if done < total_chapters {
                    format!(
                        "{ep_prefix}Écriture du script — chapitre {}/{}",
                        done + 1,
                        total_chapters
                    )
                } else {
                    format!("{ep_prefix}Écriture du script terminée")
                };
                progress.report(step, done, total_chapters);
            },
        );
        drop(text_engine);

        match write_result {
            Ok(script) => {
                let script_json = serde_json::to_string_pretty(&script).map_err(|e| {
                    let abort = JobAbort::Failed(format!(
                        "Impossible de sérialiser le script généré : {e}"
                    ));
                    set_episode_status_on_abort(store, &mut ep, prev_status, &abort);
                    abort
                })?;

                ep.script_json = Some(script_json);
                if !script.title.trim().is_empty() {
                    ep.title = script.title.trim().to_string();
                } else if !ep_plan.title.trim().is_empty() {
                    ep.title = ep_plan.title.trim().to_string();
                }
                ep.status = StudioEpisodeStatus::ScriptReady;
                ep.updated_at = Utc::now().timestamp_millis();
                store.update_episode(&ep).map_err(|e| {
                    JobAbort::Failed(format!(
                        "Impossible d'enregistrer le script en base : {e}"
                    ))
                })?;

                checkpoint.writer_checkpoint = None;
                checkpoint.stage = None;
                if let Ok(json) = serde_json::to_string(checkpoint) {
                    let _ = ctx.save_checkpoint(&json);
                }
                Ok(script)
            }
            Err(err) => {
                let abort = map_writer_error(err, ctx);
                set_episode_status_on_abort(store, &mut ep, prev_status, &abort);
                Err(abort)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_audio_for_episode(
        &self,
        project: &Project,
        ep_id: i64,
        checkpoint: &mut PipelineCheckpoint,
        ctx: &JobContext<'_>,
        progress: &mut ThrottledProgress<'_>,
        voice_session: &mut VoiceSession<'_>,
    ) -> Result<(), JobAbort> {
        ctx.check_stop()?;
        let store = ctx.store();

        let mut ep = store
            .get_episode(ep_id)
            .map_err(|e| JobAbort::Failed(format!("Impossible de lire l'épisode : {e}")))?
            .ok_or_else(|| JobAbort::Failed("Épisode Studio introuvable.".to_string()))?;

        let raw_script = ep
            .script_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                JobAbort::Failed(
                    "Aucun script n'est enregistré pour cet épisode. Écrivez d'abord le script."
                        .to_string(),
                )
            })?;

        let script: EpisodeScript = serde_json::from_str(raw_script).map_err(|e| {
            JobAbort::Failed(format!("Le script enregistré de cet épisode est invalide : {e}"))
        })?;

        let prev_status = ep.status;
        let base_seed = episode_base_seed(project.id, ep.id);

        // Mode régénération d'une seule réplique : nouvelle graine conservée durablement par clé stable.
        if checkpoint.mode.as_deref() == Some("regenerate_line") && !checkpoint.regen_seed_applied {
            let ch_idx = checkpoint.chapter_index.ok_or_else(|| {
                JobAbort::Failed("Point de reprise de régénération incomplet (chapitre manquant).".to_string())
            })?;
            let cue_idx = checkpoint.cue_index.ok_or_else(|| {
                JobAbort::Failed("Point de reprise de régénération incomplet (repère manquant).".to_string())
            })?;
            let line_index = find_logical_line_index(&script, ch_idx, cue_idx).ok_or_else(|| {
                JobAbort::Failed(
                    "La réplique à régénérer est introuvable dans le script actuel.".to_string(),
                )
            })?;
            let stable_keys = voice::script_line_stable_keys(&script);
            let stable_key = stable_keys.get(line_index).ok_or_else(|| {
                JobAbort::Failed(
                    "Impossible de calculer la clé stable de la réplique à régénérer.".to_string(),
                )
            })?;

            let mut all_overrides = load_line_seed_overrides(store, project.id)?;
            let ep_overrides = all_overrides.entry(ep.id).or_default();
            let current_seed = ep_overrides
                .get(stable_key)
                .copied()
                .unwrap_or_else(|| voice::stable_line_seed(base_seed, stable_key));
            let mut next_seed = current_seed.wrapping_add(1009) & 0x7FFF_FFFF;
            if next_seed == current_seed {
                next_seed = current_seed.wrapping_add(1) & 0x7FFF_FFFF;
            }
            ep_overrides.insert(stable_key.clone(), next_seed);
            save_line_seed_overrides(store, project.id, &all_overrides)?;

            checkpoint.regen_seed_applied = true;
            if let Ok(json) = serde_json::to_string(checkpoint) {
                let _ = ctx.save_checkpoint(&json);
            }
        }

        let line_seed_overrides = load_line_seed_overrides(store, project.id)?
            .remove(&ep.id)
            .unwrap_or_default();

        checkpoint.current_episode_id = Some(ep.id);
        checkpoint.stage = Some("audio".to_string());
        if let Ok(json) = serde_json::to_string(checkpoint) {
            let _ = ctx.save_checkpoint(&json);
        }

        ep.status = StudioEpisodeStatus::Synthesizing;
        ep.updated_at = Utc::now().timestamp_millis();
        store.update_episode(&ep).map_err(|e| {
            JobAbort::Failed(format!("Impossible de mettre à jour le statut d'épisode : {e}"))
        })?;

        let result = self.produce_episode_audio_inner(
            project,
            &mut ep,
            &script,
            base_seed,
            line_seed_overrides,
            ctx,
            progress,
            voice_session,
        );

        match result {
            Ok(()) => {
                checkpoint.stage = None;
                Ok(())
            }
            Err(abort) => {
                voice_session.shutdown();
                set_episode_status_on_abort(store, &mut ep, prev_status, &abort);
                Err(abort)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn produce_episode_audio_inner(
        &self,
        project: &Project,
        ep: &mut StudioEpisode,
        script: &EpisodeScript,
        base_seed: u64,
        line_seed_overrides: HashMap<String, u64>,
        ctx: &JobContext<'_>,
        progress: &mut ThrottledProgress<'_>,
        voice_session: &mut VoiceSession<'_>,
    ) -> Result<(), JobAbort> {
        let ep_prefix = episode_progress_prefix(&project.settings, ep.episode_number);
        let runtime = self.current_runtime_config();

        // 1. Démarre le moteur de voix (ou échoue clairement s'il n'est pas installé, sans perdre le script).
        progress.report(format!("{ep_prefix}Démarrage du moteur de voix"), 0, 1);
        let engine = voice_session
            .ensure()
            .map_err(|e| map_voice_error(e, ctx))?;

        // 2. Synthèse vocale (avec cache de voix de référence et cache des répliques).
        let synth_opts = EpisodeSynthOptions {
            quality: project.settings.voice_quality,
            language: project.settings.language.clone(),
            cache_dir: self.paths.voice_cache_dir.clone(),
            base_seed,
            line_seed_overrides,
            voice_design_model_path: None,
            base_model_path: None,
        };
        let synth = voice::synthesize_episode(
            engine,
            script,
            &project.settings.participants,
            &synth_opts,
            ctx.stop_flag(),
            &mut |sp| {
                progress.report(format!("{ep_prefix}{}", sp.step), sp.done, sp.total.max(1));
            },
        )
        .map_err(|e| map_voice_error(e, ctx))?;

        ctx.check_stop()?;

        // 3. Vérification raisonnable d'espace disque avant le mixage et l'écriture des fichiers.
        let project_folder =
            sanitize_windows_component(&project.title, MAX_PROJECT_DIR_CHARS, "Podcast");
        let project_dir = runtime.output_root.join(&project_folder);
        let est_duration_s = ((script.word_count() as f64 / 2.4).max(10.0)) as u64;
        let required_bytes = (est_duration_s.saturating_mul(600_000)).max(MIN_FREE_DISK_BYTES);
        check_free_disk_space(&project_dir, required_bytes)?;
        check_free_disk_space(&self.paths.voice_cache_dir, required_bytes)?;

        // 4. Mixage en flux vers un WAV temporaire nettoyé automatiquement quoi qu'il arrive.
        let tmp_dir = self.paths.voice_cache_dir.join("tmp");
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| JobAbort::Failed(format_io_write_error(&tmp_dir, &e)))?;
        let mix_wav_path = tmp_dir.join(format!(
            "mix_{}_{}_{}.wav",
            ctx.job_id(),
            ep.id,
            unique_nonce()
        ));
        let mix_wav_guard = TempFileGuard::new(mix_wav_path.clone());

        let (catalogue, _) = SoundCatalogue::with_user_dir(&self.paths.user_sounds_dir);
        let mix_settings = MixSettings {
            voice_gain: runtime.voice_volume,
            effects_gain: runtime.sfx_volume,
            music_gain: runtime.music_volume,
            sound_level: project.settings.sound_level,
            mode: project.settings.mode,
        };

        let mix_result = mix::mix_episode(
            script,
            &synth.line_paths,
            &catalogue,
            &mix_settings,
            &mix_wav_path,
            ctx.stop_flag(),
            &mut |mp| {
                progress.report(
                    format!("{ep_prefix}{}", mp.step),
                    mp.done,
                    mp.total.max(1),
                );
            },
        )
        .map_err(|e| map_mix_error(e, ctx))?;

        ctx.check_stop()?;

        // 5. Encodage MP3 vers un fichier temporaire dans le dossier de sortie final.
        fs::create_dir_all(&project_dir)
            .map_err(|e| JobAbort::Failed(format_io_write_error(&project_dir, &e)))?;

        let episode_title = choose_episode_title(ep, script);
        let owned_audio = ep
            .audio_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let output_plan = resolve_episode_output_paths(
            &project_dir,
            ep.episode_number,
            &episode_title,
            owned_audio.as_deref(),
        );

        let staging_mp3 = project_dir.join(format!(
            ".{}.studio-tmp.{}.{}.mp3",
            output_plan.stem,
            std::process::id(),
            unique_nonce()
        ));
        let mut staging_mp3_guard = TempFileGuard::new(staging_mp3.clone());

        progress.report(format!("{ep_prefix}Encodage MP3"), 0, 3);
        let engine = voice_session
            .ensure()
            .map_err(|e| map_voice_error(e, ctx))?;
        let encode_resp = engine
            .encode_mp3(
                &EncodeMp3Request {
                    input_wav: mix_wav_path.clone(),
                    output_mp3: staging_mp3.clone(),
                    bitrate_kbps: MP3_BITRATE_KBPS,
                },
                ctx.stop_flag(),
            )
            .map_err(|e| map_voice_error(e, ctx))?;

        // Le WAV temporaire de mixage n'est plus nécessaire : suppression immédiate.
        drop(mix_wav_guard);
        ctx.check_stop()?;

        // 6. Génération de la pochette stable et écriture des tags ID3v2 avec lofty.
        progress.report(
            format!("{ep_prefix}Écriture des métadonnées et fichiers compagnons"),
            1,
            3,
        );
        let cover_png = generate_project_cover_png(&project.title)?;
        let cached_cover_uri = save_cover_to_cache(&self.paths.covers_dir, &cover_png)?;
        let artist = format_participants_artist(&project.settings);
        let year = chrono::Local::now().year().max(1970) as u32;

        write_mp3_tags(
            &staging_mp3,
            &episode_title,
            project.title.trim(),
            &artist,
            ep.episode_number.max(1) as u32,
            year,
            &cover_png,
        )?;

        // 7. Mise en place atomique du MP3 (sans jamais écraser un fichier étranger).
        let final_plan = finalize_atomic_mp3_move(
            &staging_mp3,
            &project_dir,
            ep.episode_number,
            &episode_title,
            output_plan,
        )?;
        staging_mp3_guard.disarm();

        // 8. Écriture atomique des fichiers compagnons (.txt et .chapitres.json).
        let transcript_text =
            writer::export_transcript_text(script, &project.settings.participants);
        atomic_write_bytes_to_path(&final_plan.txt_path, transcript_text.as_bytes())
            .map_err(|e| JobAbort::Failed(format_io_write_error(&final_plan.txt_path, &e)))?;

        let duration_ms = probe_mp3_duration_and_bitrate(&final_plan.mp3_path)
            .map(|(d, _)| d)
            .filter(|&d| d > 0)
            .unwrap_or_else(|| {
                let s = if encode_resp.duration_s > 0.0 {
                    encode_resp.duration_s
                } else {
                    mix_result.duration_s
                };
                (s * 1000.0).round().max(0.0) as i64
            });

        let chapters_file = EpisodeChaptersFile {
            version: 1,
            episode_title: episode_title.clone(),
            duration_ms,
            chapters: mix_result
                .chapter_markers
                .iter()
                .map(|m| ChapterTimestamp {
                    index: m.chapter_index,
                    title: m.title.clone(),
                    start_s: m.start_s,
                    start_ms: (m.start_s * 1000.0).round().max(0.0) as i64,
                })
                .collect(),
        };
        let chapters_json = serde_json::to_string_pretty(&chapters_file).map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible de sérialiser les chapitres JSON : {e}"
            ))
        })?;
        atomic_write_bytes_to_path(&final_plan.chapters_path, chapters_json.as_bytes())
            .map_err(|e| JobAbort::Failed(format_io_write_error(&final_plan.chapters_path, &e)))?;

        // 9. Ajout / mise à jour dans la bibliothèque PodVault (compatible scanner.rs sans doublon).
        progress.report(format!("{ep_prefix}Ajout à la bibliothèque"), 2, 3);
        let lib_ep_id = register_in_library(
            &self.paths.db_path,
            project,
            ep,
            &episode_title,
            &artist,
            year,
            &final_plan.mp3_path,
            &cached_cover_uri,
            duration_ms,
        )?;

        // 10. Mise à jour finale de l'épisode Studio.
        if let Some(old) = owned_audio.filter(|old| !paths_equivalent(old, &final_plan.mp3_path)) {
            remove_replaced_studio_files(&old);
        }
        ep.title = episode_title;
        ep.audio_path = Some(final_plan.mp3_path.to_string_lossy().to_string());
        ep.library_episode_id = Some(lib_ep_id);
        ep.status = StudioEpisodeStatus::Ready;
        ep.updated_at = Utc::now().timestamp_millis();
        ctx.store().update_episode(ep).map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible de mettre à jour l'épisode Studio : {e}"
            ))
        })?;

        progress.report(format!("{ep_prefix}Production audio terminée"), 3, 3);
        Ok(())
    }
}

impl JobExecutor for StudioPipeline {
    fn execute(&self, job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort> {
        let store = ctx.store();
        let project = store
            .get_project(job.project_id)
            .map_err(|e| JobAbort::Failed(format!("Impossible de lire le projet Studio : {e}")))?
            .ok_or_else(|| JobAbort::Failed("Projet Studio introuvable.".to_string()))?;

        let sources = store
            .list_sources_for_project(project.id)
            .map_err(|e| JobAbort::Failed(format!("Impossible de lire les sources du projet : {e}")))?;

        let mut checkpoint: PipelineCheckpoint = job
            .checkpoint_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();

        let mut progress = ThrottledProgress::new(ctx, PROGRESS_MIN_INTERVAL);
        // Garde RAII : le processus de voix est garanti arrêté sur toute sortie (fin, pause, annulation, erreur).
        let mut voice_session = VoiceSession::new(&self.voice_factory);

        let result = (|| -> Result<(), JobAbort> {
            match job.kind {
                JobKind::AnalyzeSources => {
                    let _ = self.ensure_prepared_sources(
                        &project,
                        &sources,
                        ctx,
                        &mut progress,
                        &mut voice_session,
                    )?;
                    Ok(())
                }
                JobKind::GenerateOutline => {
                    let _ = self.ensure_plan_and_sources(
                        &project,
                        &sources,
                        true,
                        ctx,
                        &mut progress,
                        &mut voice_session,
                    )?;
                    Ok(())
                }
                JobKind::GenerateScript => {
                    let targets = self.resolve_target_episodes(store, job)?;
                    let (prepared, plan) = self.ensure_plan_and_sources(
                        &project,
                        &sources,
                        true,
                        ctx,
                        &mut progress,
                        &mut voice_session,
                    )?;

                    for ep in targets {
                        if checkpoint.completed_episode_ids.contains(&ep.id) {
                            continue;
                        }
                        self.run_script_for_episode(
                            &project,
                            &sources,
                            &prepared,
                            &plan,
                            ep.id,
                            &mut checkpoint,
                            ctx,
                            &mut progress,
                            &mut voice_session,
                        )?;
                        checkpoint.completed_episode_ids.push(ep.id);
                        checkpoint.current_episode_id = None;
                        if let Ok(json) = serde_json::to_string(&checkpoint) {
                            let _ = ctx.save_checkpoint(&json);
                        }
                    }
                    Ok(())
                }
                JobKind::SynthesizeAudio | JobKind::MixAudio => {
                    let targets = self.resolve_target_episodes(store, job)?;
                    for ep in targets {
                        if checkpoint.completed_episode_ids.contains(&ep.id) {
                            continue;
                        }
                        self.run_audio_for_episode(
                            &project,
                            ep.id,
                            &mut checkpoint,
                            ctx,
                            &mut progress,
                            &mut voice_session,
                        )?;
                        checkpoint.completed_episode_ids.push(ep.id);
                        checkpoint.current_episode_id = None;
                        if let Ok(json) = serde_json::to_string(&checkpoint) {
                            let _ = ctx.save_checkpoint(&json);
                        }
                    }
                    Ok(())
                }
                JobKind::FullPipeline => {
                    let targets = self.resolve_target_episodes(store, job)?;
                    let mut cached_plan: Option<(PreparedSources, SeriesPlan)> = None;

                    for ep in targets {
                        if checkpoint.completed_episode_ids.contains(&ep.id) {
                            continue;
                        }
                        // Relit l'épisode pour voir s'il dispose déjà d'un script (éventuellement modifié à la main).
                        let fresh_ep = store
                            .get_episode(ep.id)
                            .map_err(|e| {
                                JobAbort::Failed(format!("Impossible de lire l'épisode : {e}"))
                            })?
                            .ok_or_else(|| {
                                JobAbort::Failed("Épisode Studio introuvable.".to_string())
                            })?;

                        let has_existing_script = fresh_ep
                            .script_json
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty());

                        // Ne jamais réécrire un script existant dans FullPipeline.
                        if !has_existing_script {
                            if cached_plan.is_none() {
                                let pair = self.ensure_plan_and_sources(
                                    &project,
                                    &sources,
                                    false,
                                    ctx,
                                    &mut progress,
                                    &mut voice_session,
                                )?;
                                cached_plan = Some(pair);
                            }
                            let (prepared, plan) = cached_plan.as_ref().expect("plan initialisé");
                            self.run_script_for_episode(
                                &project,
                                &sources,
                                prepared,
                                plan,
                                fresh_ep.id,
                                &mut checkpoint,
                                ctx,
                                &mut progress,
                                &mut voice_session,
                            )?;
                        }

                        self.run_audio_for_episode(
                            &project,
                            fresh_ep.id,
                            &mut checkpoint,
                            ctx,
                            &mut progress,
                            &mut voice_session,
                        )?;

                        checkpoint.completed_episode_ids.push(fresh_ep.id);
                        checkpoint.current_episode_id = None;
                        if let Ok(json) = serde_json::to_string(&checkpoint) {
                            let _ = ctx.save_checkpoint(&json);
                        }
                    }
                    Ok(())
                }
            }
        })();

        voice_session.shutdown();
        if result.is_ok() {
            let _ = ctx.clear_checkpoint();
        }
        progress.flush();
        result
    }
}

// ============================================================================
// Gardes RAII et progression bornée (<= 4 écritures SQLite / seconde)
// ============================================================================

struct VoiceSession<'a> {
    factory: &'a VoiceEngineFactory,
    engine: Option<Box<dyn VoiceEngine>>,
}

impl<'a> VoiceSession<'a> {
    fn new(factory: &'a VoiceEngineFactory) -> Self {
        Self {
            factory,
            engine: None,
        }
    }

    fn ensure(&mut self) -> Result<&mut dyn VoiceEngine, VoiceError> {
        if self.engine.is_none() {
            self.engine = Some((self.factory)()?);
        }
        Ok(self.engine.as_mut().expect("moteur initialisé").as_mut())
    }

    fn shutdown(&mut self) {
        if let Some(mut engine) = self.engine.take() {
            let _ = engine.shutdown();
        }
    }
}

impl Drop for VoiceSession<'_> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct ThrottledProgress<'a> {
    ctx: &'a JobContext<'a>,
    min_interval: Duration,
    last_write: Option<Instant>,
    pending: Option<(String, u32, u32)>,
}

impl<'a> ThrottledProgress<'a> {
    fn new(ctx: &'a JobContext<'a>, min_interval: Duration) -> Self {
        Self {
            ctx,
            min_interval,
            last_write: None,
            pending: None,
        }
    }

    fn report(&mut self, step: impl Into<String>, done: u32, total: u32) {
        let step = step.into();
        let now = Instant::now();
        let can_write = self
            .last_write
            .map(|last| now.duration_since(last) >= self.min_interval)
            .unwrap_or(true);
        if can_write {
            let _ = self.ctx.report_progress(&step, done, total);
            self.last_write = Some(now);
            self.pending = None;
        } else {
            self.pending = Some((step, done, total));
        }
    }

    fn flush(&mut self) {
        if let Some((step, done, total)) = self.pending.take() {
            let _ = self.ctx.report_progress(&step, done, total);
            self.last_write = Some(Instant::now());
        }
    }
}

// ============================================================================
// Empreintes, état projet, continuité et correspondance d'erreurs
// ============================================================================

pub fn compute_sources_fingerprint(
    settings: &ProjectSettings,
    sources: &[Source],
    config: &WriterConfig,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"sources_fp_v1\0");
    hasher.update(settings.language.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(config.max_source_chars.to_le_bytes());
    hasher.update(config.source_chunk_chars.to_le_bytes());
    for src in sources {
        hasher.update(src.kind.as_str().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(src.title.trim().as_bytes());
        hasher.update(b"\x1f");
        if src.kind == SourceKind::Web {
            hasher.update(src.origin.trim().as_bytes());
        }
        hasher.update(b"\x1f");
        hasher.update(src.content.trim().as_bytes());
        hasher.update(b"\x1e");
    }
    hex_digest(hasher.finalize())
}

pub fn compute_plan_fingerprint(
    sources_fp: &str,
    settings: &ProjectSettings,
    config: &WriterConfig,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"plan_fp_v1\0");
    hasher.update(sources_fp.as_bytes());
    hasher.update(b"\0");
    hasher.update(settings.mode.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(settings.target_minutes.to_le_bytes());
    hasher.update(settings.episode_count.to_le_bytes());
    hasher.update(config.words_per_minute.to_le_bytes());
    hasher.update(settings.tone.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(settings.audience.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(settings.language.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(settings.extra_instructions.trim().as_bytes());
    hasher.update(b"\0");
    for p in &settings.participants {
        hasher.update(p.id.trim().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(p.name.trim().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(p.role.trim().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(p.personality.trim().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(p.voice_description.trim().as_bytes());
        hasher.update(b"\x1e");
    }
    hex_digest(hasher.finalize())
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(bytes.as_ref().len() * 2);
    for &b in bytes.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn load_or_default_project_state(
    store: &StudioStore,
    project_id: i64,
) -> Result<ProjectStateRow, JobAbort> {
    store
        .get_project_state(project_id)
        .map_err(|e| JobAbort::Failed(format!("Impossible de lire l'état du projet : {e}")))
        .map(|opt| {
            opt.unwrap_or(ProjectStateRow {
                project_id,
                sources_fingerprint: String::new(),
                plan_fingerprint: String::new(),
                prepared_sources_json: None,
                series_plan_json: None,
                line_seed_overrides_json: "{}".to_string(),
                updated_at: Utc::now().timestamp_millis(),
            })
        })
}

fn load_line_seed_overrides(
    store: &StudioStore,
    project_id: i64,
) -> Result<HashMap<i64, HashMap<String, u64>>, JobAbort> {
    let row = load_or_default_project_state(store, project_id)?;
    if row.line_seed_overrides_json.trim().is_empty() {
        return Ok(HashMap::new());
    }
    Ok(serde_json::from_str(&row.line_seed_overrides_json).unwrap_or_default())
}

fn save_line_seed_overrides(
    store: &StudioStore,
    project_id: i64,
    overrides: &HashMap<i64, HashMap<String, u64>>,
) -> Result<(), JobAbort> {
    let mut row = load_or_default_project_state(store, project_id)?;
    row.line_seed_overrides_json = serde_json::to_string(overrides).map_err(|e| {
        JobAbort::Failed(format!(
            "Impossible d'enregistrer les graines de répliques : {e}"
        ))
    })?;
    row.updated_at = Utc::now().timestamp_millis();
    store.upsert_project_state(&row).map_err(|e| {
        JobAbort::Failed(format!(
            "Impossible de sauvegarder les graines de répliques : {e}"
        ))
    })
}

fn sync_episode_titles_from_plan(
    store: &StudioStore,
    project_id: i64,
    plan: &SeriesPlan,
    update_existing_scripts: bool,
) -> Result<(), JobAbort> {
    let episodes = store
        .list_episodes_for_project(project_id)
        .map_err(|e| JobAbort::Failed(format!("Impossible de lire les épisodes : {e}")))?;
    let now = Utc::now().timestamp_millis();
    for mut ep in episodes {
        let has_script = ep
            .script_json
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if !update_existing_scripts && has_script {
            continue;
        }
        if let Some(ep_plan) = plan
            .episodes
            .iter()
            .find(|p| p.episode_number == ep.episode_number.max(1) as u32)
        {
            let title = ep_plan.title.trim();
            if !title.is_empty() && ep.title != title {
                ep.title = title.to_string();
                ep.updated_at = now;
                let _ = store.update_episode(&ep);
            }
        }
    }
    Ok(())
}

fn build_previous_episodes_summary(
    store: &StudioStore,
    project_id: i64,
    current_episode_number: i32,
    series_plan: &SeriesPlan,
) -> Result<String, JobAbort> {
    let episodes = store
        .list_episodes_for_project(project_id)
        .map_err(|e| JobAbort::Failed(format!("Impossible de lire les épisodes précédents : {e}")))?;
    let mut summary = String::new();
    for prev in episodes {
        if prev.episode_number >= current_episode_number {
            continue;
        }
        let Some(raw_script) = prev.script_json.as_deref() else {
            continue;
        };
        let Ok(prev_script) = serde_json::from_str::<EpisodeScript>(raw_script) else {
            continue;
        };
        let fallback_plan = EpisodePlan {
            episode_number: prev.episode_number.max(1) as u32,
            title: prev.title.clone(),
            summary: prev_script.summary.clone(),
            chapters: Vec::new(),
        };
        let ep_plan = series_plan
            .episodes
            .iter()
            .find(|p| p.episode_number == prev.episode_number.max(1) as u32)
            .unwrap_or(&fallback_plan);
        summary = writer::append_episode_summary(&summary, ep_plan, &prev_script);
    }
    Ok(summary)
}

fn find_logical_line_index(
    script: &EpisodeScript,
    target_chapter: usize,
    target_cue: usize,
) -> Option<usize> {
    let mut line_idx = 0usize;
    for (ch_idx, chapter) in script.chapters.iter().enumerate() {
        for (c_idx, cue) in chapter.cues.iter().enumerate() {
            if matches!(cue, Cue::Line { .. }) {
                if ch_idx == target_chapter && c_idx == target_cue {
                    return Some(line_idx);
                }
                line_idx += 1;
            }
        }
    }
    None
}

fn episode_base_seed(project_id: i64, episode_id: i64) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"podvault-studio-ep-seed:");
    hasher.update(project_id.to_le_bytes());
    hasher.update(episode_id.to_le_bytes());
    let digest = hasher.finalize();
    let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as u64;
    (raw & 0x7FFF_FFFF).max(1)
}

fn episode_progress_prefix(settings: &ProjectSettings, episode_number: i32) -> String {
    if settings.is_series() {
        format!("Épisode {episode_number} — ")
    } else {
        String::new()
    }
}

fn set_episode_status_on_abort(
    store: &StudioStore,
    ep: &mut StudioEpisode,
    prev_status: StudioEpisodeStatus,
    abort: &JobAbort,
) {
    ep.status = match abort {
        JobAbort::Failed(_) => StudioEpisodeStatus::Failed,
        JobAbort::Paused | JobAbort::Cancelled => stable_episode_status(ep, prev_status),
    };
    ep.updated_at = Utc::now().timestamp_millis();
    let _ = store.update_episode(ep);
}

fn stable_episode_status(
    ep: &StudioEpisode,
    prev_status: StudioEpisodeStatus,
) -> StudioEpisodeStatus {
    let has_script = ep
        .script_json
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_audio_file = ep
        .audio_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty() && Path::new(p).is_file());

    if has_script && has_audio_file && prev_status == StudioEpisodeStatus::Ready {
        StudioEpisodeStatus::Ready
    } else if has_script {
        StudioEpisodeStatus::ScriptReady
    } else {
        StudioEpisodeStatus::Draft
    }
}

fn map_stop_or_failed(ctx: &JobContext<'_>, fallback_msg: String) -> JobAbort {
    match ctx.stop_request() {
        Some(StopRequest::Pause) => JobAbort::Paused,
        Some(StopRequest::Cancel) => JobAbort::Cancelled,
        None => JobAbort::Failed(fallback_msg),
    }
}

fn map_engine_error(err: EngineError, ctx: &JobContext<'_>) -> JobAbort {
    if matches!(err, EngineError::Cancelled) {
        return map_stop_or_failed(ctx, err.to_string());
    }
    if let Some(req) = ctx.stop_request() {
        return match req {
            StopRequest::Pause => JobAbort::Paused,
            StopRequest::Cancel => JobAbort::Cancelled,
        };
    }
    let msg = match err {
        EngineError::NotFound => {
            "La CLI Antigravity (agy) est introuvable sur cet ordinateur. \
             Installez Antigravity (agy), vérifiez qu'elle est accessible dans le PATH \
             (ou %LOCALAPPDATA%\\agy\\bin\\agy.exe), puis relancez la tâche."
                .to_string()
        }
        EngineError::NotAuthenticated => {
            "Votre session Antigravity (agy) n'est pas connectée. \
             Ouvrez un terminal, lancez « agy login » pour vous connecter, puis cliquez sur « Relancer »."
                .to_string()
        }
        EngineError::QuotaExceeded => {
            "Le quota Antigravity est temporairement atteint. \
             Patientez ou vérifiez votre forfait avec « agy usage », puis cliquez sur « Relancer » \
             pour reprendre sans refaire les chapitres déjà écrits."
                .to_string()
        }
        other => other.to_string(),
    };
    JobAbort::Failed(msg)
}

fn map_writer_error(err: WriterError, ctx: &JobContext<'_>) -> JobAbort {
    match err {
        WriterError::Engine(engine_err) => map_engine_error(engine_err, ctx),
        other => {
            if let Some(req) = ctx.stop_request() {
                return match req {
                    StopRequest::Pause => JobAbort::Paused,
                    StopRequest::Cancel => JobAbort::Cancelled,
                };
            }
            JobAbort::Failed(other.to_string())
        }
    }
}

fn map_voice_error(err: VoiceError, ctx: &JobContext<'_>) -> JobAbort {
    if matches!(err, VoiceError::Cancelled) {
        return map_stop_or_failed(ctx, err.to_string());
    }
    if let Some(req) = ctx.stop_request() {
        return match req {
            StopRequest::Pause => JobAbort::Paused,
            StopRequest::Cancel => JobAbort::Cancelled,
        };
    }
    JobAbort::Failed(err.to_string())
}

fn map_mix_error(err: MixError, ctx: &JobContext<'_>) -> JobAbort {
    if matches!(err, MixError::Cancelled) {
        return map_stop_or_failed(ctx, err.to_string());
    }
    if let Some(req) = ctx.stop_request() {
        return match req {
            StopRequest::Pause => JobAbort::Paused,
            StopRequest::Cancel => JobAbort::Cancelled,
        };
    }
    JobAbort::Failed(err.to_string())
}

// ============================================================================
// Noms de fichiers Windows, protection contre écrasement, écriture atomique
// ============================================================================

/// Assainit un nom de fichier ou de dossier pour Windows :
/// retire les caractères interdits et de contrôle, supprime les espaces/points finaux,
/// protège les noms réservés (CON, PRN, AUX, NUL, COM1..9, LPT1..9) et borne la longueur.
pub fn sanitize_windows_component(raw: &str, max_chars: usize, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut last_space = true;

    for ch in raw.chars() {
        let forbidden = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ch.is_control();
        if forbidden || ch.is_whitespace() {
            if !last_space {
                cleaned.push(' ');
                last_space = true;
            }
        } else {
            cleaned.push(ch);
            last_space = false;
        }
    }

    let mut s = trim_windows_trailing(&cleaned);
    if s.chars().count() > max_chars {
        s = s.chars().take(max_chars).collect();
        s = trim_windows_trailing(&s);
    }

    if s.is_empty() {
        s = fallback.to_string();
    }

    if is_windows_reserved_name(&s) {
        s = format!("_{s}");
        if s.chars().count() > max_chars {
            s = s.chars().take(max_chars).collect();
            s = trim_windows_trailing(&s);
        }
    }

    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

fn trim_windows_trailing(s: &str) -> String {
    s.trim_start()
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string()
}

fn is_windows_reserved_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn episode_base_stem(episode_number: i32, title: &str) -> String {
    let n = episode_number.max(1);
    let safe_title = sanitize_windows_component(title, MAX_EPISODE_TITLE_CHARS, "Episode");
    format!("{n:02} - {safe_title}")
}

#[derive(Debug, Clone)]
pub struct EpisodeOutputPlan {
    pub stem: String,
    pub mp3_path: PathBuf,
    pub txt_path: PathBuf,
    pub chapters_path: PathBuf,
    pub owned_by_episode: bool,
}

/// Choisit les chemins de sortie de l'épisode sans jamais écraser un fichier étranger.
/// Si l'épisode possède déjà un fichier créé par Studio, le réutilise pour un remplacement atomique.
pub fn resolve_episode_output_paths(
    project_dir: &Path,
    episode_number: i32,
    episode_title: &str,
    owned_audio_path: Option<&Path>,
) -> EpisodeOutputPlan {
    let base = episode_base_stem(episode_number, episode_title);

    for suffix in 1u32..=10_000 {
        let stem = if suffix == 1 {
            base.clone()
        } else {
            format!("{base} ({suffix})")
        };
        let mp3_path = project_dir.join(format!("{stem}.mp3"));
        let txt_path = project_dir.join(format!("{stem}.txt"));
        let chapters_path = project_dir.join(format!("{stem}.chapitres.json"));

        if let Some(owned) = owned_audio_path {
            if paths_equivalent(owned, &mp3_path) {
                return EpisodeOutputPlan {
                    stem,
                    mp3_path,
                    txt_path,
                    chapters_path,
                    owned_by_episode: true,
                };
            }
        }

        if !mp3_path.exists() && !txt_path.exists() && !chapters_path.exists() {
            return EpisodeOutputPlan {
                stem,
                mp3_path,
                txt_path,
                chapters_path,
                owned_by_episode: false,
            };
        }
    }

    // Repli ultime si 10 000 collisions improbables existaient
    let stem = format!("{base} ({})", unique_nonce());
    EpisodeOutputPlan {
        mp3_path: project_dir.join(format!("{stem}.mp3")),
        txt_path: project_dir.join(format!("{stem}.txt")),
        chapters_path: project_dir.join(format!("{stem}.chapitres.json")),
        stem,
        owned_by_episode: false,
    }
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        let na = a.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        let nb = b.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        na == nb
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn finalize_atomic_mp3_move(
    staging_mp3: &Path,
    project_dir: &Path,
    episode_number: i32,
    episode_title: &str,
    mut plan: EpisodeOutputPlan,
) -> Result<EpisodeOutputPlan, JobAbort> {
    if plan.owned_by_episode {
        atomic_move_file(staging_mp3, &plan.mp3_path, true)
            .map_err(|e| JobAbort::Failed(format_io_write_error(&plan.mp3_path, &e)))?;
        return Ok(plan);
    }

    // Pour un nouveau fichier : ne jamais écraser un fichier étranger apparu entre-temps.
    for _ in 0..8 {
        match atomic_move_file(staging_mp3, &plan.mp3_path, false) {
            Ok(()) => return Ok(plan),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                plan = resolve_episode_output_paths(project_dir, episode_number, episode_title, None);
            }
            Err(err) => {
                return Err(JobAbort::Failed(format_io_write_error(&plan.mp3_path, &err)));
            }
        }
    }

    Err(JobAbort::Failed(format!(
        "Impossible de créer le fichier MP3 sans écraser un fichier existant dans « {} ».",
        project_dir.display()
    )))
}

/// Après un changement de titre ou de dossier, retire l'ancienne version de l'épisode, qu'un scan
/// ajouterait sinon en double. Ne touche qu'à un MP3 portant encore la marque du Studio.
fn remove_replaced_studio_files(old_mp3: &Path) {
    use lofty::file::TaggedFileExt;
    let is_ours = Probe::open(old_mp3)
        .ok()
        .and_then(|p| p.read().ok())
        .and_then(|f| f.primary_tag().and_then(|t| t.comment().map(|c| c == STUDIO_COMMENT_TAG)))
        .unwrap_or(false);
    if is_ours && fs::remove_file(old_mp3).is_ok() {
        let _ = fs::remove_file(sibling_with_suffix(old_mp3, ".txt"));
        let _ = fs::remove_file(chapters_path_for_audio(old_mp3));
    }
}

fn atomic_write_bytes_to_path(target: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("tmp.{}.{}", std::process::id(), unique_nonce()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
    }
    if let Err(e) = atomic_move_file(&tmp, target, true) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(windows)]
fn atomic_move_file(src: &Path, dst: &Path, replace_existing: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(lp_existing_file_name: *const u16, lp_new_file_name: *const u16, dw_flags: u32) -> i32;
    }

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut flags = MOVEFILE_WRITE_THROUGH;
    if replace_existing {
        flags |= MOVEFILE_REPLACE_EXISTING;
    }

    let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), flags) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn atomic_move_file(src: &Path, dst: &Path, replace_existing: bool) -> io::Result<()> {
    if !replace_existing && dst.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "file exists"));
    }
    fs::rename(src, dst)
}

fn check_free_disk_space(target_dir: &Path, required_bytes: u64) -> Result<(), JobAbort> {
    let Some(free) = available_disk_bytes(target_dir) else {
        return Ok(());
    };
    if free < required_bytes {
        let free_mb = free / (1024 * 1024);
        let req_mb = required_bytes.div_ceil(1024 * 1024);
        return Err(JobAbort::Failed(format!(
            "Espace disque insuffisant pour produire l'épisode dans « {} » : \
             {free_mb} Mo disponibles, environ {req_mb} Mo nécessaires. \
             Libérez de l'espace ou choisissez un autre dossier de sortie dans les réglages Studio.",
            target_dir.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => return None,
        }
    }

    let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total,
            &mut total_free,
        )
    };
    if ok != 0 {
        Some(free_avail)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

fn format_io_write_error(path: &Path, err: &io::Error) -> String {
    if err.raw_os_error() == Some(112) {
        return format!(
            "Espace disque insuffisant lors de l'écriture de « {} ».",
            path.display()
        );
    }
    if err.kind() == io::ErrorKind::PermissionDenied {
        return format!(
            "Accès refusé lors de l'écriture de « {} ». Vérifiez que le fichier n'est pas verrouillé et que le dossier est accessible.",
            path.display()
        );
    }
    format!("Erreur d'écriture sur « {} » : {err}", path.display())
}

fn unique_nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

// ============================================================================
// Pochette générée (dégradé stable sans texte), tags ID3v2 & bibliothèque
// ============================================================================

/// Génère une pochette PNG carrée (dégradé diagonal harmonieux, stable selon le projet, sans texte).
pub fn generate_project_cover_png(project_title: &str) -> Result<Vec<u8>, JobAbort> {
    let mut hasher = Sha256::new();
    hasher.update(b"podvault-studio-cover-v1:");
    hasher.update(project_title.trim().to_lowercase().as_bytes());
    let hash = hasher.finalize();

    // Palette riche et lisible dérivée du hachage (HSL -> RGB).
    let hue_a = (u16::from_be_bytes([hash[0], hash[1]]) as f32 / 65535.0) * 360.0;
    let hue_shift = 32.0 + (hash[2] as f32 / 255.0) * 48.0;
    let hue_b = (hue_a + hue_shift) % 360.0;
    let sat_a = 0.56 + (hash[3] as f32 / 255.0) * 0.22;
    let sat_b = 0.52 + (hash[4] as f32 / 255.0) * 0.24;
    let light_a = 0.26 + (hash[5] as f32 / 255.0) * 0.14;
    let light_b = 0.44 + (hash[6] as f32 / 255.0) * 0.14;

    let c1 = hsl_to_rgb(hue_a, sat_a, light_a);
    let c2 = hsl_to_rgb(hue_b, sat_b, light_b);
    let glow = hsl_to_rgb((hue_a + 18.0) % 360.0, (sat_b + 0.1).min(0.9), (light_b + 0.16).min(0.78));

    let mut img = RgbImage::new(COVER_SIZE_PX, COVER_SIZE_PX);
    let inv = 1.0 / (COVER_SIZE_PX - 1) as f32;

    for y in 0..COVER_SIZE_PX {
        let fy = y as f32 * inv;
        for x in 0..COVER_SIZE_PX {
            let fx = x as f32 * inv;
            // Dégradé diagonal lisse + léger halo lumineux sans aucun texte.
            let t = (fx * 0.62 + fy * 0.38).clamp(0.0, 1.0);
            let dx = fx - 0.30;
            let dy = fy - 0.28;
            let dist = (dx * dx + dy * dy).sqrt();
            let halo = (1.0 - (dist / 0.78)).clamp(0.0, 1.0).powi(2) * 0.32;

            let r = lerp(lerp(c1[0], c2[0], t), glow[0], halo);
            let g = lerp(lerp(c1[1], c2[1], t), glow[1], halo);
            let b = lerp(lerp(c1[2], c2[2], t), glow[2], halo);
            img.put_pixel(
                x,
                y,
                Rgb([
                    (r * 255.0).round().clamp(0.0, 255.0) as u8,
                    (g * 255.0).round().clamp(0.0, 255.0) as u8,
                    (b * 255.0).round().clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }

    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(|e| JobAbort::Failed(format!("Impossible d'encoder la pochette PNG : {e}")))?;
    Ok(bytes)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [f32; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [r1 + m, g1 + m, b1 + m]
}

fn save_cover_to_cache(covers_dir: &Path, png_bytes: &[u8]) -> Result<String, JobAbort> {
    fs::create_dir_all(covers_dir)
        .map_err(|e| JobAbort::Failed(format_io_write_error(covers_dir, &e)))?;
    // Même convention de nommage que `scanner::cache_cover_bytes` (SHA-256 16 caractères + .png).
    let mut hasher = Sha256::new();
    hasher.update(png_bytes);
    let hash = hex_digest(hasher.finalize());
    let target = covers_dir.join(format!("{}.png", &hash[..16]));
    if !target.is_file() {
        atomic_write_bytes_to_path(&target, png_bytes)
            .map_err(|e| JobAbort::Failed(format_io_write_error(&target, &e)))?;
    }
    Ok(target.to_string_lossy().to_string())
}

fn write_mp3_tags(
    mp3_path: &Path,
    title: &str,
    album: &str,
    artist: &str,
    track: u32,
    year: u32,
    cover_png: &[u8],
) -> Result<(), JobAbort> {
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.to_string());
    tag.set_album(album.to_string());
    tag.set_artist(artist.to_string());
    tag.set_track(track);
    tag.set_year(year);
    tag.set_genre("Podcast".to_string());
    tag.set_comment(STUDIO_COMMENT_TAG.to_string());
    tag.push_picture(Picture::new_unchecked(
        PictureType::CoverFront,
        Some(MimeType::Png),
        None,
        cover_png.to_vec(),
    ));

    tag.save_to_path(mp3_path, WriteOptions::default())
        .map_err(|e| {
            JobAbort::Failed(format!(
                "Impossible d'écrire les tags ID3 sur « {} » : {e}",
                mp3_path.display()
            ))
        })
}

fn probe_mp3_duration_and_bitrate(mp3_path: &Path) -> Option<(i64, Option<i32>)> {
    let probe = Probe::open(mp3_path).ok()?.options(ParseOptions::new());
    let tagged = probe.read().ok()?;
    let props = tagged.properties();
    let duration_ms = props.duration().as_millis() as i64;
    let bitrate = props.audio_bitrate().map(|b| b as i32);
    Some((duration_ms, bitrate))
}

fn choose_episode_title(ep: &StudioEpisode, script: &EpisodeScript) -> String {
    let from_script = script.title.trim();
    if !from_script.is_empty() {
        return from_script.to_string();
    }
    let from_ep = ep.title.trim();
    if !from_ep.is_empty() {
        return from_ep.to_string();
    }
    format!("Épisode {}", ep.episode_number.max(1))
}

fn format_participants_artist(settings: &ProjectSettings) -> String {
    let names: Vec<&str> = settings
        .participants
        .iter()
        .map(|p| p.name.trim())
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        "PodVault Studio".to_string()
    } else {
        names.join(", ")
    }
}

fn sanitize_tag_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .trim()
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn register_in_library(
    db_path: &Path,
    project: &Project,
    ep: &StudioEpisode,
    episode_title: &str,
    artist: &str,
    year: u32,
    mp3_path: &Path,
    cover_uri: &str,
    fallback_duration_ms: i64,
) -> Result<i64, JobAbort> {
    let db = Database::open(db_path).map_err(|e| {
        JobAbort::Failed(format!(
            "Impossible d'ouvrir la bibliothèque PodVault : {e}"
        ))
    })?;

    let now = Utc::now().timestamp_millis();
    let audio_uri = mp3_path.to_string_lossy().to_string();
    let file_name = mp3_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("episode.mp3")
        .to_string();
    let parent_dir = mp3_path.parent().unwrap_or_else(|| Path::new(""));
    let folder_uri = parent_dir.to_string_lossy().to_string();

    let file_meta = fs::metadata(mp3_path)
        .map_err(|e| JobAbort::Failed(format!("Impossible de lire le MP3 généré : {e}")))?;
    let file_size = file_meta.len() as i64;
    let last_modified_file = file_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let (probed_duration_ms, bitrate) = probe_mp3_duration_and_bitrate(mp3_path)
        .unwrap_or((fallback_duration_ms, Some(MP3_BITRATE_KBPS as i32)));
    let duration_ms = if probed_duration_ms > 0 {
        probed_duration_ms
    } else {
        fallback_duration_ms
    };

    // Alignement exact sur `scanner.rs` : `group_key = "album:<album.to_lowercase()>"`.
    let album = sanitize_tag_text(&project.title);
    let group_key = if !album.is_empty() {
        format!("album:{}", album.to_lowercase())
    } else {
        format!("folder:{}", folder_uri.to_lowercase())
    };
    let show_title = if !album.is_empty() {
        album
    } else {
        parent_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Podcasts")
            .to_string()
    };

    let podcast_id = match db
        .get_podcast_by_group_key(&group_key)
        .map_err(|e| JobAbort::Failed(format!("Lecture podcast bibliothèque : {e}")))?
    {
        Some(mut pod) => {
            if pod.cover_uri.is_none() {
                pod.cover_uri = Some(cover_uri.to_string());
            }
            if pod.author.is_none() {
                pod.author = Some(artist.to_string());
            }
            pod.updated_at = now;
            let _ = db.update_podcast(&pod);
            pod.id
        }
        None => {
            let new_pod = Podcast {
                id: 0,
                title: show_title,
                author: Some(artist.to_string()),
                description: (!project.description.trim().is_empty())
                    .then(|| project.description.trim().to_string()),
                cover_uri: Some(cover_uri.to_string()),
                folder_uri,
                category: Some("Podcast".to_string()),
                group_key,
                user_title: None,
                user_author: None,
                user_cover_uri: None,
                created_at: now,
                updated_at: now,
            };
            db.insert_podcast(&new_pod)
                .map_err(|e| JobAbort::Failed(format!("Création podcast bibliothèque : {e}")))?
        }
    };

    let publication_date = NaiveDate::from_ymd_opt(year as i32, 1, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp_millis());

    // Met à jour la ligne existante (par audio_uri exact ou par library_episode_id si le nom a changé).
    let existing_by_uri = db
        .get_episode_by_uri(&audio_uri)
        .map_err(|e| JobAbort::Failed(format!("Lecture épisode bibliothèque : {e}")))?;

    let existing = match existing_by_uri {
        Some(found) => Some(found),
        None => ep
            .library_episode_id
            .and_then(|id| db.get_episode_by_id(id).ok().flatten()),
    };

    if let Some(mut lib_ep) = existing {
        lib_ep.podcast_id = podcast_id;
        lib_ep.title = sanitize_tag_text(episode_title);
        lib_ep.description = Some(STUDIO_COMMENT_TAG.to_string());
        lib_ep.audio_uri = audio_uri;
        lib_ep.file_name = file_name;
        lib_ep.file_size = file_size;
        lib_ep.duration_ms = duration_ms;
        lib_ep.cover_uri = Some(cover_uri.to_string());
        lib_ep.publication_date = publication_date.or(lib_ep.publication_date);
        lib_ep.episode_number = Some(ep.episode_number.max(1));
        lib_ep.codec = Some("MP3".to_string());
        lib_ep.bitrate = bitrate.or(Some(MP3_BITRATE_KBPS as i32));
        lib_ep.modified_at = now;
        lib_ep.last_modified_file = last_modified_file;
        lib_ep.is_missing = false;
        db.update_episode(&lib_ep)
            .map_err(|e| JobAbort::Failed(format!("Mise à jour épisode bibliothèque : {e}")))?;
        Ok(lib_ep.id)
    } else {
        let new_ep = Episode {
            id: 0,
            podcast_id,
            title: sanitize_tag_text(episode_title),
            description: Some(STUDIO_COMMENT_TAG.to_string()),
            audio_uri,
            file_name,
            file_size,
            duration_ms,
            cover_uri: Some(cover_uri.to_string()),
            publication_date,
            season_number: None,
            episode_number: Some(ep.episode_number.max(1)),
            codec: Some("MP3".to_string()),
            bitrate: bitrate.or(Some(MP3_BITRATE_KBPS as i32)),
            added_at: now,
            modified_at: now,
            last_modified_file,
            is_favorite: false,
            is_played: false,
            is_missing: false,
            user_title: None,
            user_author: None,
            user_cover_uri: None,
        };
        db.insert_episode(&new_ep)
            .map_err(|e| JobAbort::Failed(format!("Ajout épisode bibliothèque : {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ScanProgress;
    use crate::scanner;
    use crate::studio::model::{JobStatus, Mode, Participant, SoundLevel, VoiceQuality};
    use crate::studio::script::{Chapter, SCRIPT_VERSION};
    use crate::studio::service::{LocalVoiceEngineManager, StudioService};
    use crate::studio::voice::{
        DesignVoiceRequest, DesignVoiceResponse, EncodeMp3Response, PrepareModelsRequest,
        PrepareModelsResponse, PreparedModel, SynthLineResult, SynthRequest, SynthResponse,
        WorkerInfo,
    };
    use lofty::file::TaggedFileExt;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestEnv {
        root: PathBuf,
        paths: StudioPipelinePaths,
        output_root: PathBuf,
        runtime: Arc<RwLock<StudioRuntimeConfig>>,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "podvault_pipeline_{tag}_{}_{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            let output_root = root.join("output");
            let paths = StudioPipelinePaths {
                db_path: root.join("podvault.db"),
                covers_dir: root.join("covers"),
                voice_root: root.join("studio-voix"),
                voice_cache_dir: root.join("studio-cache"),
                user_sounds_dir: root.join("sons"),
            };
            let _ = Database::open(&paths.db_path).unwrap();
            let runtime = Arc::new(RwLock::new(StudioRuntimeConfig {
                output_root: output_root.clone(),
                voice_volume: 1.0,
                sfx_volume: 1.0,
                music_volume: 1.0,
            }));
            Self {
                root,
                paths,
                output_root,
                runtime,
            }
        }

        fn build_service(&self, pipeline: StudioPipeline) -> StudioService {
            let voice_mgr = Arc::new(LocalVoiceEngineManager::new(self.paths.voice_root.clone()));
            StudioService::with_components(
                self.paths.db_path.clone(),
                pipeline,
                voice_mgr,
                Some(Arc::clone(&self.runtime)),
                self.paths.voice_cache_dir.clone(),
            )
            .unwrap()
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn write_sine_wav(path: &Path, freq_hz: f32, duration_s: f32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let sample_rate = 24_000u32;
        let frames = (sample_rate as f32 * duration_s) as usize;
        let data_bytes = (frames * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&(16u32).to_le_bytes());
        bytes.extend_from_slice(&(1u16).to_le_bytes()); // PCM
        bytes.extend_from_slice(&(1u16).to_le_bytes()); // mono
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&(2u16).to_le_bytes());
        bytes.extend_from_slice(&(16u16).to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * 0.28;
            let q = (s * 32767.0) as i16;
            bytes.extend_from_slice(&q.to_le_bytes());
        }
        fs::write(path, bytes).unwrap();
    }

    /// Écrit un vrai flux MPEG-1 Layer III (44,1 kHz, 160 kb/s, stéréo) reconnu par lofty et scanner.
    fn write_minimal_valid_mp3(path: &Path, frames: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut frame = vec![0u8; 522];
        frame[0] = 0xFF;
        frame[1] = 0xFB; // MPEG1 Layer III, sans CRC
        frame[2] = 0xA0; // 160 kbps, 44100 Hz, padding 0
        frame[3] = 0x00; // Stereo
        let mut data = Vec::with_capacity(522 * frames);
        for _ in 0..frames {
            data.extend_from_slice(&frame);
        }
        fs::write(path, data).unwrap();
    }

    fn words_of_count(prefix: &str, count: usize) -> String {
        let mut parts = Vec::with_capacity(count);
        parts.push(prefix.to_string());
        for i in 1..count {
            parts.push(format!("mot{i}"));
        }
        parts.join(" ")
    }

    #[derive(Default)]
    struct SharedTelemetry {
        plan_calls: AtomicUsize,
        chapter_calls: AtomicUsize,
        chapter_prompts: Mutex<Vec<String>>,
        text_calls_while_voice_alive: AtomicUsize,
        voice_alive: AtomicBool,
        voice_spawn_count: AtomicUsize,
        voice_shutdown_count: AtomicUsize,
        synth_texts: Mutex<Vec<String>>,
        synth_seeds: Mutex<Vec<u64>>,
        synth_batch_calls: AtomicUsize,
        mix_wav_peak_abs: Mutex<Vec<f32>>,
    }

    struct MockTextBehavior {
        telemetry: Arc<SharedTelemetry>,
        chapters_per_episode: usize,
        fail_quota_on_chapter_call: Option<usize>,
        pause_hook_on_chapter_call: Option<(usize, mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>)>,
        engine_error_override: Option<EngineError>,
    }

    impl MockTextBehavior {
        fn new(telemetry: Arc<SharedTelemetry>, chapters_per_episode: usize) -> Self {
            Self {
                telemetry,
                chapters_per_episode,
                fail_quota_on_chapter_call: None,
                pause_hook_on_chapter_call: None,
                engine_error_override: None,
            }
        }
    }

    struct MockTextEngine {
        behavior: Arc<MockTextBehavior>,
    }

    impl TextEngine for MockTextEngine {
        fn generate(
            &self,
            prompt: &str,
            schema: &Value,
            cancel: &dyn Fn() -> bool,
        ) -> Result<Value, EngineError> {
            if self.behavior.telemetry.voice_alive.load(Ordering::Acquire) {
                self.behavior
                    .telemetry
                    .text_calls_while_voice_alive
                    .fetch_add(1, Ordering::AcqRel);
            }
            if cancel() {
                return Err(EngineError::Cancelled);
            }
            if let Some(err) = &self.behavior.engine_error_override {
                return Err(err.clone());
            }

            let props = schema.get("properties").and_then(Value::as_object);

            // 1. Plan de série
            if props.is_some_and(|p| p.contains_key("episodes")) {
                self.behavior.telemetry.plan_calls.fetch_add(1, Ordering::AcqRel);
                let ep_count = schema["properties"]["episodes"]["minItems"]
                    .as_u64()
                    .unwrap_or(1) as u32;
                let min_ch = schema["properties"]["episodes"]["items"]["properties"]["chapters"]
                    ["minItems"]
                    .as_u64()
                    .unwrap_or(1) as usize;
                let max_ch = schema["properties"]["episodes"]["items"]["properties"]["chapters"]
                    ["maxItems"]
                    .as_u64()
                    .unwrap_or(1) as usize;
                let ch_count = self
                    .behavior
                    .chapters_per_episode
                    .clamp(min_ch, max_ch);
                let min_w = schema["properties"]["episodes"]["items"]["properties"]["chapters"]
                    ["items"]["properties"]["target_words"]["minimum"]
                    .as_u64()
                    .unwrap_or(170) as u32;

                let episodes: Vec<Value> = (1..=ep_count)
                    .map(|ep_num| {
                        let chapters: Vec<Value> = (1..=ch_count)
                            .map(|ch_num| {
                                json!({
                                    "title": format!("Chapitre {ch_num} de Ep {ep_num}"),
                                    "objective": format!("Couvrir la partie {ch_num} de l'épisode {ep_num}"),
                                    "key_points": [format!("Point {ep_num}.{ch_num}")],
                                    "target_words": min_w
                                })
                            })
                            .collect();
                        json!({
                            "episode_number": ep_num,
                            "title": format!("Titre Planifié {ep_num}"),
                            "summary": format!("Résumé de l'épisode {ep_num}."),
                            "chapters": chapters
                        })
                    })
                    .collect();

                return Ok(json!({
                    "series_title": "Série Planifiée",
                    "series_arc": "Arc complet de la série",
                    "episodes": episodes
                }));
            }

            // 2. Condensation de sources
            if props.is_some_and(|p| p.contains_key("facts")) {
                return Ok(json!({
                    "summary": "Synthèse condensée.",
                    "facts": ["Fait principal."],
                    "figures_and_dates": [],
                    "quotes": [],
                    "themes": ["Thème"]
                }));
            }

            // 3. Chapitre de script
            let call_idx = self
                .behavior
                .telemetry
                .chapter_calls
                .fetch_add(1, Ordering::AcqRel)
                + 1;
            self.behavior
                .telemetry
                .chapter_prompts
                .lock()
                .unwrap()
                .push(prompt.to_string());

            if let Some((target_call, ref entered_tx, ref release_rx)) =
                self.behavior.pause_hook_on_chapter_call
            {
                if call_idx == target_call {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    if cancel() {
                        return Err(EngineError::Cancelled);
                    }
                }
            }

            if self.behavior.fail_quota_on_chapter_call == Some(call_idx) {
                return Err(EngineError::QuotaExceeded);
            }

            // Extrait la cible de mots exacte du chapitre en cours depuis le prompt pour rester dans +/- 20 %.
            let target_words = prompt
                .split("[EN COURS D'ÉCRITURE]")
                .nth(1)
                .and_then(|s| s.split("(~").nth(1))
                .and_then(|s| s.split_whitespace().next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(170);

            let speaker = schema["properties"]["cues"]["items"]["anyOf"][0]["properties"]["speaker"]
                ["enum"][0]
                .as_str()
                .unwrap_or("host")
                .to_string();

            let half = (target_words / 2).max(10);
            let rest = target_words.saturating_sub(half).max(10);

            Ok(json!({
                "title": format!("Chapitre généré {call_idx}"),
                "cues": [
                    {
                        "type": "line",
                        "speaker": speaker,
                        "text": words_of_count(&format!("RépliqueA{call_idx}"), half),
                        "tone": "posé",
                        "pan": -0.1
                    },
                    {
                        "type": "line",
                        "speaker": speaker,
                        "text": words_of_count(&format!("RépliqueB{call_idx}"), rest),
                        "tone": "clair",
                        "pan": 0.1
                    }
                ],
                "chapter_summary": format!("Résumé du chapitre {call_idx}.")
            }))
        }
    }

    struct MockVoiceBehavior {
        telemetry: Arc<SharedTelemetry>,
        pause_hook_on_synth_batch: Option<(usize, mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>)>,
    }

    impl MockVoiceBehavior {
        fn new(telemetry: Arc<SharedTelemetry>) -> Self {
            Self {
                telemetry,
                pause_hook_on_synth_batch: None,
            }
        }
    }

    struct MockVoiceEngine {
        behavior: Arc<MockVoiceBehavior>,
        shut_down: bool,
    }

    impl MockVoiceEngine {
        fn new(behavior: Arc<MockVoiceBehavior>) -> Self {
            behavior.telemetry.voice_alive.store(true, Ordering::Release);
            behavior
                .telemetry
                .voice_spawn_count
                .fetch_add(1, Ordering::AcqRel);
            Self {
                behavior,
                shut_down: false,
            }
        }
    }

    impl VoiceEngine for MockVoiceEngine {
        fn info(&mut self, cancel: &AtomicBool) -> Result<WorkerInfo, VoiceError> {
            if cancel.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }
            Ok(WorkerInfo {
                protocol_version: 1,
                python_version: Some("3.12.10".into()),
                torch_version: Some("2.8.0+cu126".into()),
                cuda_version: Some("12.6".into()),
                qwen_tts_version: Some("0.1.1".into()),
                soundfile_version: Some("0.14.0".into()),
                cuda_available: true,
                device_name: Some("Mock GPU".into()),
                vram_total_bytes: 8 * 1024 * 1024 * 1024,
                vram_free_bytes: 7 * 1024 * 1024 * 1024,
                loaded_model: None,
            })
        }

        fn prepare_models(
            &mut self,
            req: &PrepareModelsRequest,
            cancel: &AtomicBool,
        ) -> Result<PrepareModelsResponse, VoiceError> {
            if cancel.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }
            Ok(PrepareModelsResponse {
                prepared: req
                    .models
                    .iter()
                    .map(|m| PreparedModel {
                        repo_id: m.clone(),
                        local_path: PathBuf::from(format!("/mock/{m}")),
                    })
                    .collect(),
            })
        }

        fn design_voice(
            &mut self,
            req: &DesignVoiceRequest,
            cancel: &AtomicBool,
        ) -> Result<DesignVoiceResponse, VoiceError> {
            if cancel.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }
            write_sine_wav(&req.output_path, 220.0, 0.35);
            Ok(DesignVoiceResponse {
                path: req.output_path.clone(),
                duration_s: 0.35,
                sample_rate: 24_000,
                attempts: 1,
            })
        }

        fn synth(
            &mut self,
            req: &SynthRequest,
            cancel: &AtomicBool,
        ) -> Result<SynthResponse, VoiceError> {
            let batch_num = self
                .behavior
                .telemetry
                .synth_batch_calls
                .fetch_add(1, Ordering::AcqRel)
                + 1;

            if let Some((target_batch, ref entered_tx, ref release_rx)) =
                self.behavior.pause_hook_on_synth_batch
            {
                if batch_num == target_batch {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    if cancel.load(Ordering::Acquire) {
                        return Err(VoiceError::Cancelled);
                    }
                }
            }

            if cancel.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }

            let mut results = Vec::with_capacity(req.lines.len());
            for item in &req.lines {
                let freq = 260.0 + ((item.seed % 200) as f32);
                write_sine_wav(&item.output_path, freq, 0.30);
                self.behavior
                    .telemetry
                    .synth_texts
                    .lock()
                    .unwrap()
                    .push(item.text.clone());
                self.behavior
                    .telemetry
                    .synth_seeds
                    .lock()
                    .unwrap()
                    .push(item.seed);
                results.push(SynthLineResult {
                    index: item.index,
                    path: item.output_path.clone(),
                    duration_s: 0.30,
                    sample_rate: 24_000,
                    attempts: 1,
                });
            }
            Ok(SynthResponse {
                results,
                failed: Vec::new(),
                final_batch_size: req.lines.len(),
            })
        }

        fn encode_mp3(
            &mut self,
            req: &EncodeMp3Request,
            cancel: &AtomicBool,
        ) -> Result<EncodeMp3Response, VoiceError> {
            if cancel.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }
            // Mesure la crête du WAV mixé pour vérifier que les volumes Preferences alimentent MixSettings.
            if let Ok(samples) = crate::studio::sounds::decode_audio_mono_44100(&req.input_wav, None)
            {
                let peak = samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                self.behavior
                    .telemetry
                    .mix_wav_peak_abs
                    .lock()
                    .unwrap()
                    .push(peak);
            }
            write_minimal_valid_mp3(&req.output_mp3, 20);
            let size_bytes = fs::metadata(&req.output_mp3).map(|m| m.len()).unwrap_or(0);
            Ok(EncodeMp3Response {
                path: req.output_mp3.clone(),
                duration_s: 0.522,
                sample_rate: 44_100,
                channels: 2,
                size_bytes,
                target_bitrate_kbps: req.bitrate_kbps,
            })
        }

        fn shutdown(&mut self) -> Result<(), VoiceError> {
            if !self.shut_down {
                self.shut_down = true;
                self.behavior
                    .telemetry
                    .voice_alive
                    .store(false, Ordering::Release);
                self.behavior
                    .telemetry
                    .voice_shutdown_count
                    .fetch_add(1, Ordering::AcqRel);
            }
            Ok(())
        }
    }

    impl Drop for MockVoiceEngine {
        fn drop(&mut self) {
            let _ = self.shutdown();
        }
    }

    fn make_pipeline(
        env: &TestEnv,
        text_behavior: Arc<MockTextBehavior>,
        voice_behavior: Arc<MockVoiceBehavior>,
    ) -> StudioPipeline {
        let tf: TextEngineFactory = Arc::new(move || {
            Ok(Box::new(MockTextEngine {
                behavior: Arc::clone(&text_behavior),
            }))
        });
        let vf: VoiceEngineFactory = Arc::new(move || {
            Ok(Box::new(MockVoiceEngine::new(Arc::clone(&voice_behavior))))
        });
        StudioPipeline::new(env.paths.clone(), Arc::clone(&env.runtime), tf, vf)
            .with_writer_config(WriterConfig::default())
    }

    fn sample_settings(target_minutes: u32, episode_count: u32) -> ProjectSettings {
        ProjectSettings {
            mode: Mode::DeepDive,
            target_minutes,
            episode_count,
            sound_level: SoundLevel::Light,
            voice_quality: VoiceQuality::Standard,
            participants: vec![
                Participant {
                    id: "host".into(),
                    name: "Claire".into(),
                    role: "Animatrice".into(),
                    personality: "Curieuse".into(),
                    voice_description: "Voix féminine claire".into(),
                },
                Participant {
                    id: "guest".into(),
                    name: "Marc".into(),
                    role: "Expert".into(),
                    personality: "Posé".into(),
                    voice_description: "Voix masculine calme".into(),
                },
            ],
            ..ProjectSettings::default()
        }
    }

    fn add_text_source(service: &StudioService, project_id: i64, title: &str, content: &str) {
        let src = crate::studio::sources::from_pasted_text(title, content).unwrap();
        service.insert_prepared_source(project_id, src).unwrap();
    }

    #[test]
    fn full_pipeline_single_episode_tags_cover_sidecars_volumes_cache_and_scanner_no_duplicates() {
        let env = TestEnv::new("single_full_and_scan");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project(
                "Histoire de la Mer".into(),
                "Exploration maritime".into(),
                sample_settings(1, 1),
            )
            .unwrap();
        add_text_source(
            &service,
            project.id,
            "Source principale",
            "Les marées façonnent les côtes depuis des millénaires.",
        );

        let ep_id = service.list_episodes(project.id).unwrap()[0].id;
        let job = service.start_full_pipeline(project.id, Some(ep_id)).unwrap();
        let done = service
            .wait_for_job(job.id, Duration::from_secs(15))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done, "Erreur : {:?}", done.error);
        assert_eq!(done.checkpoint_json, None);

        // Le processus de voix a bien été arrêté à la fin de la tâche et n'a jamais tourné avec agy.
        assert!(!telemetry.voice_alive.load(Ordering::Acquire));
        assert_eq!(telemetry.voice_shutdown_count.load(Ordering::Acquire), 1);
        assert_eq!(
            telemetry.text_calls_while_voice_alive.load(Ordering::Acquire),
            0
        );

        // Épisode Studio mis à jour : Ready, titre du plan, audio_path, library_episode_id.
        let ep = service.get_episode(ep_id).unwrap().unwrap();
        assert_eq!(ep.status, StudioEpisodeStatus::Ready);
        assert_eq!(ep.title, "Titre Planifié 1");
        assert!(ep.script_json.is_some());
        let mp3_path = PathBuf::from(ep.audio_path.as_deref().unwrap());
        assert!(mp3_path.is_file());
        assert!(ep.library_episode_id.is_some());

        // Fichiers compagnons : .txt et .chapitres.json
        let txt_path = transcript_path_for_audio(&mp3_path);
        let chapters_path = chapters_path_for_audio(&mp3_path);
        assert!(txt_path.is_file());
        assert!(chapters_path.is_file());
        let txt_content = fs::read_to_string(&txt_path).unwrap();
        assert!(txt_content.contains("Claire :"));
        let chapters = read_episode_chapters(&mp3_path).unwrap();
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].start_ms, 0);

        // Tags ID3v2 + pochette PNG embarquée vérifiés via lofty
        let tagged = Probe::open(&mp3_path).unwrap().read().unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some("Titre Planifié 1"));
        assert_eq!(tag.album().as_deref(), Some("Histoire de la Mer"));
        assert_eq!(tag.artist().as_deref(), Some("Claire, Marc"));
        assert_eq!(tag.track(), Some(1));
        assert_eq!(tag.year(), Some(chrono::Local::now().year() as u32));
        assert_eq!(tag.genre().as_deref(), Some("Podcast"));
        assert_eq!(tag.comment().as_deref(), Some(STUDIO_COMMENT_TAG));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
        assert!(tag.pictures()[0].data().starts_with(&[0x89, 0x50, 0x4E, 0x47]));

        // Aucun WAV temporaire de mixage ne subsiste ; cache audio conservé et vidable.
        let tmp_dir = env.paths.voice_cache_dir.join("tmp");
        let remaining_tmp: usize = fs::read_dir(&tmp_dir)
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        assert_eq!(remaining_tmp, 0, "Les WAV temporaires de mixage doivent être nettoyés");
        assert!(service.audio_cache_size_bytes() > 0);

        // Bibliothèque + vrai scanner : AUCUN doublon et épisode jamais marqué manquant !
        let db = Database::open(&env.paths.db_path).unwrap();
        let podcasts_before = db.get_all_podcasts().unwrap();
        let episodes_before = db.get_all_episodes().unwrap();
        assert_eq!(podcasts_before.len(), 1);
        assert_eq!(episodes_before.len(), 1);
        assert_eq!(episodes_before[0].id, ep.library_episode_id.unwrap());
        assert!(podcasts_before[0].cover_uri.is_some());
        assert!(!episodes_before[0].is_missing);
        drop(db);

        let scan_progress = Arc::new(Mutex::new(ScanProgress::default()));
        scanner::scan_folders(
            env.paths.db_path.clone(),
            env.paths.covers_dir.clone(),
            vec![env.output_root.to_string_lossy().to_string()],
            Arc::clone(&scan_progress),
        );
        let prog = scan_progress.lock().unwrap().clone();
        assert!(prog.completed);
        assert_eq!(prog.error, None);
        assert_eq!(prog.added_episodes, 0, "Le scanner ne doit créer aucun doublon");
        assert_eq!(prog.updated_episodes, 0);

        let db = Database::open(&env.paths.db_path).unwrap();
        let podcasts_after = db.get_all_podcasts().unwrap();
        let episodes_after = db.get_all_episodes().unwrap();
        assert_eq!(podcasts_after.len(), 1);
        assert_eq!(episodes_after.len(), 1);
        assert!(!episodes_after[0].is_missing);

        // Les curseurs Preferences (voice_volume = 0.0) alimentent MixSettings à la production suivante.
        {
            let mut rt = env.runtime.write().unwrap();
            rt.voice_volume = 0.0;
            rt.sfx_volume = 0.0;
            rt.music_volume = 0.0;
        }
        let job2 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        let done2 = service
            .wait_for_job(job2.id, Duration::from_secs(15))
            .unwrap()
            .unwrap();
        assert_eq!(done2.status, JobStatus::Done);
        let peaks = telemetry.mix_wav_peak_abs.lock().unwrap().clone();
        assert_eq!(peaks.len(), 2);
        assert!(peaks[0] > 0.05, "Mix normal doit contenir du signal");
        assert!(
            peaks[1] < 1e-4,
            "Mix avec volumes Preferences à 0 % doit être silencieux (crête={})",
            peaks[1]
        );

        // Vidage du cache audio
        let freed = service.clear_audio_cache().unwrap();
        assert!(freed > 0);
        assert_eq!(service.audio_cache_size_bytes(), 0);
        assert!(mp3_path.is_file(), "Vider le cache ne supprime jamais les MP3 publiés");
    }

    #[test]
    fn full_pipeline_three_episode_series_continuity_titles_and_no_gpu_agy_overlap() {
        let env = TestEnv::new("series_3_eps");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project(
                "Série Énergie".into(),
                "Trois épisodes complets".into(),
                sample_settings(1, 3),
            )
            .unwrap();
        add_text_source(&service, project.id, "Dossier", "Contenu de référence énergie.");

        // Tâche de projet entier (episode_id = None) : traite les 3 épisodes dans l'ordre.
        let job = service.start_full_pipeline(project.id, None).unwrap();
        let done = service
            .wait_for_job(job.id, Duration::from_secs(25))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done, "Erreur : {:?}", done.error);

        // Plan généré une seule fois pour toute la série.
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);
        assert_eq!(telemetry.chapter_calls.load(Ordering::Acquire), 3);

        // GPU et agy ne tournent jamais ensemble, et le worker voix est arrêté en fin de tâche.
        assert_eq!(
            telemetry.text_calls_while_voice_alive.load(Ordering::Acquire),
            0
        );
        assert!(!telemetry.voice_alive.load(Ordering::Acquire));

        // Continuité entre épisodes via append_episode_summary vérifiée dans les prompts.
        let prompts = telemetry.chapter_prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 3);
        assert!(prompts[1].contains("Épisode 1"));
        assert!(prompts[2].contains("Épisode 1") && prompts[2].contains("Épisode 2"));

        // Titres mis à jour depuis le plan, tous Ready et dans le même Podcast bibliothèque.
        let eps = service.list_episodes(project.id).unwrap();
        assert_eq!(eps.len(), 3);
        for (idx, ep) in eps.iter().enumerate() {
            assert_eq!(ep.status, StudioEpisodeStatus::Ready);
            assert_eq!(ep.title, format!("Titre Planifié {}", idx + 1));
            assert!(ep.library_episode_id.is_some());
            assert!(Path::new(ep.audio_path.as_deref().unwrap()).is_file());
        }

        let db = Database::open(&env.paths.db_path).unwrap();
        assert_eq!(db.get_all_podcasts().unwrap().len(), 1);
        assert_eq!(db.get_all_episodes().unwrap().len(), 3);
    }

    #[test]
    fn pause_during_writing_and_resume_without_redoing_finished_chapters() {
        let env = TestEnv::new("pause_writing");
        let telemetry = Arc::new(SharedTelemetry::default());
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let mut text_behavior = MockTextBehavior::new(Arc::clone(&telemetry), 2);
        text_behavior.pause_hook_on_chapter_call =
            Some((2, entered_tx, Arc::new(Mutex::new(release_rx))));

        let pipeline = make_pipeline(
            &env,
            Arc::new(text_behavior),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        // target_minutes = 6 -> 1020 mots -> 2 chapitres exactement
        let project = service
            .create_project("Pause Écriture".into(), String::new(), sample_settings(6, 1))
            .unwrap();
        add_text_source(&service, project.id, "Notes", "Texte source de test.");
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let job = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        // Attend d'arriver dans le chapitre 2 (chapitre 1 déjà sauvegardé en checkpoint).
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(service.pause_job(job.id).unwrap());
        release_tx.send(()).unwrap();

        let paused = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, JobStatus::Paused, "Une pause ne doit jamais donner Failed");
        assert!(paused.checkpoint_json.is_some());
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::Draft,
            "En pause, l'épisode ne doit pas rester bloqué sur Scripting"
        );
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);
        assert_eq!(telemetry.chapter_calls.load(Ordering::Acquire), 2);

        // Reprise : ne refait ni le plan ni le chapitre 1 !
        assert!(service.resume_job(job.id).unwrap());
        let done = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done, "Erreur : {:?}", done.error);
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);
        // Chapitre 1 (1) + tentative interrompue ch2 (2) + reprise ch2 (3) = 3 appels, jamais 4 !
        assert_eq!(telemetry.chapter_calls.load(Ordering::Acquire), 3);

        let ep = service.get_episode(ep_id).unwrap().unwrap();
        assert_eq!(ep.status, StudioEpisodeStatus::ScriptReady);
        let script: EpisodeScript = serde_json::from_str(ep.script_json.as_deref().unwrap()).unwrap();
        assert_eq!(script.chapters.len(), 2);
    }

    #[test]
    fn pause_during_synthesis_shuts_down_voice_and_resumes_from_cache() {
        let env = TestEnv::new("pause_synth");
        let telemetry = Arc::new(SharedTelemetry::default());
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let mut voice_behavior = MockVoiceBehavior::new(Arc::clone(&telemetry));
        // 5 répliques -> lot 1 (4 répliques) puis lot 2 (1 réplique) : pause sur le lot 2
        voice_behavior.pause_hook_on_synth_batch =
            Some((2, entered_tx, Arc::new(Mutex::new(release_rx))));

        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(voice_behavior),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Pause Synthèse".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Épisode 5 lignes".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "Unique".into(),
                cues: (1..=5)
                    .map(|i| Cue::Line {
                        speaker: "host".into(),
                        text: format!("Réplique numéro {i} pour la pause synthèse."),
                        tone: String::new(),
                        pan: 0.0,
                    })
                    .collect(),
            }],
        };
        service.save_episode_script(ep_id, &script).unwrap();

        let job = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(service.pause_job(job.id).unwrap());
        release_tx.send(()).unwrap();

        let paused = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, JobStatus::Paused);
        assert!(
            !telemetry.voice_alive.load(Ordering::Acquire),
            "Le processus vocal doit être arrêté en pause pour libérer la VRAM"
        );
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );
        assert_eq!(telemetry.synth_texts.lock().unwrap().len(), 4);

        // Reprise : les 4 premières répliques viennent du cache, 1 seule synthétisée !
        assert!(service.resume_job(job.id).unwrap());
        let done = service
            .wait_for_job(job.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done, "Erreur : {:?}", done.error);
        assert_eq!(telemetry.synth_texts.lock().unwrap().len(), 5);
        assert!(!telemetry.voice_alive.load(Ordering::Acquire));
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::Ready
        );
    }

    #[test]
    fn cancel_during_writing_and_synthesis_leaves_coherent_status_and_stops_voice() {
        let env = TestEnv::new("cancel");
        let telemetry = Arc::new(SharedTelemetry::default());
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let mut text_behavior = MockTextBehavior::new(Arc::clone(&telemetry), 2);
        text_behavior.pause_hook_on_chapter_call =
            Some((1, entered_tx, Arc::new(Mutex::new(release_rx))));

        let pipeline = make_pipeline(
            &env,
            Arc::new(text_behavior),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Annulation".into(), String::new(), sample_settings(6, 1))
            .unwrap();
        add_text_source(&service, project.id, "Source", "Contenu.");
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let job = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(service.cancel_job(job.id).unwrap());
        release_tx.send(()).unwrap();

        let cancelled = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::Draft
        );
        assert!(!telemetry.voice_alive.load(Ordering::Acquire));

        // Annulation également pendant la synthèse vocale
        let env2 = TestEnv::new("cancel_synth");
        let telemetry2 = Arc::new(SharedTelemetry::default());
        let (s_tx, s_rx) = mpsc::channel::<()>();
        let (r_tx, r_rx) = mpsc::channel::<()>();
        let mut vb = MockVoiceBehavior::new(Arc::clone(&telemetry2));
        vb.pause_hook_on_synth_batch = Some((1, s_tx, Arc::new(Mutex::new(r_rx))));
        let svc2 = env2.build_service(make_pipeline(
            &env2,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry2), 1)),
            Arc::new(vb),
        ));
        let proj2 = svc2
            .create_project("Annul Synth".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        let ep2_id = svc2.list_episodes(proj2.id).unwrap()[0].id;
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Annul".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Réplique annulée.".into(),
                    tone: String::new(),
                    pan: 0.0,
                }],
            }],
        };
        svc2.save_episode_script(ep2_id, &script).unwrap();

        let j2 = svc2.start_synthesize_audio(proj2.id, Some(ep2_id)).unwrap();
        s_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(svc2.cancel_job(j2.id).unwrap());
        r_tx.send(()).unwrap();

        let c2 = svc2
            .wait_for_job(j2.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(c2.status, JobStatus::Cancelled);
        assert_eq!(
            svc2.get_episode(ep2_id).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );
        assert!(!telemetry2.voice_alive.load(Ordering::Acquire));
    }

    #[test]
    fn quota_error_then_retry_resumes_from_chapter_checkpoint() {
        let env = TestEnv::new("quota_retry");
        let telemetry = Arc::new(SharedTelemetry::default());

        let mut text_behavior = MockTextBehavior::new(Arc::clone(&telemetry), 2);
        text_behavior.fail_quota_on_chapter_call = Some(2);

        let pipeline = make_pipeline(
            &env,
            Arc::new(text_behavior),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Quota".into(), String::new(), sample_settings(6, 1))
            .unwrap();
        add_text_source(&service, project.id, "Source", "Matière documentaire.");
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let job = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        let failed = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, JobStatus::Failed);
        assert!(failed.error.as_deref().unwrap_or("").to_lowercase().contains("quota"));
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::Failed
        );

        // Relance : le plan (1 appel) et le chapitre 1 ne sont pas refaits !
        assert!(service.retry_job(job.id).unwrap());
        let done = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done, "Erreur : {:?}", done.error);
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);
        assert_eq!(telemetry.chapter_calls.load(Ordering::Acquire), 3);
        assert_eq!(
            service.get_episode(ep_id).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );
    }

    #[test]
    fn hand_edited_script_is_preserved_in_full_pipeline_and_synth_only_rewritten_by_generate_script()
    {
        let env = TestEnv::new("preserve_script");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Édition manuelle".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        add_text_source(&service, project.id, "Source", "Source initiale.");
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        let manual_text = "Ma phrase écrite manuellement à ne jamais écraser.";
        let manual_script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Titre manuel".into(),
            summary: "Résumé manuel".into(),
            chapters: vec![Chapter {
                title: "Chapitre manuel".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: manual_text.into(),
                    tone: "sincère".into(),
                    pan: 0.0,
                }],
            }],
        };
        service.save_episode_script(ep_id, &manual_script).unwrap();

        // FullPipeline ne doit PAS appeler TextEngine ni écraser le script manuel !
        let job = service.start_full_pipeline(project.id, Some(ep_id)).unwrap();
        let done = service
            .wait_for_job(job.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 0);
        assert_eq!(telemetry.chapter_calls.load(Ordering::Acquire), 0);
        assert_eq!(
            telemetry.synth_texts.lock().unwrap().as_slice(),
            &[manual_text.to_string()]
        );
        let ep_after = service.get_episode(ep_id).unwrap().unwrap();
        assert!(ep_after.script_json.as_deref().unwrap().contains(manual_text));

        // Demande explicite GenerateScript : réécrit bien le script.
        let gen_job = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        let gen_done = service
            .wait_for_job(gen_job.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(gen_done.status, JobStatus::Done);
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);
        let ep_rewritten = service.get_episode(ep_id).unwrap().unwrap();
        assert!(!ep_rewritten.script_json.as_deref().unwrap().contains(manual_text));
    }

    #[test]
    fn regenerate_single_line_persists_new_seed_across_subsequent_productions() {
        let env = TestEnv::new("regen_line");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Refaire Réplique".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Test Regen".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Première phrase.".into(),
                        tone: String::new(),
                        pan: 0.0,
                    },
                    Cue::Silence { seconds: 0.5 }, // vérifie la correspondance cue_idx -> line_idx
                    Cue::Line {
                        speaker: "guest".into(),
                        text: "Deuxième phrase à refaire.".into(),
                        tone: String::new(),
                        pan: 0.0,
                    },
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Troisième phrase.".into(),
                        tone: String::new(),
                        pan: 0.0,
                    },
                ],
            }],
        };
        service.save_episode_script(ep_id, &script).unwrap();

        // 1. Production initiale : les 3 répliques sont synthétisées.
        let j1 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        assert_eq!(
            service
                .wait_for_job(j1.id, Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Done
        );
        assert_eq!(telemetry.synth_texts.lock().unwrap().len(), 3);
        let initial_seeds = telemetry.synth_seeds.lock().unwrap().clone();

        // 2. Refaire uniquement la 2e réplique (chapter 0, cue_idx 2 à cause du Silence).
        let j2 = service.regenerate_line(project.id, ep_id, 0, 2).unwrap();
        let done2 = service
            .wait_for_job(j2.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done2.status, JobStatus::Done, "Erreur : {:?}", done2.error);
        let texts_after = telemetry.synth_texts.lock().unwrap().clone();
        assert_eq!(texts_after.len(), 4, "Une seule réplique doit être resynthétisée");
        assert_eq!(texts_after[3], "Deuxième phrase à refaire.");
        let new_seed = *telemetry.synth_seeds.lock().unwrap().last().unwrap();
        assert!(
            !initial_seeds.contains(&new_seed),
            "La nouvelle graine doit différer de la graine initiale"
        );

        // 3. Production ultérieure : la graine persistée survit (0 resynthèse, 100 % cache hit).
        let j3 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        let done3 = service
            .wait_for_job(j3.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done3.status, JobStatus::Done);
        assert_eq!(
            telemetry.synth_texts.lock().unwrap().len(),
            4,
            "La graine persistée doit survivre et éviter toute resynthèse lors d'une production suivante"
        );
    }

    #[test]
    fn windows_filename_sanitization_handles_forbidden_reserved_dots_and_length() {
        assert_eq!(
            sanitize_windows_component("A:B/C\\D*E?F\"G<H>I|J", 80, "Fallback"),
            "A B C D E F G H I J"
        );
        assert_eq!(sanitize_windows_component("CON", 80, "Fallback"), "_CON");
        assert_eq!(sanitize_windows_component("nul.txt", 80, "Fallback"), "_nul.txt");
        assert_eq!(sanitize_windows_component("Com1", 80, "Fallback"), "_Com1");
        assert_eq!(sanitize_windows_component("LPT9", 80, "Fallback"), "_LPT9");
        assert_eq!(
            sanitize_windows_component("Titre avec points...  ", 80, "Fallback"),
            "Titre avec points"
        );
        assert_eq!(sanitize_windows_component("   ...   ", 80, "Episode"), "Episode");

        let long = format!("{}.", "a".repeat(150));
        let truncated = sanitize_windows_component(&long, 40, "Episode");
        assert!(truncated.chars().count() <= 40);
        assert!(!truncated.ends_with('.'));
        assert!(!truncated.ends_with(' '));

        assert_eq!(
            episode_base_stem(3, "L'histoire: Partie 1?"),
            "03 - L'histoire Partie 1"
        );
    }

    #[test]
    fn never_overwrites_foreign_file_and_atomically_replaces_own_file() {
        let env = TestEnv::new("foreign_file");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Mon Projet".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Premier Épisode".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Bonjour.".into(),
                    tone: String::new(),
                    pan: 0.0,
                }],
            }],
        };
        service.save_episode_script(ep_id, &script).unwrap();

        // Crée un fichier étranger exactement à l'emplacement cible par défaut.
        let project_dir = env.output_root.join("Mon Projet");
        fs::create_dir_all(&project_dir).unwrap();
        let foreign_mp3 = project_dir.join("01 - Premier Épisode.mp3");
        fs::write(&foreign_mp3, b"FICHIER_ETRANGER_INTACT").unwrap();

        // 1re production : ne touche PAS au fichier étranger, crée « (2) ».
        let j1 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        let done1 = service
            .wait_for_job(j1.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done1.status, JobStatus::Done, "Erreur : {:?}", done1.error);
        assert_eq!(fs::read(&foreign_mp3).unwrap(), b"FICHIER_ETRANGER_INTACT");

        let ep1 = service.get_episode(ep_id).unwrap().unwrap();
        let own_path = PathBuf::from(ep1.audio_path.as_deref().unwrap());
        assert_ne!(own_path, foreign_mp3);
        assert!(own_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("(2).mp3"));
        assert!(own_path.is_file());

        // 2e production du même épisode : remplace SON PROPRE fichier « (2) » de façon atomique
        // sans créer « (3) » ni toucher au fichier étranger.
        let j2 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        let done2 = service
            .wait_for_job(j2.id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(done2.status, JobStatus::Done);
        assert_eq!(fs::read(&foreign_mp3).unwrap(), b"FICHIER_ETRANGER_INTACT");
        let ep2 = service.get_episode(ep_id).unwrap().unwrap();
        assert_eq!(PathBuf::from(ep2.audio_path.as_deref().unwrap()), own_path);
        assert!(!project_dir.join("01 - Premier Épisode (3).mp3").exists());

        // Nouveau titre : l'ancienne version du Studio disparaît, le fichier étranger reste.
        let renamed = EpisodeScript { title: "Nouveau titre".into(), ..script };
        service.save_episode_script(ep_id, &renamed).unwrap();
        let j3 = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        service.wait_for_job(j3.id, Duration::from_secs(10)).unwrap();
        assert!(project_dir.join("01 - Nouveau titre.mp3").is_file());
        assert!(!own_path.exists());
        assert!(!transcript_path_for_audio(&own_path).exists());
        assert!(!chapters_path_for_audio(&own_path).exists());
        assert_eq!(fs::read(&foreign_mp3).unwrap(), b"FICHIER_ETRANGER_INTACT");
    }

    /// Bout en bout réel : série de deux épisodes d'une minute, pause puis reprise.
    /// Données dans `PODVAULT_TEST_OUT`, moteur de voix dans `PODVAULT_VOICE_PYTHON`.
    #[test]
    #[ignore = "Appels réels à agy et à la carte graphique, plusieurs minutes"]
    fn real_end_to_end_series_with_pause_and_resume() {
        let dir = PathBuf::from(std::env::var_os("PODVAULT_TEST_OUT").expect("PODVAULT_TEST_OUT"));
        let prefs = Preferences {
            studio_output_dir: Some(dir.join("sortie").to_string_lossy().to_string()),
            ..Preferences::default()
        };
        let paths = StudioPipelinePaths::for_data_dir(&dir);
        drop(Database::open(&paths.db_path).unwrap());
        let service = StudioService::new_production(paths, &prefs).unwrap();
        let settings = ProjectSettings {
            target_minutes: 1,
            episode_count: 2,
            ..ProjectSettings::default()
        };
        let project = service
            .create_project("Les abeilles".into(), String::new(), settings)
            .unwrap();
        let source = crate::studio::sources::from_pasted_text(
            "Les abeilles",
            "Une colonie d'abeilles domestiques compte une reine, des ouvrières et des faux-bourdons. \
             Les ouvrières changent de tâche avec l'âge : nettoyage, soin des larves, construction, \
             garde, puis butinage. Pour indiquer une source de nourriture, la butineuse danse sur les \
             rayons : l'angle de la danse donne la direction par rapport au soleil, sa durée la \
             distance. En butinant, les abeilles transportent du pollen et participent à la \
             reproduction de nombreuses plantes à fleurs.",
        )
        .unwrap();
        service.insert_prepared_source(project.id, source).unwrap();
        let start = Instant::now();
        let job = service.start_full_pipeline(project.id, None).unwrap();
        let (mut paused, mut last) = (false, String::new());
        let done = loop {
            std::thread::sleep(Duration::from_millis(300));
            let j = service.get_job(job.id).unwrap().unwrap();
            let line = format!("{:?} {} {}/{}", j.status, j.current_step, j.progress_done, j.progress_total);
            if line != last {
                println!("{:>4}s {line}", start.elapsed().as_secs());
                last = line;
            }
            match j.status {
                JobStatus::Running if !paused && j.current_step.contains("Synthèse") => {
                    std::thread::sleep(Duration::from_secs(4));
                    paused = service.pause_job(job.id).unwrap();
                }
                JobStatus::Paused => {
                    assert!(service.resume_job(job.id).unwrap());
                }
                JobStatus::Done | JobStatus::Failed | JobStatus::Cancelled => break j,
                _ => {}
            }
            assert!(start.elapsed() < Duration::from_secs(1500), "trop long");
        };
        assert_eq!(done.status, JobStatus::Done, "{:?}", done.error);
        assert!(paused);
        for ep in service.list_episodes(project.id).unwrap() {
            let audio = PathBuf::from(ep.audio_path.unwrap());
            println!("{} | {} | {:?}", audio.display(), ep.title, read_episode_chapters(&audio));
            assert!(audio.is_file() && transcript_path_for_audio(&audio).is_file());
            assert_eq!(ep.status, StudioEpisodeStatus::Ready);
            assert!(ep.library_episode_id.is_some());
        }
    }

    #[test]
    fn plan_reused_across_jobs_and_invalidated_when_sources_or_relevant_settings_change() {
        let env = TestEnv::new("plan_invalidation");
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Invalidation".into(), String::new(), sample_settings(1, 2))
            .unwrap();
        add_text_source(&service, project.id, "Doc 1", "Contenu initial.");
        let eps = service.list_episodes(project.id).unwrap();

        // 1. Écriture ép. 1 -> plan généré (1 appel)
        let j1 = service
            .start_generate_script(project.id, Some(eps[0].id))
            .unwrap();
        assert_eq!(
            service
                .wait_for_job(j1.id, Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Done
        );
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 1);

        // 2. Changement de voice_quality (n'influence pas le plan) + écriture ép. 2 -> plan RÉUTILISÉ !
        let mut settings = project.settings.clone();
        settings.voice_quality = VoiceQuality::High;
        service
            .update_project(project.id, project.title.clone(), project.description.clone(), settings.clone())
            .unwrap();
        let j2 = service
            .start_generate_script(project.id, Some(eps[1].id))
            .unwrap();
        assert_eq!(
            service
                .wait_for_job(j2.id, Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Done
        );
        assert_eq!(
            telemetry.plan_calls.load(Ordering::Acquire),
            1,
            "Le plan durable doit être partagé entre les tâches du projet"
        );

        // 3. Ajout d'une nouvelle source -> plan INVALIDÉ et régénéré !
        add_text_source(&service, project.id, "Doc 2", "Nouvelle source majeure.");
        let j3 = service
            .start_generate_script(project.id, Some(eps[0].id))
            .unwrap();
        assert_eq!(
            service
                .wait_for_job(j3.id, Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Done
        );
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 2);

        // 4. Changement de mode (influence le plan) -> plan INVALIDÉ et régénéré !
        settings.mode = Mode::Debate;
        service
            .update_project(project.id, project.title.clone(), project.description.clone(), settings)
            .unwrap();
        let j4 = service
            .start_generate_script(project.id, Some(eps[1].id))
            .unwrap();
        assert_eq!(
            service
                .wait_for_job(j4.id, Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Done
        );
        assert_eq!(telemetry.plan_calls.load(Ordering::Acquire), 3);
    }

    #[test]
    fn missing_voice_engine_preserves_script_and_missing_agy_gives_clear_guidance() {
        let env = TestEnv::new("missing_engines");
        let telemetry = Arc::new(SharedTelemetry::default());

        let mut text_behavior = MockTextBehavior::new(Arc::clone(&telemetry), 1);
        text_behavior.engine_error_override = Some(EngineError::NotAuthenticated);
        let text_behavior = Arc::new(text_behavior);

        let tf: TextEngineFactory = Arc::new(move || {
            Ok(Box::new(MockTextEngine {
                behavior: Arc::clone(&text_behavior),
            }))
        });
        let vf: VoiceEngineFactory = Arc::new(|| {
            Err(VoiceError::NotInstalled(format!(
                "{VOICE_NOT_INSTALLED_MARKER} : installez le moteur de voix local."
            )))
        });
        let pipeline = StudioPipeline::new(env.paths.clone(), Arc::clone(&env.runtime), tf, vf);
        let service = env.build_service(pipeline);

        let project = service
            .create_project("Erreurs claires".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        add_text_source(&service, project.id, "Source", "Contenu.");
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;

        // 1. agy non connecté -> message clair avec « agy login »
        let j_agy = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        let failed_agy = service
            .wait_for_job(j_agy.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(failed_agy.status, JobStatus::Failed);
        assert!(failed_agy.error.as_deref().unwrap_or("").contains("agy login"));

        // 2. Sauvegarde d'un script puis lancement audio sans moteur installé -> message + script conservé
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Script précieux".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Ne pas perdre ce script.".into(),
                    tone: String::new(),
                    pan: 0.0,
                }],
            }],
        };
        service.save_episode_script(ep_id, &script).unwrap();

        let j_voice = service.start_synthesize_audio(project.id, Some(ep_id)).unwrap();
        let failed_voice = service
            .wait_for_job(j_voice.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(failed_voice.status, JobStatus::Failed);
        assert!(is_voice_not_installed_error(
            failed_voice.error.as_deref().unwrap_or("")
        ));
        let ep_after = service.get_episode(ep_id).unwrap().unwrap();
        assert!(
            ep_after
                .script_json
                .as_deref()
                .unwrap_or("")
                .contains("Ne pas perdre ce script."),
            "Le script ne doit jamais être perdu si le moteur vocal manque"
        );
    }

    #[test]
    fn restart_recovers_all_stuck_episode_statuses_cleanly() {
        let env = TestEnv::new("restart_statuses");
        let existing_mp3 = env.output_root.join("existing.mp3");
        write_minimal_valid_mp3(&existing_mp3, 5);

        let (ep_draft, ep_script_1, ep_script_2, ep_ready) = {
            let store = StudioStore::open(&env.paths.db_path).unwrap();
            let pid = store
                .insert_project(&Project {
                    id: 0,
                    title: "Reprise statuts".into(),
                    description: String::new(),
                    settings: sample_settings(1, 4),
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            let dummy_script = Some(r#"{"version":1,"title":"T","summary":"","chapters":[]}"#.to_string());

            let e1 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id: pid,
                    episode_number: 1,
                    title: "E1".into(),
                    status: StudioEpisodeStatus::Scripting,
                    script_json: None,
                    audio_path: None,
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            let e2 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id: pid,
                    episode_number: 2,
                    title: "E2".into(),
                    status: StudioEpisodeStatus::Scripting,
                    script_json: dummy_script.clone(),
                    audio_path: None,
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            let e3 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id: pid,
                    episode_number: 3,
                    title: "E3".into(),
                    status: StudioEpisodeStatus::Synthesizing,
                    script_json: dummy_script.clone(),
                    audio_path: None,
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            let e4 = store
                .insert_episode(&StudioEpisode {
                    id: 0,
                    project_id: pid,
                    episode_number: 4,
                    title: "E4".into(),
                    status: StudioEpisodeStatus::Synthesizing,
                    script_json: dummy_script,
                    audio_path: Some(existing_mp3.to_string_lossy().to_string()),
                    library_episode_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            (e1, e2, e3, e4)
        };

        // Simule le redémarrage de l'application via un nouveau StudioService.
        let telemetry = Arc::new(SharedTelemetry::default());
        let pipeline = make_pipeline(
            &env,
            Arc::new(MockTextBehavior::new(Arc::clone(&telemetry), 1)),
            Arc::new(MockVoiceBehavior::new(Arc::clone(&telemetry))),
        );
        let service = env.build_service(pipeline);

        assert_eq!(
            service.get_episode(ep_draft).unwrap().unwrap().status,
            StudioEpisodeStatus::Draft
        );
        assert_eq!(
            service.get_episode(ep_script_1).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );
        assert_eq!(
            service.get_episode(ep_script_2).unwrap().unwrap().status,
            StudioEpisodeStatus::ScriptReady
        );
        assert_eq!(
            service.get_episode(ep_ready).unwrap().unwrap().status,
            StudioEpisodeStatus::Ready
        );
    }

    #[test]
    fn cover_png_is_deterministic_per_project_and_differs_across_projects() {
        let a1 = generate_project_cover_png("Histoire du Rail").unwrap();
        let a2 = generate_project_cover_png("  histoire du rail ").unwrap();
        let b = generate_project_cover_png("Astronomie Moderne").unwrap();
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert!(a1.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
    }

    #[test]
    fn throttled_progress_caps_writes_to_at_most_4_per_second_and_flushes_final() {
        let env = TestEnv::new("progress_throttle");
        let write_count = Arc::new(AtomicUsize::new(0));
        let wc = Arc::clone(&write_count);

        struct BurstExec {
            writes: Arc<AtomicUsize>,
        }
        impl JobExecutor for BurstExec {
            fn execute(&self, _job: &Job, ctx: &JobContext<'_>) -> Result<(), JobAbort> {
                let mut prog = ThrottledProgress::new(ctx, PROGRESS_MIN_INTERVAL);
                let mut prev_updated = 0u32;
                for i in 0..50u32 {
                    prog.report(format!("Étape {i}"), i, 50);
                    let cur = ctx
                        .store()
                        .get_job(ctx.job_id())
                        .unwrap()
                        .unwrap()
                        .progress_done;
                    if i == 0 || cur != prev_updated {
                        self.writes.fetch_add(1, Ordering::AcqRel);
                        prev_updated = cur;
                    }
                }
                prog.flush();
                Ok(())
            }
        }

        let service = StudioService::new(
            env.paths.db_path.clone(),
            BurstExec { writes: wc },
        )
        .unwrap();
        let project = service
            .create_project("Throttle".into(), String::new(), sample_settings(1, 1))
            .unwrap();
        let ep_id = service.list_episodes(project.id).unwrap()[0].id;
        let job = service.start_generate_script(project.id, Some(ep_id)).unwrap();
        let done = service
            .wait_for_job(job.id, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.status, JobStatus::Done);
        // 50 appels instantanés -> une seule écriture avant flush (<= 4/s), puis flush final à 49/50.
        assert!(
            write_count.load(Ordering::Acquire) <= 2,
            "Trop d'écritures en base : {}",
            write_count.load(Ordering::Acquire)
        );
        assert_eq!(done.progress_done, 49);
        assert_eq!(done.progress_total, 50);
    }
}
