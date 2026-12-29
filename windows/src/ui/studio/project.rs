use crate::model::Episode;
use crate::studio::model::{
    ChapterTimestamp, EpisodeSummary, Job, JobKind, JobStatus, Project, SourceSummary,
    StudioEpisodeStatus,
};
use crate::studio::pipeline;
use crate::studio::service::{SourceInput, VoiceEngineState};
use crate::theme::Palette;
use crate::ui::studio::form::source_kind_label;
use crate::ui::studio::presets::{format_number_fr, STUDIO_PRIVACY_NOTICE};
use crate::ui::studio::{error_badge_colors, warning_badge_colors, StudioAction};
use crate::ui::widgets::{accent_button, card_frame, format_duration_ms, pill_badge};
use egui::{Color32, CornerRadius, Margin, ProgressBar, RichText, ScrollArea, Stroke, Ui};
use std::collections::{HashMap, HashSet};

pub fn episode_status_badge(
    status: StudioEpisodeStatus,
    p: Palette,
) -> (&'static str, Color32, Color32) {
    let (err_bg, err_fg) = error_badge_colors(p);
    match status {
        StudioEpisodeStatus::Draft => ("Brouillon", p.surface_variant, p.on_surface_variant),
        StudioEpisodeStatus::Scripting => ("Écriture…", p.primary_container, p.on_primary_container),
        StudioEpisodeStatus::ScriptReady => {
            ("Script prêt", p.primary_container, p.on_primary_container)
        }
        StudioEpisodeStatus::Synthesizing => ("Audio…", p.primary_container, p.on_primary_container),
        StudioEpisodeStatus::Ready => ("Prêt", p.primary_container, p.on_primary_container),
        StudioEpisodeStatus::Failed => ("Échec", err_bg, err_fg),
    }
}

pub fn job_status_badge(status: JobStatus, p: Palette) -> (&'static str, Color32, Color32) {
    let (err_bg, err_fg) = error_badge_colors(p);
    let (warn_bg, warn_fg) = warning_badge_colors(p);
    match status {
        JobStatus::Queued => ("En attente", p.surface_variant, p.on_surface_variant),
        JobStatus::Running => ("En cours", p.primary_container, p.on_primary_container),
        JobStatus::Paused => ("En pause", warn_bg, warn_fg),
        JobStatus::Done => ("Terminé", p.primary_container, p.on_primary_container),
        JobStatus::Failed => ("Échec", err_bg, err_fg),
        JobStatus::Cancelled => ("Annulé", p.surface_variant, p.on_surface_variant),
    }
}

pub fn job_kind_label(kind: JobKind) -> &'static str {
    match kind {
        JobKind::AnalyzeSources => "Analyse des sources",
        JobKind::GenerateOutline => "Plan de la série",
        JobKind::GenerateScript => "Écriture du script",
        JobKind::SynthesizeAudio => "Production audio",
        JobKind::MixAudio => "Mixage",
        JobKind::FullPipeline => "Production complète",
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_project_detail(
    ui: &mut Ui,
    p: Palette,
    project: &Project,
    sources: &[SourceSummary],
    episodes: &[EpisodeSummary],
    jobs: &[Job],
    chapters_by_episode: &HashMap<i64, Vec<ChapterTimestamp>>,
    voice_state: &VoiceEngineState,
    library_episodes: &[Episode],
    imports_in_flight: usize,
    deleting_this_project: bool,
    actions: &mut Vec<StudioAction>,
) {
    let library_ids: HashSet<i64> = library_episodes.iter().map(|e| e.id).collect();
    let has_active_job = jobs
        .iter()
        .any(|j| matches!(j.status, JobStatus::Running | JobStatus::Queued));
    let has_open_project_job = jobs
        .iter()
        .any(|j| j.episode_id.is_none() && !j.status.is_terminal());

    // Glisser-déposer de fichiers directement sur la fiche projet
    let dropped_files = ui.ctx().input(|i| i.raw.dropped_files.clone());
    for file in dropped_files {
        if let Some(path) = file.path {
            actions.push(StudioAction::AddSource {
                project_id: Some(project.id),
                input: SourceInput::File(path),
            });
        }
    }

    // Barre supérieure
    ui.horizontal_wrapped(|ui| {
        if ui.button("◀ Projets").clicked() {
            actions.push(StudioAction::OpenList);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(!deleting_this_project, egui::Button::new("🗑 Supprimer"))
                .on_hover_text("Supprimer le projet Studio (vos fichiers audio sont conservés)")
                .clicked()
            {
                actions.push(StudioAction::RequestDeleteProject {
                    project_id: project.id,
                    title: project.title.clone(),
                    has_active_job,
                });
            }
            if ui.button("✏ Réglages et sources").clicked() {
                actions.push(StudioAction::OpenEditProject(project.id));
            }
        });
    });

    ui.add_space(6.0);

    ScrollArea::vertical()
        .id_salt(("studio_project_detail", project.id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Carte résumé du projet
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.heading(RichText::new(&project.title).size(22.0).strong());
                if !project.description.trim().is_empty() {
                    ui.label(
                        RichText::new(&project.description)
                            .color(p.on_surface_variant)
                            .size(13.0),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    pill_badge(
                        ui,
                        p.primary_container,
                        p.on_primary_container,
                        project.settings.mode.label(),
                    );
                    let dur_label = if project.settings.is_series() {
                        format!(
                            "{} épisodes · {} min chacun",
                            project.settings.episode_count, project.settings.target_minutes
                        )
                    } else {
                        format!("Épisode seul · {} min", project.settings.target_minutes)
                    };
                    pill_badge(ui, p.surface_variant, p.on_surface_variant, &dur_label);
                    pill_badge(
                        ui,
                        p.surface_variant,
                        p.on_surface_variant,
                        &format!("Habillage : {}", project.settings.sound_level.label()),
                    );
                    pill_badge(
                        ui,
                        p.surface_variant,
                        p.on_surface_variant,
                        &format!("Qualité : {}", project.settings.voice_quality.label()),
                    );
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("ℹ  {STUDIO_PRIVACY_NOTICE}"))
                        .size(11.5)
                        .color(p.on_surface_variant),
                );
            });

            ui.add_space(10.0);

            // Sources du projet
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Sources ({})", sources.len()))
                            .size(15.5)
                            .strong(),
                    );
                    if imports_in_flight > 0 {
                        ui.spinner();
                        ui.label(
                            RichText::new("Import en cours…")
                                .size(12.0)
                                .color(p.accent),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Gérer les sources").clicked() {
                            actions.push(StudioAction::OpenEditProject(project.id));
                        }
                        if ui.button("📁 + Fichier").clicked() {
                            actions.push(StudioAction::PickSourceFiles(Some(project.id)));
                        }
                    });
                });
                if sources.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Aucune source ajoutée. Cliquez sur « + Fichier », « Gérer les sources » ou glissez-déposez un fichier ici.",
                        )
                        .size(12.5)
                        .color(p.on_surface_variant),
                    );
                } else {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for src in sources {
                            pill_badge(
                                ui,
                                p.surface_container,
                                p.on_surface,
                                &format!(
                                    "{} : {} ({} car.)",
                                    source_kind_label(src.kind),
                                    src.title,
                                    format_number_fr(src.content_chars)
                                ),
                            );
                        }
                    });
                }
            });

            // Tâches au niveau du projet (si existantes)
            if let Some(proj_job) = jobs.iter().find(|j| j.episode_id.is_none()) {
                ui.add_space(10.0);
                card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("Tâche du projet").size(15.0).strong());
                    ui.add_space(4.0);
                    render_job_block(ui, p, proj_job, voice_state, actions);
                });
            }

            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Épisodes ({})", episodes.len()))
                        .size(18.0)
                        .strong(),
                );
                if episodes.len() > 1 {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let any_open = has_open_project_job || has_active_job;
                        if ui
                            .add_enabled(
                                !any_open,
                                egui::Button::new("⚡ Produire toute la série"),
                            )
                            .clicked()
                        {
                            actions.push(StudioAction::StartFullPipeline {
                                project_id: project.id,
                                episode_id: None,
                            });
                        }
                        if ui
                            .add_enabled(
                                !any_open,
                                egui::Button::new("✏ Écrire tous les scripts"),
                            )
                            .clicked()
                        {
                            actions.push(StudioAction::StartGenerateScript {
                                project_id: project.id,
                                episode_id: None,
                            });
                        }
                    });
                }
            });
            ui.add_space(6.0);

            if episodes.is_empty() {
                card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new("Aucun épisode dans ce projet.")
                            .color(p.on_surface_variant),
                    );
                });
            }

            for ep in episodes {
                let latest_job = jobs.iter().find(|j| j.episode_id == Some(ep.id));
                let has_open_job = has_open_project_job
                    || jobs
                        .iter()
                        .any(|j| j.episode_id == Some(ep.id) && !j.status.is_terminal());
                let in_library_id = ep
                    .library_episode_id
                    .filter(|lib_id| library_ids.contains(lib_id));
                let has_script = ep.has_script;

                card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());

                    // Ligne titre + statut
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Épisode {}", ep.episode_number))
                                .color(p.accent)
                                .strong()
                                .size(13.0),
                        );
                        ui.label(RichText::new(&ep.title).strong().size(15.5));
                        let (lbl, bg, fg) = episode_status_badge(ep.status, p);
                        pill_badge(ui, bg, fg, lbl);

                        if let Some(lib_id) = in_library_id {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if accent_button(ui, p, "▶ Écouter").clicked() {
                                        actions.push(StudioAction::PlayLibraryEpisode {
                                            episode_id: lib_id,
                                            position_ms: None,
                                        });
                                    }
                                },
                            );
                        }
                    });

                    // Bloc d'état de la dernière tâche de cet épisode
                    if let Some(job) = latest_job {
                        ui.add_space(6.0);
                        render_job_block(ui, p, job, voice_state, actions);
                    }

                    // Chapitres cliquables d'un épisode prêt
                    if ep.status == StudioEpisodeStatus::Ready {
                        if let (Some(lib_id), Some(chapters)) =
                            (in_library_id, chapters_by_episode.get(&ep.id))
                        {
                            if !chapters.is_empty() {
                                ui.add_space(6.0);
                                egui::Frame::new()
                                    .fill(p.surface_container)
                                    .stroke(Stroke::new(1.0_f32, p.outline.linear_multiply(0.35)))
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.label(
                                            RichText::new(format!("Chapitres ({})", chapters.len()))
                                                .strong()
                                                .size(12.5)
                                                .color(p.on_surface_variant),
                                        );
                                        ui.add_space(3.0);
                                        for ch in chapters {
                                            ui.horizontal(|ui| {
                                                let ts = format_duration_ms(ch.start_ms);
                                                if ui
                                                    .small_button(format!("▶ {ts}"))
                                                    .on_hover_text(format!(
                                                        "Lire à partir de « {} » ({ts})",
                                                        ch.title
                                                    ))
                                                    .clicked()
                                                {
                                                    actions.push(
                                                        StudioAction::PlayLibraryEpisode {
                                                            episode_id: lib_id,
                                                            position_ms: Some(ch.start_ms),
                                                        },
                                                    );
                                                }
                                                let title_lbl = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{}. {}",
                                                            ch.index + 1,
                                                            ch.title
                                                        ))
                                                        .size(12.5),
                                                    )
                                                    .truncate()
                                                    .sense(egui::Sense::click()),
                                                );
                                                if title_lbl.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if title_lbl.clicked() {
                                                    actions.push(
                                                        StudioAction::PlayLibraryEpisode {
                                                            episode_id: lib_id,
                                                            position_ms: Some(ch.start_ms),
                                                        },
                                                    );
                                                }
                                            });
                                        }
                                    });
                            }
                        }
                    }

                    ui.add_space(8.0);

                    // Actions de production & édition sur l'épisode
                    ui.horizontal_wrapped(|ui| {
                        let launch_tip = if has_open_job {
                            "Une tâche non terminée existe déjà pour cet épisode."
                        } else {
                            "Lancer cette étape pour cet épisode"
                        };

                        if ui
                            .add_enabled(!has_open_job, egui::Button::new("✏ Écrire le script"))
                            .on_hover_text(launch_tip)
                            .clicked()
                        {
                            actions.push(StudioAction::StartGenerateScript {
                                project_id: project.id,
                                episode_id: Some(ep.id),
                            });
                        }

                        if ui.button("📖 Éditer le script").clicked() {
                            actions.push(StudioAction::OpenScriptEditor {
                                project_id: project.id,
                                episode_id: ep.id,
                            });
                        }

                        let audio_enabled = !has_open_job && has_script;
                        let audio_tip = if !has_script {
                            "Rédigez ou générez d'abord un script pour produire l'audio."
                        } else {
                            launch_tip
                        };
                        if ui
                            .add_enabled(audio_enabled, egui::Button::new("🎤 Produire l'audio"))
                            .on_hover_text(audio_tip)
                            .clicked()
                        {
                            actions.push(StudioAction::StartSynthesizeAudio {
                                project_id: project.id,
                                episode_id: Some(ep.id),
                            });
                        }

                        if ui
                            .add_enabled(!has_open_job, egui::Button::new("⚡ Tout lancer"))
                            .on_hover_text(launch_tip)
                            .clicked()
                        {
                            actions.push(StudioAction::StartFullPipeline {
                                project_id: project.id,
                                episode_id: Some(ep.id),
                            });
                        }
                    });
                });
                ui.add_space(8.0);
            }

            ui.add_space(16.0);
        });
}

fn render_job_block(
    ui: &mut Ui,
    p: Palette,
    job: &Job,
    voice_state: &VoiceEngineState,
    actions: &mut Vec<StudioAction>,
) {
    egui::Frame::new()
        .fill(p.surface_container)
        .stroke(Stroke::new(1.0_f32, p.outline.linear_multiply(0.4)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (lbl, bg, fg) = job_status_badge(job.status, p);
                pill_badge(ui, bg, fg, lbl);
                ui.label(RichText::new(job_kind_label(job.kind)).strong().size(13.0));
                if !job.current_step.trim().is_empty() {
                    ui.label(
                        RichText::new(format!("· {}", job.current_step))
                            .size(12.5)
                            .color(p.on_surface_variant),
                    );
                }
            });

            if job.progress_total > 0 || matches!(job.status, JobStatus::Running | JobStatus::Paused)
            {
                ui.add_space(6.0);
                let frac = if job.progress_total > 0 {
                    (job.progress_done as f32 / job.progress_total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let bar_text = if job.progress_total > 0 {
                    format!(
                        "{} / {} ({:.0} %)",
                        job.progress_done,
                        job.progress_total,
                        frac * 100.0
                    )
                } else if job.status == JobStatus::Running {
                    "Traitement en cours…".to_string()
                } else {
                    "En pause".to_string()
                };
                ui.add(
                    ProgressBar::new(frac)
                        .fill(p.accent)
                        .desired_height(8.0),
                );
                ui.label(
                    RichText::new(bar_text)
                        .size(11.5)
                        .color(p.on_surface_variant),
                );
            }

            if let Some(err) = &job.error {
                if !err.trim().is_empty() {
                    ui.add_space(6.0);
                    let (err_bg, err_fg) = error_badge_colors(p);
                    egui::Frame::new()
                        .fill(err_bg)
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(RichText::new(err).color(err_fg).size(12.0));
                        });
                }
            }

            // Boutons de contrôle de la tâche
            let has_controls = matches!(
                job.status,
                JobStatus::Queued | JobStatus::Running | JobStatus::Paused | JobStatus::Failed
            );
            if has_controls {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    match job.status {
                        JobStatus::Running | JobStatus::Queued => {
                            if ui.button("⏸ Mettre en pause").clicked() {
                                actions.push(StudioAction::PauseJob(job.id));
                            }
                            if ui.button("✖ Annuler").clicked() {
                                actions.push(StudioAction::CancelJob(job.id));
                            }
                        }
                        JobStatus::Paused => {
                            if accent_button(ui, p, "▶ Reprendre").clicked() {
                                actions.push(StudioAction::ResumeJob(job.id));
                            }
                            if ui.button("✖ Annuler").clicked() {
                                actions.push(StudioAction::CancelJob(job.id));
                            }
                        }
                        JobStatus::Failed => {
                            let voice_missing = job
                                .error
                                .as_deref()
                                .is_some_and(pipeline::is_voice_not_installed_error)
                                && !matches!(
                                    voice_state,
                                    VoiceEngineState::Ready { .. }
                                        | VoiceEngineState::Installing { .. }
                                );
                            if voice_missing {
                                if accent_button(ui, p, "⬇ Installer le moteur de voix").clicked() {
                                    actions.push(StudioAction::RequestInstallVoiceEngine);
                                }
                            }
                            if accent_button(ui, p, "↻ Relancer").clicked() {
                                actions.push(StudioAction::RetryJob(job.id));
                            }
                        }
                        JobStatus::Done | JobStatus::Cancelled => {}
                    }
                });
            }
        });
}
