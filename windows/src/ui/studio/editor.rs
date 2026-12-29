use crate::studio::model::{Participant, StudioEpisode};
use crate::studio::script::{Chapter, Cue, EpisodeScript, SCRIPT_VERSION};
use crate::theme::Palette;
use crate::ui::studio::presets::{format_number_fr, format_script_duration};
use crate::ui::studio::{warning_badge_colors, StudioAction};
use crate::ui::widgets::{accent_button, card_frame, pill_badge};
use egui::{CornerRadius, Margin, RichText, ScrollArea, Stroke, Ui};

/// Nombre maximal de repères affichés à la fois dans un chapitre pour garantir la fluidité
/// même avec 9 000 mots dans un seul chapitre.
pub const CUES_PER_PAGE: usize = 40;

#[derive(Debug, Clone)]
pub struct ScriptEditorState {
    pub project_id: i64,
    pub episode_id: i64,
    pub saved: EpisodeScript,
    pub draft: EpisodeScript,
    pub selected_chapter: usize,
    pub page: usize,
    pub confirm_leave_open: bool,
    pub parse_warning: Option<String>,
}

impl ScriptEditorState {
    pub fn from_episode(
        project_id: i64,
        episode: &StudioEpisode,
        default_speaker: &str,
    ) -> Self {
        let mut parse_warning = None;
        let script = match episode.script_json.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match serde_json::from_str::<EpisodeScript>(raw)
            {
                Ok(mut parsed) => {
                    if parsed.chapters.is_empty() {
                        parsed.chapters.push(Chapter {
                            title: "Chapitre 1".to_string(),
                            cues: Vec::new(),
                        });
                    }
                    parsed
                }
                Err(e) => {
                    parse_warning = Some(format!(
                        "Le script enregistré n'a pas pu être lu ({e}). Un brouillon vierge a été ouvert."
                    ));
                    empty_script(&episode.title, default_speaker)
                }
            },
            _ => empty_script(&episode.title, default_speaker),
        };

        Self {
            project_id,
            episode_id: episode.id,
            saved: script.clone(),
            draft: script,
            selected_chapter: 0,
            page: 0,
            confirm_leave_open: false,
            parse_warning,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.saved
    }

    pub fn word_count(&self) -> usize {
        self.draft.word_count()
    }

    pub fn mark_saved(&mut self) {
        self.saved = self.draft.clone();
        self.parse_warning = None;
    }

    pub fn revert(&mut self) {
        self.draft = self.saved.clone();
        self.clamp_indices();
    }

    pub fn select_chapter(&mut self, idx: usize) {
        if idx < self.draft.chapters.len() {
            self.selected_chapter = idx;
            self.page = 0;
        }
    }

    pub fn add_chapter(&mut self, title: String) -> usize {
        let clean = if title.trim().is_empty() {
            format!("Chapitre {}", self.draft.chapters.len() + 1)
        } else {
            title.trim().to_string()
        };
        self.draft.chapters.push(Chapter {
            title: clean,
            cues: Vec::new(),
        });
        let idx = self.draft.chapters.len() - 1;
        self.selected_chapter = idx;
        self.page = 0;
        idx
    }

    pub fn remove_chapter(&mut self, idx: usize) -> bool {
        if self.draft.chapters.len() <= 1 || idx >= self.draft.chapters.len() {
            return false;
        }
        self.draft.chapters.remove(idx);
        self.clamp_indices();
        true
    }

    pub fn add_line(&mut self, chapter_idx: usize, speaker: String) -> Option<usize> {
        let ch = self.draft.chapters.get_mut(chapter_idx)?;
        ch.cues.push(Cue::Line {
            speaker,
            text: String::new(),
            tone: String::new(),
            pan: 0.0,
        });
        let new_idx = ch.cues.len() - 1;
        if chapter_idx == self.selected_chapter {
            self.page = new_idx / CUES_PER_PAGE;
        }
        Some(new_idx)
    }

    pub fn insert_line_after(
        &mut self,
        chapter_idx: usize,
        cue_idx: usize,
        speaker: String,
    ) -> Option<usize> {
        let ch = self.draft.chapters.get_mut(chapter_idx)?;
        let insert_at = (cue_idx + 1).min(ch.cues.len());
        ch.cues.insert(
            insert_at,
            Cue::Line {
                speaker,
                text: String::new(),
                tone: String::new(),
                pan: 0.0,
            },
        );
        if chapter_idx == self.selected_chapter {
            self.page = insert_at / CUES_PER_PAGE;
        }
        Some(insert_at)
    }

    pub fn remove_cue(&mut self, chapter_idx: usize, cue_idx: usize) -> bool {
        let Some(ch) = self.draft.chapters.get_mut(chapter_idx) else {
            return false;
        };
        if cue_idx >= ch.cues.len() {
            return false;
        }
        ch.cues.remove(cue_idx);
        self.clamp_indices();
        true
    }

    pub fn move_cue_up(&mut self, chapter_idx: usize, cue_idx: usize) -> bool {
        let Some(ch) = self.draft.chapters.get_mut(chapter_idx) else {
            return false;
        };
        if cue_idx == 0 || cue_idx >= ch.cues.len() {
            return false;
        }
        ch.cues.swap(cue_idx, cue_idx - 1);
        if chapter_idx == self.selected_chapter {
            self.page = (cue_idx - 1) / CUES_PER_PAGE;
        }
        true
    }

    pub fn move_cue_down(&mut self, chapter_idx: usize, cue_idx: usize) -> bool {
        let Some(ch) = self.draft.chapters.get_mut(chapter_idx) else {
            return false;
        };
        if cue_idx + 1 >= ch.cues.len() {
            return false;
        }
        ch.cues.swap(cue_idx, cue_idx + 1);
        if chapter_idx == self.selected_chapter {
            self.page = (cue_idx + 1) / CUES_PER_PAGE;
        }
        true
    }

    pub fn total_pages_for_selected_chapter(&self) -> usize {
        let len = self
            .draft
            .chapters
            .get(self.selected_chapter)
            .map(|c| c.cues.len())
            .unwrap_or(0);
        if len == 0 {
            1
        } else {
            len.div_ceil(CUES_PER_PAGE)
        }
    }

    pub fn visible_cue_range(&self) -> std::ops::Range<usize> {
        let len = self
            .draft
            .chapters
            .get(self.selected_chapter)
            .map(|c| c.cues.len())
            .unwrap_or(0);
        let start = (self.page * CUES_PER_PAGE).min(len);
        let end = (start + CUES_PER_PAGE).min(len);
        start..end
    }

    fn clamp_indices(&mut self) {
        if self.draft.chapters.is_empty() {
            self.draft.chapters.push(Chapter {
                title: "Chapitre 1".to_string(),
                cues: Vec::new(),
            });
        }
        if self.selected_chapter >= self.draft.chapters.len() {
            self.selected_chapter = self.draft.chapters.len() - 1;
        }
        let max_page = self.total_pages_for_selected_chapter().saturating_sub(1);
        if self.page > max_page {
            self.page = max_page;
        }
    }
}

fn empty_script(title: &str, default_speaker: &str) -> EpisodeScript {
    let speaker = if default_speaker.trim().is_empty() {
        "animateur".to_string()
    } else {
        default_speaker.to_string()
    };
    EpisodeScript {
        version: SCRIPT_VERSION,
        title: title.to_string(),
        summary: String::new(),
        chapters: vec![Chapter {
            title: "Chapitre 1".to_string(),
            cues: vec![Cue::Line {
                speaker,
                text: String::new(),
                tone: String::new(),
                pan: 0.0,
            }],
        }],
    }
}

/// Résumé discret d'un repère sonore pour affichage sobre dans l'éditeur de script.
pub fn format_sound_cue_label(cue: &Cue) -> Option<String> {
    match cue {
        Cue::Line { .. } => None,
        Cue::Silence { seconds } => Some(format!("Silence · {:.1} s", seconds)),
        Cue::Sfx { sound, volume, .. } => {
            Some(format!("Effet sonore : {} ({:.0} %)", sound, volume * 100.0))
        }
        Cue::AmbienceStart {
            sound,
            volume,
            fade_s,
        } => Some(format!(
            "Ambiance + : {} ({:.0} %, fondu {:.1} s)",
            sound,
            volume * 100.0,
            fade_s
        )),
        Cue::AmbienceStop { sound, fade_s } => {
            Some(format!("Ambiance − : {} (fondu {:.1} s)", sound, fade_s))
        }
        Cue::MusicStart {
            sound,
            volume,
            fade_s,
        } => Some(format!(
            "Musique + : {} ({:.0} %, fondu {:.1} s)",
            sound,
            volume * 100.0,
            fade_s
        )),
        Cue::MusicStop { sound, fade_s } => {
            Some(format!("Musique − : {} (fondu {:.1} s)", sound, fade_s))
        }
    }
}

pub fn render_script_editor(
    ui: &mut Ui,
    p: Palette,
    editor: &mut ScriptEditorState,
    participants: &[Participant],
    episode_busy: bool,
    actions: &mut Vec<StudioAction>,
) {
    let dirty = editor.is_dirty();
    let words = editor.word_count();
    let default_speaker = participants
        .first()
        .map(|part| part.id.clone())
        .unwrap_or_else(|| "animateur".to_string());

    // Barre d'en-tête
    ui.horizontal_wrapped(|ui| {
        if ui.button("◀ Projet").clicked() {
            if dirty {
                editor.confirm_leave_open = true;
            } else {
                actions.push(StudioAction::OpenProject(editor.project_id));
            }
        }
        ui.heading(RichText::new("Éditeur de script").size(22.0).strong());
        pill_badge(
            ui,
            p.surface_variant,
            p.on_surface_variant,
            &format!(
                "{} mots · {}",
                format_number_fr(words),
                format_script_duration(words)
            ),
        );
        if dirty {
            let (warn_bg, warn_fg) = warning_badge_colors(p);
            pill_badge(ui, warn_bg, warn_fg, "Modifications non enregistrées");
        }
    });

    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        let save_enabled = dirty && !episode_busy;
        if ui
            .add_enabled(
                save_enabled,
                egui::Button::new(
                    RichText::new("💾 Enregistrer")
                        .color(if save_enabled {
                            egui::Color32::from_rgb(0x05, 0x1E, 0x1B)
                        } else {
                            p.on_surface_variant
                        })
                        .strong(),
                )
                .fill(if save_enabled {
                    p.accent
                } else {
                    p.surface_variant
                })
                .corner_radius(CornerRadius::same(8)),
            )
            .clicked()
        {
            actions.push(StudioAction::SaveScript {
                episode_id: editor.episode_id,
                script: editor.draft.clone(),
            });
        }

        if ui
            .add_enabled(dirty, egui::Button::new("Annuler les modifications"))
            .clicked()
        {
            editor.revert();
        }

        if episode_busy {
            ui.label(
                RichText::new("Une tâche est active sur cet épisode : enregistrement temporairement verrouillé.")
                    .color(p.error)
                    .size(12.0),
            );
        }
    });

    if let Some(warn) = &editor.parse_warning {
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(p.surface_container)
            .stroke(Stroke::new(1.0_f32, p.error))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.label(RichText::new(warn).color(p.error).size(12.0));
            });
    }

    ui.add_space(8.0);

    // Titre de l'épisode + sélection des chapitres (un chapitre affiché à la fois)
    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Titre :").strong());
            ui.add(
                egui::TextEdit::singleline(&mut editor.draft.title)
                    .desired_width((ui.available_width() - 12.0).max(180.0)),
            );
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Chapitres :").strong());
            let mut next_selected = editor.selected_chapter;
            for (idx, ch) in editor.draft.chapters.iter().enumerate() {
                let label = format!("{}. {}", idx + 1, ch.title);
                if ui
                    .selectable_label(idx == editor.selected_chapter, label)
                    .clicked()
                {
                    next_selected = idx;
                }
            }
            if next_selected != editor.selected_chapter {
                editor.select_chapter(next_selected);
            }
            if ui.button("+ Chapitre").clicked() {
                let n = editor.draft.chapters.len() + 1;
                editor.add_chapter(format!("Chapitre {n}"));
            }
        });
    });

    ui.add_space(8.0);

    let chapter_idx = editor.selected_chapter;
    let total_chapters = editor.draft.chapters.len();

    // En-tête du chapitre actif + pagination si nécessaire
    let mut remove_this_chapter = false;
    if let Some(ch) = editor.draft.chapters.get_mut(chapter_idx) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Nom du chapitre :").color(p.on_surface_variant));
            ui.add(egui::TextEdit::singleline(&mut ch.title).desired_width(240.0));
            ui.label(
                RichText::new(format!("({} repères)", ch.cues.len()))
                    .size(12.0)
                    .color(p.on_surface_variant),
            );
            if total_chapters > 1
                && ui
                    .button("Supprimer le chapitre")
                    .on_hover_text("Supprimer ce chapitre")
                    .clicked()
            {
                remove_this_chapter = true;
            }
        });
    }
    if remove_this_chapter {
        editor.remove_chapter(chapter_idx);
        return;
    }

    let total_pages = editor.total_pages_for_selected_chapter();
    if total_pages > 1 {
        ui.add_space(4.0);
        let range = editor.visible_cue_range();
        let total_cues = editor.draft.chapters[chapter_idx].cues.len();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(editor.page > 0, egui::Button::new("◀ Précédent"))
                .clicked()
            {
                editor.page -= 1;
            }
            ui.label(
                RichText::new(format!(
                    "Page {} / {} · repères {}–{} sur {}",
                    editor.page + 1,
                    total_pages,
                    range.start + 1,
                    range.end,
                    total_cues
                ))
                .size(12.0)
                .color(p.on_surface_variant),
            );
            if ui
                .add_enabled(editor.page + 1 < total_pages, egui::Button::new("Suivant ▶"))
                .clicked()
            {
                editor.page += 1;
            }
        });
    }

    ui.add_space(6.0);

    // Liste scrollable des repères de la page courante du chapitre sélectionné
    let mut op_move_up: Option<usize> = None;
    let mut op_move_down: Option<usize> = None;
    let mut op_remove: Option<usize> = None;
    let mut op_insert_after: Option<usize> = None;
    let mut op_add_end = false;

    let visible = editor.visible_cue_range();
    let total_cues = editor
        .draft
        .chapters
        .get(chapter_idx)
        .map(|c| c.cues.len())
        .unwrap_or(0);

    ScrollArea::vertical()
        .id_salt(("studio_script_editor", editor.episode_id, chapter_idx, editor.page))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if let Some(ch) = editor.draft.chapters.get_mut(chapter_idx) {
                if ch.cues.is_empty() {
                    card_frame(p).show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new("Ce chapitre est vide. Ajoutez une première réplique ci-dessous.")
                                .color(p.on_surface_variant),
                        );
                    });
                    ui.add_space(6.0);
                }

                for cue_idx in visible {
                    let Some(cue) = ch.cues.get_mut(cue_idx) else {
                        continue;
                    };

                    if let Some(sound_summary) = format_sound_cue_label(cue) {
                        // Affichage discret des repères sonores, supprimables et déplaçables
                        egui::Frame::new()
                            .fill(p.surface_container)
                            .stroke(Stroke::new(1.0_f32, p.outline.linear_multiply(0.35)))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("♪  {sound_summary}"))
                                            .size(12.0)
                                            .color(p.on_surface_variant)
                                            .italics(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button("✖")
                                                .on_hover_text("Supprimer ce repère sonore")
                                                .clicked()
                                            {
                                                op_remove = Some(cue_idx);
                                            }
                                            if cue_idx + 1 < total_cues
                                                && ui.small_button("⬇").clicked()
                                            {
                                                op_move_down = Some(cue_idx);
                                            }
                                            if cue_idx > 0 && ui.small_button("⬆").clicked() {
                                                op_move_up = Some(cue_idx);
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0);
                    } else if let Cue::Line {
                        speaker,
                        text,
                        tone,
                        ..
                    } = cue
                    {
                        card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("#{}", cue_idx + 1))
                                        .color(p.accent)
                                        .strong()
                                        .size(12.5),
                                );

                                // Choix du participant
                                let selected_display = participants
                                    .iter()
                                    .find(|part| part.id == *speaker)
                                    .map(|part| format!("{} ({})", part.name, part.role))
                                    .unwrap_or_else(|| speaker.clone());
                                egui::ComboBox::from_id_salt(("cue_speaker", chapter_idx, cue_idx))
                                    .selected_text(selected_display)
                                    .width(170.0)
                                    .show_ui(ui, |ui| {
                                        for part in participants {
                                            let label = format!("{} ({})", part.name, part.role);
                                            ui.selectable_value(speaker, part.id.clone(), label);
                                        }
                                        if !participants.iter().any(|part| part.id == *speaker) {
                                            ui.selectable_value(
                                                speaker,
                                                speaker.clone(),
                                                speaker.clone(),
                                            );
                                        }
                                    });

                                ui.add(
                                    egui::TextEdit::singleline(tone)
                                        .hint_text("Ton (optionnel)")
                                        .desired_width(140.0),
                                );

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .small_button("✖")
                                            .on_hover_text("Supprimer cette réplique")
                                            .clicked()
                                        {
                                            op_remove = Some(cue_idx);
                                        }
                                        if ui
                                            .small_button("+")
                                            .on_hover_text("Insérer une réplique juste après")
                                            .clicked()
                                        {
                                            op_insert_after = Some(cue_idx);
                                        }
                                        if cue_idx + 1 < total_cues
                                            && ui
                                                .small_button("⬇")
                                                .on_hover_text("Descendre")
                                                .clicked()
                                        {
                                            op_move_down = Some(cue_idx);
                                        }
                                        if cue_idx > 0
                                            && ui
                                                .small_button("⬆")
                                                .on_hover_text("Monter")
                                                .clicked()
                                        {
                                            op_move_up = Some(cue_idx);
                                        }
                                        let regen_enabled = !dirty && !episode_busy;
                                        let regen_btn = ui.add_enabled(
                                            regen_enabled,
                                            egui::Button::new("↻ Refaire").small(),
                                        );
                                        let regen_tip = if dirty {
                                            "Enregistrez le script avant de refaire une réplique"
                                        } else if episode_busy {
                                            "Une tâche est déjà en cours sur cet épisode"
                                        } else {
                                            "Régénérer uniquement l'audio de cette réplique"
                                        };
                                        if regen_btn.on_hover_text(regen_tip).clicked() {
                                            actions.push(StudioAction::RegenerateLine {
                                                project_id: editor.project_id,
                                                episode_id: editor.episode_id,
                                                chapter_idx,
                                                cue_idx,
                                            });
                                        }
                                    },
                                );
                            });

                            ui.add_space(4.0);
                            ui.add(
                                egui::TextEdit::multiline(text)
                                    .desired_rows(2)
                                    .desired_width(ui.available_width())
                                    .hint_text("Saisissez le texte de la réplique…"),
                            );
                        });
                        ui.add_space(6.0);
                    }
                }
            }

            ui.add_space(4.0);
            if accent_button(ui, p, "+ Ajouter une réplique").clicked() {
                op_add_end = true;
            }
            ui.add_space(16.0);
        });

    // Applique les mutations structurelles après le rendu de la boucle
    if let Some(idx) = op_remove {
        editor.remove_cue(chapter_idx, idx);
    } else if let Some(idx) = op_move_up {
        editor.move_cue_up(chapter_idx, idx);
    } else if let Some(idx) = op_move_down {
        editor.move_cue_down(chapter_idx, idx);
    } else if let Some(idx) = op_insert_after {
        editor.insert_line_after(chapter_idx, idx, default_speaker);
    } else if op_add_end {
        editor.add_line(chapter_idx, default_speaker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::model::StudioEpisodeStatus;

    fn sample_episode_with_script(script: Option<&EpisodeScript>) -> StudioEpisode {
        StudioEpisode {
            id: 10,
            project_id: 1,
            episode_number: 1,
            title: "Épisode 1".to_string(),
            status: StudioEpisodeStatus::ScriptReady,
            script_json: script.map(|s| serde_json::to_string(s).unwrap()),
            audio_path: None,
            library_episode_id: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn script_editor_crud_move_sound_cues_dirty_and_revert() {
        let initial = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Test".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "Intro".into(),
                cues: vec![
                    Cue::AmbienceStart {
                        sound: "rain".into(),
                        volume: 0.2,
                        fade_s: 2.0,
                    },
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Bonjour tout le monde".into(),
                        tone: String::new(),
                        pan: 0.0,
                    },
                    Cue::Sfx {
                        sound: "chime".into(),
                        volume: 0.4,
                        pan: 0.0,
                    },
                ],
            }],
        };

        let ep = sample_episode_with_script(Some(&initial));
        let mut editor = ScriptEditorState::from_episode(1, &ep, "host");
        assert!(!editor.is_dirty());
        assert_eq!(editor.word_count(), 4);

        // Ajout d'une réplique
        let idx = editor.add_line(0, "guest".into()).unwrap();
        assert_eq!(idx, 3);
        assert!(editor.is_dirty());

        // Déplacement vers le haut
        assert!(editor.move_cue_up(0, 3));
        assert!(matches!(
            editor.draft.chapters[0].cues[2],
            Cue::Line { ref speaker, .. } if speaker == "guest"
        ));

        // Déplacement vers le bas
        assert!(editor.move_cue_down(0, 2));
        assert!(matches!(
            editor.draft.chapters[0].cues[3],
            Cue::Line { ref speaker, .. } if speaker == "guest"
        ));

        // Suppression d'un repère sonore
        assert!(editor.remove_cue(0, 0));
        assert_eq!(editor.draft.chapters[0].cues.len(), 3);

        // Ajout et suppression de chapitre
        let ch2 = editor.add_chapter("Suite".into());
        assert_eq!(ch2, 1);
        assert_eq!(editor.selected_chapter, 1);
        assert!(editor.remove_chapter(1));
        assert_eq!(editor.draft.chapters.len(), 1);
        // Impossible de supprimer le dernier chapitre restant
        assert!(!editor.remove_chapter(0));

        // Annulation restaure exactement l'état enregistré
        editor.revert();
        assert!(!editor.is_dirty());
        assert_eq!(editor.draft, initial);

        // Enregistrement met à jour la référence
        editor.add_line(0, "host".into());
        assert!(editor.is_dirty());
        editor.mark_saved();
        assert!(!editor.is_dirty());
    }

    #[test]
    fn paginates_9000_word_single_chapter_script_cleanly() {
        // 300 répliques de 30 mots = 9 000 mots dans un seul chapitre
        let sentence = "mot ".repeat(30);
        let cues: Vec<Cue> = (0..300)
            .map(|i| Cue::Line {
                speaker: if i % 2 == 0 { "host" } else { "guest" }.into(),
                text: sentence.trim().to_string(),
                tone: String::new(),
                pan: 0.0,
            })
            .collect();
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Grand épisode".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "Unique".into(),
                cues,
            }],
        };

        let ep = sample_episode_with_script(Some(&script));
        let mut editor = ScriptEditorState::from_episode(1, &ep, "host");
        assert_eq!(editor.word_count(), 9_000);
        assert_eq!(editor.total_pages_for_selected_chapter(), 8); // 300 / 40 = 7.5 -> 8 pages
        assert_eq!(editor.visible_cue_range(), 0..40);

        editor.page = 7;
        assert_eq!(editor.visible_cue_range(), 280..300);
    }

    #[test]
    fn formats_all_sound_cues_discreetly() {
        assert!(format_sound_cue_label(&Cue::Silence { seconds: 1.5 })
            .unwrap()
            .contains("1.5"));
        assert!(format_sound_cue_label(&Cue::Sfx {
            sound: "door".into(),
            volume: 0.35,
            pan: 0.0
        })
        .unwrap()
        .contains("door"));
        assert!(format_sound_cue_label(&Cue::AmbienceStart {
            sound: "wind".into(),
            volume: 0.2,
            fade_s: 2.0
        })
        .unwrap()
        .contains("wind"));
        assert!(format_sound_cue_label(&Cue::AmbienceStop {
            sound: "wind".into(),
            fade_s: 2.0
        })
        .unwrap()
        .contains("wind"));
        assert!(format_sound_cue_label(&Cue::MusicStart {
            sound: "theme".into(),
            volume: 0.15,
            fade_s: 3.0
        })
        .unwrap()
        .contains("theme"));
        assert!(format_sound_cue_label(&Cue::MusicStop {
            sound: "theme".into(),
            fade_s: 3.0
        })
        .unwrap()
        .contains("theme"));
        assert!(format_sound_cue_label(&Cue::Line {
            speaker: "a".into(),
            text: "b".into(),
            tone: String::new(),
            pan: 0.0
        })
        .is_none());
    }
}
