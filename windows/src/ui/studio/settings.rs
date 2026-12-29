use crate::model::Preferences;
use crate::studio::service::VoiceEngineState;
use crate::theme::Palette;
use crate::ui::studio::error_badge_colors;
use crate::ui::widgets::{accent_button, card_frame, pill_badge};
use egui::{RichText, Slider, Ui};

#[derive(Debug, Default, Clone, Copy)]
pub struct StudioAudioCardOutcome {
    pub new_volumes: Option<(f32, f32, f32)>,
    pub install_voice: bool,
}

/// Carte partagée des réglages audio du Studio (volumes voix/effets/musique 0 à 200 %)
/// et de l'état du moteur de voix local. Affichée dans Studio et dans Paramètres.
pub fn render_studio_audio_and_voice_card(
    ui: &mut Ui,
    p: Palette,
    prefs: &Preferences,
    voice_state: &VoiceEngineState,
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

        render_voice_engine_row(ui, p, voice_state, || {
            outcome.install_voice = true;
        });
    });
    outcome
}

pub fn render_voice_engine_row(
    ui: &mut Ui,
    p: Palette,
    voice_state: &VoiceEngineState,
    mut on_install: impl FnMut(),
) {
    ui.vertical(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Moteur de voix local :").strong());
            match voice_state {
                VoiceEngineState::NotInstalled => {
                    pill_badge(ui, p.surface_variant, p.on_surface_variant, "Non installé");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if accent_button(ui, p, "Installer le moteur de voix").clicked() {
                            on_install();
                        }
                    });
                }
                VoiceEngineState::Installing { progress_label } => {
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
                        if ui.button("Installer le moteur de voix").clicked() {
                            on_install();
                        }
                    });
                }
            }
        });
        if let VoiceEngineState::Error(msg) = voice_state {
            ui.add_space(4.0);
            ui.label(RichText::new(msg).size(12.0).color(p.error));
        }
    });
}
