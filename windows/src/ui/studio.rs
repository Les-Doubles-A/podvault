pub mod editor;
mod form;
pub mod presets;
mod project;
mod settings;

pub use settings::render_studio_audio_and_voice_card;

use crate::model::{Episode, Preferences};
use crate::studio::model::{EpisodeSummary, Job, JobStatus, Project, Source, StudioEpisodeStatus};
use crate::studio::script::EpisodeScript;
use crate::studio::service::{SourceInput, StudioSnapshot, VoiceEngineState};
use crate::studio::voice;
use crate::theme::Palette;
use crate::ui::studio::editor::{render_script_editor, ScriptEditorState};
use crate::ui::studio::form::{render_project_form, ProjectFormState};
use crate::ui::studio::presets::STUDIO_PRIVACY_NOTICE;
use crate::ui::studio::project::{job_status_badge, render_project_detail};
use crate::ui::studio::settings::render_voice_engine_row;
use crate::ui::widgets::{accent_button, card_frame, pill_badge};
use egui::{Color32, CornerRadius, Margin, ProgressBar, RichText, ScrollArea, Stroke, Ui};
use std::sync::mpsc;
use std::time::Instant;

pub fn error_badge_colors(p: Palette) -> (Color32, Color32) {
    if p.background.r() > 128 {
        (Color32::from_rgb(0xFD, 0xE7, 0xE9), p.error)
    } else {
        (Color32::from_rgb(0x5A, 0x1F, 0x1F), p.error)
    }
}

pub fn warning_badge_colors(p: Palette) -> (Color32, Color32) {
    if p.background.r() > 128 {
        (
            Color32::from_rgb(0xFF, 0xF3, 0xD6),
            Color32::from_rgb(0x7A, 0x4B, 0x00),
        )
    } else {
        (
            Color32::from_rgb(0x63, 0x43, 0x12),
            Color32::from_rgb(0xFF, 0xDF, 0x99),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioView {
    List,
    CreateOrEdit,
    Detail(i64),
    ScriptEditor,
    AudioSettings,
}

#[derive(Debug, Clone)]
pub enum StudioAction {
    OpenList,
    OpenNewProject,
    OpenEditProject(i64),
    OpenProject(i64),
    OpenAudioSettings,
    OpenScriptEditor {
        project_id: i64,
        episode_id: i64,
    },
    SubmitProjectForm,
    PickSourceFiles(Option<i64>),
    AddSource {
        project_id: Option<i64>,
        input: SourceInput,
    },
    DeleteSource(i64),
    RequestDeleteProject {
        project_id: i64,
        title: String,
        has_active_job: bool,
    },
    ConfirmDeleteProject(i64),
    ConfirmGenerateScript {
        project_id: i64,
        episode_id: Option<i64>,
    },
    StartGenerateScript {
        project_id: i64,
        episode_id: Option<i64>,
    },
    StartSynthesizeAudio {
        project_id: i64,
        episode_id: Option<i64>,
    },
    StartFullPipeline {
        project_id: i64,
        episode_id: Option<i64>,
    },
    RegenerateLine {
        project_id: i64,
        episode_id: i64,
        chapter_idx: usize,
        cue_idx: usize,
    },
    PauseJob(i64),
    ResumeJob(i64),
    CancelJob(i64),
    RetryJob(i64),
    SaveScript {
        episode_id: i64,
        script: EpisodeScript,
    },
    PlayLibraryEpisode {
        episode_id: i64,
        position_ms: Option<i64>,
    },
    SetStudioVolumes {
        voice: f32,
        sfx: f32,
        music: f32,
    },
    PickStudioOutputDir,
    ResetStudioOutputDir,
    ClearStudioAudioCache,
    RequestInstallVoiceEngine,
    ConfirmInstallVoiceEngine,
    CancelInstallVoiceEngine,
}

pub struct DeleteProjectModal {
    pub project_id: i64,
    pub title: String,
    pub has_active_job: bool,
}

pub struct StudioUiState {
    pub view: StudioView,
    pub snapshot: StudioSnapshot,
    pub form: ProjectFormState,
    pub editor: Option<ScriptEditorState>,
    pub delete_modal: Option<DeleteProjectModal>,
    pub voice_install_confirm_open: bool,
    /// Réécriture demandée alors qu'un script existe déjà : (projet, épisode ou tous).
    pub rewrite_confirm: Option<(i64, Option<i64>)>,
    pub audio_cache_bytes: u64,
    pub agy_available: bool,
    pub pending_source_rxs: Vec<(Option<i64>, mpsc::Receiver<Result<Source, String>>)>,
    pub pending_delete: Option<(i64, mpsc::Receiver<Result<i64, String>>)>,
    pub last_refresh: Instant,
}

impl Default for StudioUiState {
    fn default() -> Self {
        Self {
            view: StudioView::List,
            snapshot: StudioSnapshot::default(),
            form: ProjectFormState::new_project(),
            editor: None,
            delete_modal: None,
            voice_install_confirm_open: false,
            rewrite_confirm: None,
            audio_cache_bytes: 0,
            agy_available: false,
            pending_source_rxs: Vec::new(),
            pending_delete: None,
            last_refresh: Instant::now(),
        }
    }
}

impl StudioUiState {
    /// Vrai si l'écriture demandée remplacerait au moins un script existant.
    pub fn would_replace_script(&self, project_id: i64, episode_id: Option<i64>) -> bool {
        self.snapshot
            .episodes_by_project
            .get(&project_id)
            .is_some_and(|eps| {
                eps.iter()
                    .any(|e| e.has_script && episode_id.is_none_or(|id| id == e.id))
            })
    }

    pub fn has_async_operations(&self) -> bool {
        !self.pending_source_rxs.is_empty() || self.pending_delete.is_some()
    }
}

pub fn form_new_project() -> ProjectFormState {
    ProjectFormState::new_project()
}

pub fn form_from_project(project: &Project) -> ProjectFormState {
    ProjectFormState::from_existing(project)
}

#[allow(clippy::too_many_arguments)]
pub fn render_studio_screen(
    ui: &mut Ui,
    p: Palette,
    state: &mut StudioUiState,
    studio_error: Option<&str>,
    voice_state: &VoiceEngineState,
    studio_busy: bool,
    prefs: &Preferences,
    library_episodes: &[Episode],
    actions: &mut Vec<StudioAction>,
) {
    if let Some(err) = studio_error {
        ui.heading(RichText::new("Studio").size(26.0).strong());
        ui.add_space(10.0);
        card_frame(p).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new("Le module Studio n'a pas pu démarrer")
                    .size(17.0)
                    .strong()
                    .color(p.error),
            );
            ui.add_space(6.0);
            ui.label(RichText::new(err).color(p.on_surface_variant));
            ui.add_space(6.0);
            ui.label(
                RichText::new("Le reste de votre bibliothèque PodVault reste entièrement utilisable.")
                    .size(12.5)
                    .color(p.on_surface_variant),
            );
        });
        return;
    }

    match state.view.clone() {
        StudioView::List => render_projects_list(ui, p, state, voice_state, actions),
        StudioView::CreateOrEdit => {
            let persisted = state
                .form
                .editing_project_id
                .and_then(|pid| state.snapshot.sources_by_project.get(&pid))
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            render_project_form(
                ui,
                p,
                &mut state.form,
                persisted,
                state.pending_source_rxs.len(),
                actions,
            );
        }
        StudioView::Detail(pid) => {
            if let Some(proj) = state.snapshot.projects.iter().find(|x| x.id == pid) {
                let srcs = state
                    .snapshot
                    .sources_by_project
                    .get(&pid)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let eps = state
                    .snapshot
                    .episodes_by_project
                    .get(&pid)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let jobs = state
                    .snapshot
                    .jobs_by_project
                    .get(&pid)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let deleting_this = state
                    .pending_delete
                    .as_ref()
                    .map(|(del_id, _)| *del_id == pid)
                    .unwrap_or(false);
                render_project_detail(
                    ui,
                    p,
                    proj,
                    srcs,
                    eps,
                    jobs,
                    &state.snapshot.chapters_by_episode,
                    voice_state,
                    library_episodes,
                    state.pending_source_rxs.len(),
                    deleting_this,
                    actions,
                );
            } else {
                state.view = StudioView::List;
            }
        }
        StudioView::ScriptEditor => {
            if let Some(ed) = state.editor.as_mut() {
                let participants = state
                    .snapshot
                    .projects
                    .iter()
                    .find(|proj| proj.id == ed.project_id)
                    .map(|proj| proj.settings.participants.as_slice())
                    .unwrap_or(&[]);
                let ep_busy = state
                    .snapshot
                    .jobs_by_project
                    .get(&ed.project_id)
                    .map(|jobs| {
                        jobs.iter().any(|j| {
                            j.episode_id == Some(ed.episode_id)
                                && matches!(j.status, JobStatus::Running | JobStatus::Queued)
                        })
                    })
                    .unwrap_or(false);
                render_script_editor(ui, p, ed, participants, ep_busy, actions);
            } else {
                state.view = StudioView::List;
            }
        }
        StudioView::AudioSettings => {
            ui.horizontal_wrapped(|ui| {
                if ui.button("◀ Projets").clicked() {
                    actions.push(StudioAction::OpenList);
                }
                ui.heading(RichText::new("Réglages audio du Studio").size(24.0).strong());
            });
            ui.add_space(10.0);
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let outcome = render_studio_audio_and_voice_card(
                    ui,
                    p,
                    prefs,
                    voice_state,
                    state.agy_available,
                    state.audio_cache_bytes,
                    studio_busy,
                );
                if let Some((voice, sfx, music)) = outcome.new_volumes {
                    actions.push(StudioAction::SetStudioVolumes { voice, sfx, music });
                }
                if outcome.pick_output_dir {
                    actions.push(StudioAction::PickStudioOutputDir);
                }
                if outcome.reset_output_dir {
                    actions.push(StudioAction::ResetStudioOutputDir);
                }
                if outcome.clear_audio_cache {
                    actions.push(StudioAction::ClearStudioAudioCache);
                }
                if outcome.request_install_voice {
                    actions.push(StudioAction::RequestInstallVoiceEngine);
                }
                if outcome.cancel_install_voice {
                    actions.push(StudioAction::CancelInstallVoiceEngine);
                }
                ui.add_space(16.0);
            });
        }
    }
}

fn render_projects_list(
    ui: &mut Ui,
    p: Palette,
    state: &StudioUiState,
    voice_state: &VoiceEngineState,
    actions: &mut Vec<StudioAction>,
) {
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.heading(RichText::new("Studio").size(26.0).strong());
        if !state.snapshot.projects.is_empty() {
            ui.label(
                RichText::new(format!("· {} projet(s)", state.snapshot.projects.len()))
                    .color(p.on_surface_variant),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if accent_button(ui, p, "+ Nouveau podcast").clicked() {
                actions.push(StudioAction::OpenNewProject);
            }
            if ui.button("⚙ Réglages audio & voix").clicked() {
                actions.push(StudioAction::OpenAudioSettings);
            }
        });
    });

    if state.pending_delete.is_some() {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("Annulation des tâches actives et suppression du projet en cours…")
                    .color(p.accent)
                    .size(12.5),
            );
        });
    }

    ui.add_space(10.0);

    if state.snapshot.projects.is_empty() {
        card_frame(p).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new("Créez votre premier podcast avec Studio")
                        .size(20.0)
                        .strong()
                        .color(p.accent),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Importez vos documents, pages web ou notes, choisissez un format et vos intervenants,\n\
                         modifiez le script librement, puis générez l'audio directement sur votre PC.",
                    )
                    .color(p.on_surface_variant),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(STUDIO_PRIVACY_NOTICE)
                        .size(11.5)
                        .color(p.on_surface_variant),
                );
                ui.add_space(16.0);
                if accent_button(ui, p, "🎤 Nouveau podcast").clicked() {
                    actions.push(StudioAction::OpenNewProject);
                }
                ui.add_space(18.0);
            });
        });

        ui.add_space(10.0);
        render_compact_voice_banner(ui, p, voice_state, actions);
        return;
    }

    ScrollArea::vertical()
        .id_salt("studio_projects_list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for proj in &state.snapshot.projects {
                let eps = state
                    .snapshot
                    .episodes_by_project
                    .get(&proj.id)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let jobs = state
                    .snapshot
                    .jobs_by_project
                    .get(&proj.id)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                render_project_card(ui, p, proj, eps, jobs, actions);
                ui.add_space(8.0);
            }

            ui.add_space(6.0);
            render_compact_voice_banner(ui, p, voice_state, actions);
            ui.add_space(14.0);
        });
}

fn render_project_card(
    ui: &mut Ui,
    p: Palette,
    project: &Project,
    episodes: &[EpisodeSummary],
    jobs: &[Job],
    actions: &mut Vec<StudioAction>,
) {
    let summary = summarize_project_state(episodes, jobs, p);
    let has_active_job = jobs
        .iter()
        .any(|j| matches!(j.status, JobStatus::Running | JobStatus::Queued));

    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&project.title).size(16.0).strong());
            pill_badge(
                ui,
                p.primary_container,
                p.on_primary_container,
                project.settings.mode.label(),
            );
            pill_badge(ui, summary.badge_bg, summary.badge_fg, summary.badge_label);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("🗑")
                    .on_hover_text("Supprimer le projet (les fichiers audio sont conservés)")
                    .clicked()
                {
                    actions.push(StudioAction::RequestDeleteProject {
                        project_id: project.id,
                        title: project.title.clone(),
                        has_active_job,
                    });
                }
                if ui.button("Réglages").clicked() {
                    actions.push(StudioAction::OpenEditProject(project.id));
                }
                if accent_button(ui, p, "Ouvrir").clicked() {
                    actions.push(StudioAction::OpenProject(project.id));
                }
            });
        });

        ui.add_space(4.0);
        let ep_count = episodes.len().max(project.settings.episode_count as usize);
        let dur_info = if ep_count > 1 {
            format!(
                "{ep_count} épisodes · {} min par épisode",
                project.settings.target_minutes
            )
        } else {
            format!("1 épisode · {} min", project.settings.target_minutes)
        };
        ui.label(
            RichText::new(format!(
                "{dur_info} · {} participant(s) · Qualité {}",
                project.settings.participants.len(),
                project.settings.voice_quality.label()
            ))
            .size(12.0)
            .color(p.on_surface_variant),
        );

        if let Some((frac, label)) = summary.progress {
            ui.add_space(6.0);
            ui.add(
                ProgressBar::new(frac)
                    .fill(p.accent)
                    .desired_height(8.0),
            );
            ui.label(RichText::new(label).size(11.5).color(p.on_surface_variant));
        }
    });
}

struct ProjectStateSummary {
    badge_label: &'static str,
    badge_bg: Color32,
    badge_fg: Color32,
    progress: Option<(f32, String)>,
}

fn summarize_project_state(
    episodes: &[EpisodeSummary],
    jobs: &[Job],
    p: Palette,
) -> ProjectStateSummary {
    if let Some(active) = jobs
        .iter()
        .find(|j| matches!(j.status, JobStatus::Running | JobStatus::Queued | JobStatus::Paused))
    {
        let (lbl, bg, fg) = job_status_badge(active.status, p);
        let frac = if active.progress_total > 0 {
            (active.progress_done as f32 / active.progress_total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let text = if !active.current_step.trim().is_empty() && active.progress_total > 0 {
            format!(
                "{} ({}/{})",
                active.current_step, active.progress_done, active.progress_total
            )
        } else if !active.current_step.trim().is_empty() {
            active.current_step.clone()
        } else {
            lbl.to_string()
        };
        return ProjectStateSummary {
            badge_label: lbl,
            badge_bg: bg,
            badge_fg: fg,
            progress: Some((frac, text)),
        };
    }

    if jobs.iter().any(|j| j.status == JobStatus::Failed)
        || episodes.iter().any(|e| e.status == StudioEpisodeStatus::Failed)
    {
        let (bg, fg) = error_badge_colors(p);
        return ProjectStateSummary {
            badge_label: "Échec",
            badge_bg: bg,
            badge_fg: fg,
            progress: None,
        };
    }

    let total = episodes.len();
    let ready = episodes
        .iter()
        .filter(|e| e.status == StudioEpisodeStatus::Ready)
        .count();
    let scripted = episodes
        .iter()
        .filter(|e| {
            matches!(
                e.status,
                StudioEpisodeStatus::ScriptReady | StudioEpisodeStatus::Ready
            )
        })
        .count();

    if total > 0 && ready == total {
        ProjectStateSummary {
            badge_label: "Prêt",
            badge_bg: p.primary_container,
            badge_fg: p.on_primary_container,
            progress: Some((1.0, format!("{ready}/{total} épisode(s) prêt(s)"))),
        }
    } else if ready > 0 {
        ProjectStateSummary {
            badge_label: "En cours",
            badge_bg: p.primary_container,
            badge_fg: p.on_primary_container,
            progress: Some((
                ready as f32 / total as f32,
                format!("{ready}/{total} épisode(s) prêt(s)"),
            )),
        }
    } else if scripted > 0 {
        ProjectStateSummary {
            badge_label: "Script prêt",
            badge_bg: p.primary_container,
            badge_fg: p.on_primary_container,
            progress: Some((
                (scripted as f32 / total.max(1) as f32) * 0.5,
                format!("{scripted}/{total} script(s) prêt(s)"),
            )),
        }
    } else {
        ProjectStateSummary {
            badge_label: "Brouillon",
            badge_bg: p.surface_variant,
            badge_fg: p.on_surface_variant,
            progress: None,
        }
    }
}

fn render_compact_voice_banner(
    ui: &mut Ui,
    p: Palette,
    voice_state: &VoiceEngineState,
    actions: &mut Vec<StudioAction>,
) {
    let mut request_install = false;
    let mut cancel_install = false;
    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        render_voice_engine_row(
            ui,
            p,
            voice_state,
            || {
                request_install = true;
            },
            || {
                cancel_install = true;
            },
        );
    });
    if request_install {
        actions.push(StudioAction::RequestInstallVoiceEngine);
    }
    if cancel_install {
        actions.push(StudioAction::CancelInstallVoiceEngine);
    }
}

/// Fenêtres modales Studio : confirmation de suppression de projet et avertissement script non enregistré.
pub fn render_studio_modals(
    ctx: &egui::Context,
    p: Palette,
    state: &mut StudioUiState,
    actions: &mut Vec<StudioAction>,
) {
    // 1. Confirmation de suppression de projet
    if let Some(modal) = state.delete_modal.take() {
        let mut keep_open = true;
        let mut confirmed = false;

        egui::Window::new("Supprimer le projet Studio")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(
                    RichText::new(format!("Voulez-vous supprimer le projet « {} » ?", modal.title))
                        .strong()
                        .size(14.5),
                );
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(p.surface_container)
                    .stroke(Stroke::new(1.0_f32, p.accent.linear_multiply(0.6)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(
                                "Les fichiers audio déjà générés et les épisodes présents dans votre bibliothèque sont conservés.",
                            )
                            .size(12.5),
                        );
                    });
                if modal.has_active_job {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "Une tâche est active pour ce projet : elle sera d'abord annulée proprement avant la suppression.",
                        )
                        .size(12.0)
                        .color(p.error),
                    );
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let (del_bg, del_fg) = error_badge_colors(p);
                    let del_btn = egui::Button::new(
                        RichText::new("Supprimer le projet").color(del_fg).strong(),
                    )
                    .fill(del_bg)
                    .corner_radius(CornerRadius::same(8));
                    if ui.add(del_btn).clicked() {
                        confirmed = true;
                        keep_open = false;
                    }
                    if ui.button("Annuler").clicked() {
                        keep_open = false;
                    }
                });
            });

        if confirmed {
            actions.push(StudioAction::ConfirmDeleteProject(modal.project_id));
        } else if keep_open {
            state.delete_modal = Some(modal);
        }
    }

    // 2. Avertissement de modifications non enregistrées dans l'éditeur de script
    if let Some(ed) = state.editor.as_mut() {
        if ed.confirm_leave_open {
            let mut keep_open = true;
            let mut save_and_leave = false;
            let mut discard_and_leave = false;

            egui::Window::new("Modifications non enregistrées")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_max_width(400.0);
                    ui.label("Vous avez des modifications non enregistrées dans ce script.");
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        if accent_button(ui, p, "Enregistrer et quitter").clicked() {
                            save_and_leave = true;
                            keep_open = false;
                        }
                        if ui.button("Quitter sans enregistrer").clicked() {
                            discard_and_leave = true;
                            keep_open = false;
                        }
                        if ui.button("Annuler").clicked() {
                            keep_open = false;
                        }
                    });
                });

            ed.confirm_leave_open = keep_open;
            if save_and_leave {
                actions.push(StudioAction::SaveScript {
                    episode_id: ed.episode_id,
                    script: ed.draft.clone(),
                });
                actions.push(StudioAction::OpenProject(ed.project_id));
            } else if discard_and_leave {
                let pid = ed.project_id;
                ed.revert();
                actions.push(StudioAction::OpenProject(pid));
            }
        }
    }

    // Confirmation avant de remplacer un script existant (peut-être retouché à la main)
    if let Some((project_id, episode_id)) = state.rewrite_confirm {
        egui::Window::new("Remplacer le script ?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(if episode_id.is_some() {
                    "Cet épisode a déjà un script. Une nouvelle écriture le remplacera, avec vos modifications."
                } else {
                    "Des épisodes ont déjà un script. Une nouvelle écriture les remplacera tous, avec vos modifications."
                });
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if accent_button(ui, p, "Réécrire").clicked() {
                        actions.push(StudioAction::ConfirmGenerateScript { project_id, episode_id });
                        state.rewrite_confirm = None;
                    }
                    if ui.button("Garder le script").clicked() {
                        state.rewrite_confirm = None;
                    }
                });
            });
    }

    // 3. Confirmation avant installation du moteur de voix (taille annoncée AVANT)
    if state.voice_install_confirm_open {
        let mut keep_open = true;
        let mut confirmed = false;
        let estimate = voice::install_size_estimate();

        egui::Window::new("Installer le moteur de voix local")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(460.0);
                ui.label(
                    RichText::new("Téléchargement et installation locale requis")
                        .strong()
                        .size(15.0),
                );
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(p.surface_container)
                    .stroke(Stroke::new(1.0_f32, p.accent.linear_multiply(0.7)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&estimate.summary_fr).size(12.5));
                    });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Nécessite une carte graphique NVIDIA compatible CUDA (au moins 5 Go de VRAM libre) \
                         et l'outil « uv ». L'installation se déroule en arrière-plan et peut être annulée à tout moment.",
                    )
                    .size(12.0)
                    .color(p.on_surface_variant),
                );
                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    let gb = estimate.initial_install_total_gb_tenths as f32 / 10.0;
                    if accent_button(ui, p, &format!("Confirmer et installer (~{gb:.1} Go)"))
                        .clicked()
                    {
                        confirmed = true;
                        keep_open = false;
                    }
                    if ui.button("Annuler").clicked() {
                        keep_open = false;
                    }
                });
            });

        state.voice_install_confirm_open = keep_open;
        if confirmed {
            actions.push(StudioAction::ConfirmInstallVoiceEngine);
        }
    }
}
