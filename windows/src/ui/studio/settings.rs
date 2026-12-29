use crate::model::Preferences;
use crate::studio::pipeline;
use crate::studio::service::VoiceEngineState;
use crate::theme::Palette;
use crate::ui::studio::{error_badge_colors, warning_badge_colors};
use crate::ui::widgets::{accent_button, card_frame, format_file_size, pill_badge};
use egui::{ProgressBar, RichText, Slider, Ui};

#[derive(Debug, Default, Clone, Copy)]
pub struct StudioAudioCardOutcome {
    pub new_volumes: Option<(f32, f32, f32)>,
    pub request_install_voice: bool,
    pub cancel_install_voice: bool,
    pub pick_output_dir: bool,
    pub reset_output_dir: bool,
    pub clear_audio_cache: bool,
}

/// Carte partagée des réglages Studio (volumes, dossier de sortie, cache audio, agy et moteur de voix).
/// Affichée dans Studio et dans Paramètres.
#[allow(clippy::too_many_arguments)]
pub fn render_studio_audio_and_voice_card(
    ui: &mut Ui,
    p: Palette,
    prefs: &Preferences,
    voice_state: &VoiceEngineState,
    agy_available: bool,
    audio_cache_bytes: u64,
    studio_busy: bool,
) -> StudioAudioCardOutcome {
    let mut outcome = StudioAudioCardOutcome::default();
    card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Studio — Audio et voix").size(16.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_default = (prefs.studio_voice_volume - 1.0).abs() < 0.005
                    && (prefs.studio_sfx_volume - 1.0).abs() < 0.005
                    && (prefs.studio_music_volume - 1.0).abs() < 0.005;
                if ui
                    .add_enabled(!is_default, egui::Button::new("Réinitialiser (100 %)"))
                    .clicked()
                {
                    outcome.new_volumes = Some((1.0, 1.0, 1.0));
                }
            });
        });
        ui.label(
            RichText::new(
                "Ajustez le niveau de mixage des pistes générées par Studio (0 à 200 %, défaut 100 %).",
            )
            .size(12.0)
            .color(p.on_surface_variant),
        );
        ui.add_space(8.0);

        let mut voice_pct = (prefs.studio_voice_volume.clamp(0.0, 2.0) * 100.0).round();
        let mut sfx_pct = (prefs.studio_sfx_volume.clamp(0.0, 2.0) * 100.0).round();
        let mut music_pct = (prefs.studio_music_volume.clamp(0.0, 2.0) * 100.0).round();
        let mut changed = false;

        egui::Grid::new("studio_volume_sliders")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Volume des voix :");
                if ui
                    .add(Slider::new(&mut voice_pct, 0.0..=200.0).suffix(" %"))
                    .changed()
                {
                    changed = true;
                }
                ui.end_row();

                ui.label("Volume des effets sonores :");
                if ui
                    .add(Slider::new(&mut sfx_pct, 0.0..=200.0).suffix(" %"))
                    .changed()
                {
                    changed = true;
                }
                ui.end_row();

                ui.label("Volume de la musique :");
                if ui
                    .add(Slider::new(&mut music_pct, 0.0..=200.0).suffix(" %"))
                    .changed()
                {
                    changed = true;
                }
                ui.end_row();
            });

        if changed {
            outcome.new_volumes = Some((voice_pct / 100.0, sfx_pct / 100.0, music_pct / 100.0));
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        // Dossier de sortie des fichiers produits
        let resolved_out = pipeline::resolve_output_root(prefs.studio_output_dir.as_deref());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Dossier de sortie :").strong());
            ui.label(
                RichText::new(resolved_out.to_string_lossy().as_ref())
                    .size(12.0)
                    .color(p.on_surface_variant),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if prefs.studio_output_dir.is_some() && ui.button("Par défaut").clicked() {
                    outcome.reset_output_dir = true;
                }
                if ui.button("📁 Choisir…").clicked() {
                    outcome.pick_output_dir = true;
                }
            });
        });

        ui.add_space(8.0);

        // Cache audio des répliques
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Cache audio des répliques :").strong());
            pill_badge(
                ui,
                p.surface_variant,
                p.on_surface_variant,
                &format_file_size(audio_cache_bytes as i64),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_clear = !studio_busy && audio_cache_bytes > 0;
                let tip = if studio_busy {
                    "Attendez la fin des tâches Studio en cours avant de vider le cache."
                } else {
                    "Supprime les WAV en cache (voix et répliques). Les MP3 publiés sont conservés."
                };
                if ui
                    .add_enabled(can_clear, egui::Button::new("🗑 Vider le cache audio"))
                    .on_hover_text(tip)
                    .clicked()
                {
                    outcome.clear_audio_cache = true;
                }
            });
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        // État d'Antigravity (agy)
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Moteur d'écriture (agy) :").strong());
            if agy_available {
                pill_badge(ui, p.primary_container, p.on_primary_container, "Détecté");
            } else {
                let (warn_bg, warn_fg) = warning_badge_colors(p);
                pill_badge(ui, warn_bg, warn_fg, "Introuvable");
            }
        });
        if !agy_available {
            ui.label(
                RichText::new(
                    "Installez la CLI Antigravity (agy) dans votre PATH (ou %LOCALAPPDATA%\\agy\\bin\\agy.exe), puis connectez-vous avec « agy login ».",
                )
                .size(11.5)
                .color(p.on_surface_variant),
            );
        }

        ui.add_space(8.0);

        render_voice_engine_row(
            ui,
            p,
            voice_state,
            || {
                outcome.request_install_voice = true;
            },
            || {
                outcome.cancel_install_voice = true;
            },
        );
    });
    outcome
}

pub fn render_voice_engine_row(
    ui: &mut Ui,
    p: Palette,
    voice_state: &VoiceEngineState,
    mut on_request_install: impl FnMut(),
    mut on_cancel_install: impl FnMut(),
) {
    ui.vertical(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Moteur de voix local :").strong());
            match voice_state {
                VoiceEngineState::NotInstalled { .. } => {
                    pill_badge(ui, p.surface_variant, p.on_surface_variant, "Non installé");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if accent_button(ui, p, "Installer le moteur de voix").clicked() {
                            on_request_install();
                        }
                    });
                }
                VoiceEngineState::Incomplete { .. } => {
                    let (warn_bg, warn_fg) = warning_badge_colors(p);
                    pill_badge(ui, warn_bg, warn_fg, "Installation incomplète");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if accent_button(ui, p, "Reprendre l'installation").clicked() {
                            on_request_install();
                        }
                    });
                }
                VoiceEngineState::Installing { progress_label, .. } => {
                    ui.spinner();
                    pill_badge(
                        ui,
                        p.primary_container,
                        p.on_primary_container,
                        "Installation…",
                    );
                    ui.label(
                        RichText::new(progress_label)
                            .size(12.0)
                            .color(p.on_surface_variant),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("✖ Annuler").clicked() {
                            on_cancel_install();
                        }
                    });
                }
                VoiceEngineState::Ready { version } => {
                    pill_badge(
                        ui,
                        p.primary_container,
                        p.on_primary_container,
                        &format!("Prêt ({version})"),
                    );
                }
                VoiceEngineState::Error(_) => {
                    let (bg, fg) = error_badge_colors(p);
                    pill_badge(ui, bg, fg, "Indisponible");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if accent_button(ui, p, "Installer le moteur de voix").clicked() {
                            on_request_install();
                        }
                    });
                }
            }
        });

        match voice_state {
            VoiceEngineState::Installing {
                progress_label,
                done,
                total,
            } => {
                ui.add_space(6.0);
                let frac = if *total > 0 {
                    (*done as f32 / *total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ui.add(
                    ProgressBar::new(frac)
                        .fill(p.accent)
                        .desired_height(14.0)
                        .text(format!("{progress_label} ({done}/{total})")),
                );
            }
            VoiceEngineState::NotInstalled { reason } | VoiceEngineState::Incomplete { reason } => {
                if !reason.trim().is_empty() {
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(reason)
                            .size(11.5)
                            .color(p.on_surface_variant),
                    );
                }
            }
            VoiceEngineState::Error(msg) => {
                ui.add_space(4.0);
                ui.label(RichText::new(msg).size(12.0).color(p.error));
            }
            VoiceEngineState::Ready { .. } => {}
        }
    });
}
