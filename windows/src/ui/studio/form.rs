use crate::studio::model::{
    Mode, Participant, Project, ProjectSettings, SoundLevel, Source, SourceKind, SourceSummary,
    VoiceQuality, MAX_EPISODE_COUNT, MAX_PARTICIPANTS, MAX_TARGET_MINUTES, MIN_PARTICIPANTS,
    MIN_TARGET_MINUTES,
};
use crate::studio::service::SourceInput;
use crate::theme::Palette;
use crate::ui::studio::presets::{
    compute_factor_per_audio_minute, default_participants_for_mode, default_tone_for_mode,
    estimate_compute_minutes, format_estimated_minutes, format_number_fr, mode_description,
    mode_icon, next_participant_id, DURATION_PRESETS, STUDIO_PRIVACY_NOTICE,
    TOPIC_UNSOURCED_WARNING, VOICE_QUALITY_CHOICES,
};
use crate::ui::studio::{error_badge_colors, StudioAction};
use crate::ui::widgets::{accent_button, card_frame, pill_badge};
use egui::{CornerRadius, Margin, RichText, ScrollArea, Stroke, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTab {
    File,
    Url,
    Text,
    Topic,
}

#[derive(Debug, Clone)]
pub struct ProjectFormState {
    pub editing_project_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub settings: ProjectSettings,
    pub participants_customized: bool,
    pub tone_customized: bool,
    pub validation_error: Option<String>,

    // Ajout de sources
    pub source_tab: SourceTab,
    pub url_input: String,
    pub paste_title: String,
    pub paste_content: String,
    pub topic_input: String,
    pub topic_context: String,
    /// Sources extraites en fil de fond avant la création effective du projet.
    pub staged_sources: Vec<Source>,
}

impl Default for ProjectFormState {
    fn default() -> Self {
        Self::new_project()
    }
}

impl ProjectFormState {
    pub fn new_project() -> Self {
        let mode = Mode::DeepDive;
        let settings = ProjectSettings {
            mode,
            target_minutes: 10,
            participants: default_participants_for_mode(mode),
            episode_count: 1,
            tone: default_tone_for_mode(mode).to_string(),
            audience: "grand public curieux".to_string(),
            language: "fr".to_string(),
            extra_instructions: String::new(),
            sound_level: SoundLevel::Light,
            voice_quality: VoiceQuality::Standard,
        };
        Self {
            editing_project_id: None,
            title: String::new(),
            description: String::new(),
            settings,
            participants_customized: false,
            tone_customized: false,
            validation_error: None,
            source_tab: SourceTab::File,
            url_input: String::new(),
            paste_title: String::new(),
            paste_content: String::new(),
            topic_input: String::new(),
            topic_context: String::new(),
            staged_sources: Vec::new(),
        }
    }

    pub fn from_existing(project: &Project) -> Self {
        let mut settings = project.settings.clone();
        if settings.voice_quality == VoiceQuality::Draft {
            settings.voice_quality = VoiceQuality::Standard;
        }
        Self {
            editing_project_id: Some(project.id),
            title: project.title.clone(),
            description: project.description.clone(),
            settings,
            participants_customized: true,
            tone_customized: true,
            validation_error: None,
            source_tab: SourceTab::File,
            url_input: String::new(),
            paste_title: String::new(),
            paste_content: String::new(),
            topic_input: String::new(),
            topic_context: String::new(),
            staged_sources: Vec::new(),
        }
    }
}

pub fn source_kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Pdf => "PDF",
        SourceKind::Docx => "DOCX",
        SourceKind::TextFile => "Fichier texte",
        SourceKind::Web => "Web",
        SourceKind::Text => "Texte collé",
        SourceKind::Topic => "Sujet",
    }
}

pub fn render_project_form(
    ui: &mut Ui,
    p: Palette,
    form: &mut ProjectFormState,
    persisted_sources: &[SourceSummary],
    imports_in_flight: usize,
    actions: &mut Vec<StudioAction>,
) {
    let is_edit = form.editing_project_id.is_some();

    // En-tête
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(if is_edit { "◀ Projet" } else { "◀ Projets" })
            .clicked()
        {
            if let Some(pid) = form.editing_project_id {
                actions.push(StudioAction::OpenProject(pid));
            } else {
                actions.push(StudioAction::OpenList);
            }
        }
        ui.heading(
            RichText::new(if is_edit {
                "Réglages du projet"
            } else {
                "Nouveau podcast"
            })
            .size(24.0)
            .strong(),
        );
    });
    ui.add_space(6.0);

    // Mention transparente obligatoire sur l'envoi des sources et la synthèse locale
    egui::Frame::new()
        .fill(p.surface_container)
        .stroke(Stroke::new(1.0_f32, p.accent.linear_multiply(0.75)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(format!("ℹ  {STUDIO_PRIVACY_NOTICE}"))
                    .size(12.5)
                    .color(p.on_surface),
            );
        });
    ui.add_space(8.0);

    if let Some(err) = &form.validation_error {
        let (err_bg, err_fg) = error_badge_colors(p);
        egui::Frame::new()
            .fill(err_bg)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new(err).color(err_fg).strong());
            });
        ui.add_space(8.0);
    }

    // Glisser-déposer de fichiers sur la fenêtre pendant l'édition du formulaire
    let dropped_files = ui.ctx().input(|i| i.raw.dropped_files.clone());
    let hovering_files = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    for file in dropped_files {
        if let Some(path) = file.path {
            actions.push(StudioAction::AddSource {
                project_id: form.editing_project_id,
                input: SourceInput::File(path),
            });
        }
    }

    ScrollArea::vertical()
        .id_salt(("studio_project_form", form.editing_project_id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Identité du projet
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Informations générales").size(16.0).strong());
                ui.add_space(6.0);
                ui.label(RichText::new("Titre du podcast *").size(12.5).color(p.on_surface_variant));
                ui.add(
                    egui::TextEdit::singleline(&mut form.title)
                        .hint_text("Ex. : Les coulisses de l'énergie solaire")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Description (optionnelle)")
                        .size(12.5)
                        .color(p.on_surface_variant),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut form.description)
                        .desired_rows(2)
                        .hint_text("Un résumé court pour retrouver facilement ce projet…")
                        .desired_width(ui.available_width()),
                );
            });

            ui.add_space(10.0);

            // 2. Sources
            render_sources_card(
                ui,
                p,
                form,
                persisted_sources,
                imports_in_flight,
                hovering_files,
                actions,
            );

            ui.add_space(10.0);

            // 3. Mode (6 cartes avec une phrase d'explication)
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Mode de podcast").size(16.0).strong());
                ui.add_space(6.0);

                let gap = 8.0;
                let avail = (ui.available_width() - 4.0).max(240.0);
                let cols = if avail >= 760.0 { 3 } else { 2 };
                let card_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).floor();

                for row in Mode::ALL.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &mode in row {
                            let selected = form.settings.mode == mode;
                            let fill = if selected {
                                p.primary_container
                            } else {
                                p.surface_container
                            };
                            let stroke = if selected {
                                Stroke::new(1.5_f32, p.accent)
                            } else {
                                Stroke::new(1.0_f32, p.outline.linear_multiply(0.45))
                            };
                            let title_color = if selected {
                                p.on_primary_container
                            } else {
                                p.on_surface
                            };
                            let desc_color = if selected {
                                p.on_primary_container.linear_multiply(0.9)
                            } else {
                                p.on_surface_variant
                            };

                            let frame = egui::Frame::new()
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                    ui.set_width((card_w - 24.0).max(110.0));
                                    ui.set_min_height(66.0);
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  {}",
                                            mode_icon(mode),
                                            mode.label()
                                        ))
                                        .strong()
                                        .size(14.0)
                                        .color(title_color),
                                    );
                                    ui.add_space(3.0);
                                    ui.label(
                                        RichText::new(mode_description(mode))
                                            .size(11.5)
                                            .color(desc_color),
                                    );
                                    });
                                });

                            let resp = ui.interact(
                                frame.response.rect,
                                ui.id().with(("studio_mode_card", mode.as_str())),
                                egui::Sense::click(),
                            );
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() && form.settings.mode != mode {
                                form.settings.mode = mode;
                                if !form.participants_customized {
                                    form.settings.participants =
                                        default_participants_for_mode(mode);
                                }
                                if !form.tone_customized {
                                    form.settings.tone = default_tone_for_mode(mode).to_string();
                                }
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });

            ui.add_space(10.0);

            // 4. Durée et format (épisode seul ou série)
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Durée et format").size(16.0).strong());
                ui.add_space(6.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Durée cible :").strong());
                    for mins in DURATION_PRESETS {
                        if ui
                            .selectable_label(
                                form.settings.target_minutes == mins,
                                format!("{mins} min"),
                            )
                            .clicked()
                        {
                            form.settings.target_minutes = mins;
                        }
                    }
                    ui.label(RichText::new("Libre :").color(p.on_surface_variant));
                    ui.add(
                        egui::DragValue::new(&mut form.settings.target_minutes)
                            .range(MIN_TARGET_MINUTES..=MAX_TARGET_MINUTES)
                            .suffix(" min"),
                    );
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Format :").strong());
                    let is_series = form.settings.episode_count > 1;
                    if ui.selectable_label(!is_series, "Épisode seul").clicked() {
                        form.settings.episode_count = 1;
                    }
                    if ui
                        .selectable_label(is_series, "Série (2 à 12 épisodes)")
                        .clicked()
                        && form.settings.episode_count < 2
                    {
                        form.settings.episode_count = 3;
                    }
                    if form.settings.episode_count > 1 {
                        ui.add(
                            egui::Slider::new(
                                &mut form.settings.episode_count,
                                2..=MAX_EPISODE_COUNT,
                            )
                            .suffix(" épisodes"),
                        );
                    }
                });
            });

            ui.add_space(10.0);

            // 5. Participants (1 à 4)
            render_participants_card(ui, p, form);

            ui.add_space(10.0);

            // 6. Style éditorial (ton, public, langue, consigne libre)
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Style et consignes").size(16.0).strong());
                ui.add_space(6.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Ton :").strong());
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut form.settings.tone)
                                .hint_text("Ex. : naturel, pédagogique, incisif…")
                                .desired_width(220.0),
                        )
                        .changed()
                    {
                        form.tone_customized = true;
                    }
                    ui.label(RichText::new("Public :").strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut form.settings.audience)
                            .hint_text("Ex. : grand public curieux, étudiants…")
                            .desired_width(210.0),
                    );
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Langue :").strong());
                    for (code, label) in [
                        ("fr", "Français"),
                        ("en", "Anglais"),
                        ("es", "Espagnol"),
                        ("de", "Allemand"),
                    ] {
                        if ui
                            .selectable_label(form.settings.language == code, label)
                            .clicked()
                        {
                            form.settings.language = code.to_string();
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut form.settings.language)
                            .desired_width(64.0)
                            .hint_text("fr"),
                    );
                });

                ui.add_space(6.0);
                ui.label(
                    RichText::new("Consigne libre (optionnelle)")
                        .size(12.5)
                        .color(p.on_surface_variant),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut form.settings.extra_instructions)
                        .desired_rows(2)
                        .hint_text(
                            "Ex. : insistez sur les exemples concrets, évitez le jargon technique…",
                        )
                        .desired_width(ui.available_width()),
                );
            });

            ui.add_space(10.0);

            // 7. Habillage sonore, qualité vocale (Standard/Haute uniquement) et estimation
            card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Habillage sonore et qualité").size(16.0).strong());
                ui.add_space(6.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Habillage sonore :").strong());
                    for level in SoundLevel::ALL {
                        if ui
                            .selectable_label(form.settings.sound_level == level, level.label())
                            .clicked()
                        {
                            form.settings.sound_level = level;
                        }
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Qualité des voix :").strong());
                    for quality in VOICE_QUALITY_CHOICES {
                        if ui
                            .selectable_label(
                                form.settings.voice_quality == quality,
                                quality.label(),
                            )
                            .clicked()
                        {
                            form.settings.voice_quality = quality;
                        }
                    }
                });

                ui.add_space(8.0);
                let factor = compute_factor_per_audio_minute(form.settings.voice_quality);
                let per_ep = estimate_compute_minutes(
                    form.settings.target_minutes,
                    1,
                    form.settings.voice_quality,
                );
                let total = estimate_compute_minutes(
                    form.settings.target_minutes,
                    form.settings.episode_count,
                    form.settings.voice_quality,
                );
                egui::Frame::new()
                    .fill(p.surface_container)
                    .stroke(Stroke::new(1.0_f32, p.outline.linear_multiply(0.45)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let summary = if form.settings.episode_count > 1 {
                            format!(
                                "⏱ Estimation indicative du temps de calcul : {} par épisode · {} au total pour {} épisodes.",
                                format_estimated_minutes(per_ep),
                                format_estimated_minutes(total),
                                form.settings.episode_count
                            )
                        } else {
                            format!(
                                "⏱ Estimation indicative du temps de calcul : {} pour {} min d'audio.",
                                format_estimated_minutes(per_ep),
                                form.settings.target_minutes
                            )
                        };
                        ui.label(RichText::new(summary).strong().size(13.0).color(p.accent));
                        ui.label(
                            RichText::new(format!(
                                "Ordre de grandeur ({} : ~{:.1} min de calcul par minute d'audio) — estimation variable selon votre PC.",
                                form.settings.voice_quality.label(),
                                factor
                            ))
                            .size(11.5)
                            .color(p.on_surface_variant),
                        );
                    });
            });

            ui.add_space(12.0);

            // Boutons finaux
            ui.horizontal(|ui| {
                let primary_label = if is_edit {
                    "Enregistrer les réglages"
                } else {
                    "Créer le podcast"
                };
                if accent_button(ui, p, primary_label).clicked() {
                    if form.title.trim().is_empty() {
                        form.validation_error =
                            Some("Veuillez saisir un titre pour votre projet.".to_string());
                    } else if let Err(msg) = form.settings.validate() {
                        form.validation_error = Some(msg);
                    } else {
                        form.validation_error = None;
                        actions.push(StudioAction::SubmitProjectForm);
                    }
                }
                if ui.button("Annuler").clicked() {
                    if let Some(pid) = form.editing_project_id {
                        actions.push(StudioAction::OpenProject(pid));
                    } else {
                        actions.push(StudioAction::OpenList);
                    }
                }
            });

            ui.add_space(18.0);
        });
}

fn render_sources_card(
    ui: &mut Ui,
    p: Palette,
    form: &mut ProjectFormState,
    persisted_sources: &[SourceSummary],
    imports_in_flight: usize,
    hovering_files: bool,
    actions: &mut Vec<StudioAction>,
) {
    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Sources").size(16.0).strong());
            let count = if form.editing_project_id.is_some() {
                persisted_sources.len()
            } else {
                form.staged_sources.len()
            };
            pill_badge(
                ui,
                p.surface_variant,
                p.on_surface_variant,
                &format!("{count} source(s)"),
            );
            if imports_in_flight > 0 {
                ui.spinner();
                ui.label(
                    RichText::new("Import en cours…")
                        .size(12.0)
                        .color(p.accent),
                );
            }
        });
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (SourceTab::File, "📄 Fichier"),
                (SourceTab::Url, "🌐 URL"),
                (SourceTab::Text, "📋 Texte collé"),
                (SourceTab::Topic, "💡 Sujet simple"),
            ] {
                if ui.selectable_label(form.source_tab == tab, label).clicked() {
                    form.source_tab = tab;
                }
            }
        });
        ui.add_space(6.0);

        match form.source_tab {
            SourceTab::File => {
                let drop_stroke = if hovering_files {
                    Stroke::new(2.0_f32, p.accent)
                } else {
                    Stroke::new(1.0_f32, p.outline.linear_multiply(0.55))
                };
                egui::Frame::new()
                    .fill(p.surface_container)
                    .stroke(drop_stroke)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            if accent_button(ui, p, "📁 Choisir un ou plusieurs fichiers…")
                                .clicked()
                            {
                                actions.push(StudioAction::PickSourceFiles(
                                    form.editing_project_id,
                                ));
                            }
                            ui.label(
                                RichText::new(if hovering_files {
                                    "Relâchez vos fichiers ici pour les importer."
                                } else {
                                    "Ou glissez-déposez vos fichiers TXT, MD, PDF ou DOCX dans cette fenêtre."
                                })
                                .size(12.0)
                                .color(if hovering_files {
                                    p.accent
                                } else {
                                    p.on_surface_variant
                                }),
                            );
                        });
                    });
            }
            SourceTab::Url => {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut form.url_input)
                            .hint_text("https://exemple.fr/article")
                            .desired_width((ui.available_width() - 140.0).max(180.0)),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (accent_button(ui, p, "Importer l'URL").clicked() || enter)
                        && !form.url_input.trim().is_empty()
                    {
                        let url = form.url_input.trim().to_string();
                        form.url_input.clear();
                        actions.push(StudioAction::AddSource {
                            project_id: form.editing_project_id,
                            input: SourceInput::Url(url),
                        });
                    }
                });
            }
            SourceTab::Text => {
                ui.add(
                    egui::TextEdit::singleline(&mut form.paste_title)
                        .hint_text("Titre de la note (optionnel)")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut form.paste_content)
                        .desired_rows(3)
                        .hint_text("Collez ici votre texte, vos notes ou un extrait d'article…")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(4.0);
                if accent_button(ui, p, "Ajouter le texte").clicked()
                    && !form.paste_content.trim().is_empty()
                {
                    let title = form.paste_title.trim().to_string();
                    let text = std::mem::take(&mut form.paste_content);
                    form.paste_title.clear();
                    actions.push(StudioAction::AddSource {
                        project_id: form.editing_project_id,
                        input: SourceInput::PastedText { title, text },
                    });
                }
            }
            SourceTab::Topic => {
                egui::Frame::new()
                    .fill(p.surface_container)
                    .stroke(Stroke::new(1.0_f32, egui::Color32::from_rgb(0xD4, 0x9B, 0x35)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new(format!("⚠  {TOPIC_UNSOURCED_WARNING}"))
                                .size(12.0)
                                .color(p.on_surface),
                        );
                    });
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut form.topic_input)
                        .hint_text("Ex. : L'histoire des phares en mer")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut form.topic_context)
                        .desired_rows(2)
                        .hint_text("Précisions ou angle souhaité (optionnel)…")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(4.0);
                if accent_button(ui, p, "Ajouter le sujet").clicked()
                    && !form.topic_input.trim().is_empty()
                {
                    let topic = std::mem::take(&mut form.topic_input);
                    let extra = std::mem::take(&mut form.topic_context);
                    let extra_context = (!extra.trim().is_empty()).then_some(extra);
                    actions.push(StudioAction::AddSource {
                        project_id: form.editing_project_id,
                        input: SourceInput::Topic {
                            topic,
                            extra_context,
                        },
                    });
                }
            }
        }

        // Liste des sources ajoutées
        let is_edit = form.editing_project_id.is_some();
        let has_sources = if is_edit {
            !persisted_sources.is_empty()
        } else {
            !form.staged_sources.is_empty()
        };

        if has_sources {
            ui.add_space(8.0);
            if is_edit {
                for src in persisted_sources {
                    render_source_row(ui, p, src.kind, &src.title, src.content_chars, || {
                        actions.push(StudioAction::DeleteSource(src.id));
                    });
                }
            } else {
                let mut remove_idx: Option<usize> = None;
                for (idx, src) in form.staged_sources.iter().enumerate() {
                    let chars = src.content.chars().count();
                    render_source_row(ui, p, src.kind, &src.title, chars, || {
                        remove_idx = Some(idx);
                    });
                }
                if let Some(idx) = remove_idx {
                    form.staged_sources.remove(idx);
                }
            }
        }
    });
}

fn render_source_row(
    ui: &mut Ui,
    p: Palette,
    kind: SourceKind,
    title: &str,
    content_chars: usize,
    mut on_remove: impl FnMut(),
) {
    egui::Frame::new()
        .fill(p.surface_container)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                pill_badge(
                    ui,
                    p.primary_container,
                    p.on_primary_container,
                    source_kind_label(kind),
                );
                ui.add(
                    egui::Label::new(RichText::new(title).strong().size(13.0))
                        .truncate(),
                );
                ui.label(
                    RichText::new(format!("({} car.)", format_number_fr(content_chars)))
                        .size(11.5)
                        .color(p.on_surface_variant),
                );
                if kind == SourceKind::Topic {
                    ui.label(
                        RichText::new("· non sourcé")
                            .size(11.5)
                            .color(p.error),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("✖").on_hover_text("Retirer cette source").clicked() {
                        on_remove();
                    }
                });
            });
        });
    ui.add_space(4.0);
}

fn render_participants_card(ui: &mut Ui, p: Palette, form: &mut ProjectFormState) {
    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "Participants ({}/{MAX_PARTICIPANTS})",
                    form.settings.participants.len()
                ))
                .size(16.0)
                .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        form.settings.participants.len() < MAX_PARTICIPANTS,
                        egui::Button::new("+ Ajouter"),
                    )
                    .clicked()
                {
                    let id = next_participant_id(&form.settings.participants);
                    let n = form.settings.participants.len() + 1;
                    form.settings.participants.push(Participant {
                        id,
                        name: format!("Participant {n}"),
                        role: "Intervenant".to_string(),
                        personality: "Clair et naturel".to_string(),
                        voice_description: "Voix posée et chaleureuse".to_string(),
                    });
                    form.participants_customized = true;
                }
                if ui
                    .button("Préréglage du mode")
                    .on_hover_text("Remplacer par les participants conseillés pour le mode choisi")
                    .clicked()
                {
                    form.settings.participants =
                        default_participants_for_mode(form.settings.mode);
                    form.participants_customized = false;
                }
            });
        });
        ui.add_space(6.0);

        let can_remove = form.settings.participants.len() > MIN_PARTICIPANTS;
        let mut remove_idx: Option<usize> = None;

        for (idx, part) in form.settings.participants.iter_mut().enumerate() {
            egui::Frame::new()
                .fill(p.surface_container)
                .stroke(Stroke::new(1.0_f32, p.outline.linear_multiply(0.4)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Participant {}", idx + 1))
                                .strong()
                                .color(p.accent),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if can_remove
                                && ui
                                    .small_button("Retirer")
                                    .on_hover_text("Supprimer ce participant")
                                    .clicked()
                            {
                                remove_idx = Some(idx);
                            }
                        });
                    });
                    ui.add_space(4.0);

                    let half = ((ui.available_width() - 16.0) / 2.0).max(120.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(half);
                            ui.label(RichText::new("Nom *").size(11.5).color(p.on_surface_variant));
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut part.name)
                                        .desired_width(half),
                                )
                                .changed()
                            {
                                form.participants_customized = true;
                            }
                        });
                        ui.vertical(|ui| {
                            ui.set_width(half);
                            ui.label(RichText::new("Rôle").size(11.5).color(p.on_surface_variant));
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut part.role)
                                        .desired_width(half),
                                )
                                .changed()
                            {
                                form.participants_customized = true;
                            }
                        });
                    });

                    ui.add_space(4.0);
                    ui.label(RichText::new("Caractère").size(11.5).color(p.on_surface_variant));
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut part.personality)
                                .desired_width(ui.available_width()),
                        )
                        .changed()
                    {
                        form.participants_customized = true;
                    }

                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Description de la voix")
                            .size(11.5)
                            .color(p.on_surface_variant),
                    );
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut part.voice_description)
                                .desired_width(ui.available_width()),
                        )
                        .changed()
                    {
                        form.participants_customized = true;
                    }
                });
            ui.add_space(6.0);
        }

        if let Some(idx) = remove_idx {
            form.settings.participants.remove(idx);
            form.participants_customized = true;
        }
    });
}
