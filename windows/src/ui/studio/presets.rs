use crate::studio::model::{Mode, Participant, VoiceQuality};

pub const DURATION_PRESETS: [u32; 5] = [3, 10, 20, 40, 60];
pub const VOICE_QUALITY_CHOICES: [VoiceQuality; 2] = [VoiceQuality::Standard, VoiceQuality::High];

pub const COMPUTE_FACTOR_STANDARD: f32 = 1.7;
pub const COMPUTE_FACTOR_HIGH: f32 = 3.8;
pub const WORDS_PER_MINUTE: f32 = 150.0;

pub const STUDIO_PRIVACY_NOTICE: &str =
    "Le texte de vos sources est envoyé à Google via Antigravity. Les voix sont créées sur ce PC.";

pub const TOPIC_UNSOURCED_WARNING: &str =
    "Attention : avec un sujet simple sans document, le contenu généré ne sera pas sourcé et peut comporter des approximations.";

pub fn mode_description(mode: Mode) -> &'static str {
    match mode {
        Mode::Immersion => {
            "Un récit immersif et vivant qui plonge vos auditeurs au cœur du sujet."
        }
        Mode::Briefing => {
            "Une synthèse claire et rythmée pour aller à l'essentiel en quelques minutes."
        }
        Mode::DeepDive => {
            "Une exploration approfondie qui décortique les enjeux, nuances et coulisses."
        }
        Mode::Debate => {
            "Une confrontation d'idées structurée entre plusieurs points de vue argumentés."
        }
        Mode::Interview => {
            "Un échange en questions-réponses entre un animateur et un invité."
        }
        Mode::Course => {
            "Une explication progressive et pédagogique pour apprendre pas à pas."
        }
    }
}

pub fn mode_icon(mode: Mode) -> &'static str {
    match mode {
        Mode::Immersion => "🎧",
        Mode::Briefing => "⚡",
        Mode::DeepDive => "🔎",
        Mode::Debate => "⚖",
        Mode::Interview => "🎤",
        Mode::Course => "🎓",
    }
}

pub fn default_tone_for_mode(mode: Mode) -> &'static str {
    match mode {
        Mode::Immersion => "narratif, vivant et cinématographique",
        Mode::Briefing => "clair, direct et rythmé",
        Mode::DeepDive => "naturel, curieux et structuré",
        Mode::Debate => "dynamique, argumenté et équilibré",
        Mode::Interview => "chaleureux, fluide et conversationnel",
        Mode::Course => "pédagogique, progressif et accessible",
    }
}

pub fn default_participants_for_mode(mode: Mode) -> Vec<Participant> {
    match mode {
        Mode::Immersion => vec![
            Participant {
                id: "narratrice".to_string(),
                name: "Hélène".to_string(),
                role: "Narratrice".to_string(),
                personality: "Sobre, attentive et évocatrice".to_string(),
                voice_description: "Voix féminine posée, grave et chaleureuse, proche du micro"
                    .to_string(),
            },
            Participant {
                id: "temoin".to_string(),
                name: "Bernard".to_string(),
                role: "Voix de terrain".to_string(),
                personality: "Concret, sincère et calme".to_string(),
                voice_description: "Voix masculine mûre, naturelle et expressive".to_string(),
            },
        ],
        Mode::Briefing => vec![Participant {
            id: "presentateur".to_string(),
            name: "Julien".to_string(),
            role: "Présentateur".to_string(),
            personality: "Clair, concis et efficace".to_string(),
            voice_description: "Voix masculine nette, rythme soutenu et diction précise"
                .to_string(),
        }],
        Mode::DeepDive => vec![
            Participant {
                id: "animatrice".to_string(),
                name: "Claire".to_string(),
                role: "Animatrice".to_string(),
                personality: "Curieuse, claire et structurée".to_string(),
                voice_description: "Voix féminine chaleureuse et posée".to_string(),
            },
            Participant {
                id: "expert".to_string(),
                name: "Marc".to_string(),
                role: "Expert".to_string(),
                personality: "Pédagogue, précis et nuancé".to_string(),
                voice_description: "Voix masculine calme et expressive".to_string(),
            },
        ],
        Mode::Debate => vec![
            Participant {
                id: "moderatrice".to_string(),
                name: "Camille".to_string(),
                role: "Modératrice".to_string(),
                personality: "Impartiale, vive et rigoureuse".to_string(),
                voice_description: "Voix féminine dynamique et articulée".to_string(),
            },
            Participant {
                id: "intervenant_a".to_string(),
                name: "Lucas".to_string(),
                role: "Point de vue A".to_string(),
                personality: "Convaincu, pragmatique et direct".to_string(),
                voice_description: "Voix masculine ferme et engagée".to_string(),
            },
            Participant {
                id: "intervenante_b".to_string(),
                name: "Nadia".to_string(),
                role: "Point de vue B".to_string(),
                personality: "Critique, nuancée et incisive".to_string(),
                voice_description: "Voix féminine posée et expressive".to_string(),
            },
        ],
        Mode::Interview => vec![
            Participant {
                id: "intervieweuse".to_string(),
                name: "Sophie".to_string(),
                role: "Intervieweuse".to_string(),
                personality: "À l'écoute, pertinente et bienveillante".to_string(),
                voice_description: "Voix féminine douce, naturelle et souriante".to_string(),
            },
            Participant {
                id: "invite".to_string(),
                name: "Thomas".to_string(),
                role: "Invité".to_string(),
                personality: "Passionné, concret et accessible".to_string(),
                voice_description: "Voix masculine détendue et chaleureuse".to_string(),
            },
        ],
        Mode::Course => vec![
            Participant {
                id: "enseignant".to_string(),
                name: "Antoine".to_string(),
                role: "Enseignant".to_string(),
                personality: "Patient, méthodique et clair".to_string(),
                voice_description: "Voix masculine posée, rythme calme et rassurant".to_string(),
            },
            Participant {
                id: "etudiante".to_string(),
                name: "Léa".to_string(),
                role: "Auditrice curieuse".to_string(),
                personality: "Curieuse, spontanée et reformule les points clés".to_string(),
                voice_description: "Voix féminine jeune, vivante et claire".to_string(),
            },
        ],
    }
}

pub fn compute_factor_per_audio_minute(quality: VoiceQuality) -> f32 {
    match quality {
        VoiceQuality::Standard => COMPUTE_FACTOR_STANDARD,
        VoiceQuality::High => COMPUTE_FACTOR_HIGH,
        VoiceQuality::Draft => 0.8,
    }
}

/// Estimation indicative du temps de calcul (en minutes) pour produire l'audio.
pub fn estimate_compute_minutes(
    target_minutes: u32,
    episode_count: u32,
    quality: VoiceQuality,
) -> f32 {
    let total_audio = (target_minutes.max(1) as f32) * (episode_count.max(1) as f32);
    total_audio * compute_factor_per_audio_minute(quality)
}

pub fn format_estimated_minutes(minutes: f32) -> String {
    let rounded = minutes.max(0.0).round() as u64;
    if rounded < 1 {
        return "~1 min".to_string();
    }
    let h = rounded / 60;
    let m = rounded % 60;
    if h > 0 {
        format!("~{h} h {m:02} min")
    } else {
        format!("~{m} min")
    }
}

pub fn estimate_script_duration_secs(word_count: usize) -> u64 {
    if word_count == 0 {
        return 0;
    }
    ((word_count as f32 / WORDS_PER_MINUTE) * 60.0).round() as u64
}

pub fn format_script_duration(word_count: usize) -> String {
    let secs = estimate_script_duration_secs(word_count);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("~{h} h {m:02} min")
    } else if m > 0 {
        format!("~{m} min {s:02} s")
    } else {
        format!("~{s} s")
    }
}

pub fn format_number_fr(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(' ');
        }
        out.push(b as char);
    }
    out
}

pub fn next_participant_id(existing: &[Participant]) -> String {
    let mut idx = existing.len() + 1;
    loop {
        let candidate = format!("participant_{idx}");
        if !existing.iter().any(|p| p.id == candidate) {
            return candidate;
        }
        idx += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::model::ProjectSettings;

    #[test]
    fn every_mode_has_valid_participant_preset_and_description() {
        for mode in Mode::ALL {
            assert!(
                !mode_description(mode).trim().is_empty(),
                "Description vide pour {mode:?}"
            );
            let participants = default_participants_for_mode(mode);
            let settings = ProjectSettings {
                mode,
                participants,
                ..ProjectSettings::default()
            };
            assert!(
                settings.validate().is_ok(),
                "Préréglage invalide pour {mode:?} : {:?}",
                settings.validate()
            );
        }
    }

    #[test]
    fn voice_quality_choices_hide_draft() {
        assert_eq!(
            VOICE_QUALITY_CHOICES,
            [VoiceQuality::Standard, VoiceQuality::High]
        );
        assert!(!VOICE_QUALITY_CHOICES.contains(&VoiceQuality::Draft));
    }

    #[test]
    fn compute_time_estimates_match_expected_ratios() {
        let std_10 = estimate_compute_minutes(10, 1, VoiceQuality::Standard);
        assert!((std_10 - 17.0).abs() < 1e-4);

        let high_10 = estimate_compute_minutes(10, 1, VoiceQuality::High);
        assert!((high_10 - 38.0).abs() < 1e-4);

        let series_std = estimate_compute_minutes(20, 3, VoiceQuality::Standard);
        assert!((series_std - 102.0).abs() < 1e-4);

        assert_eq!(format_estimated_minutes(17.0), "~17 min");
        assert_eq!(format_estimated_minutes(102.0), "~1 h 42 min");
    }

    #[test]
    fn script_duration_and_french_number_formatting() {
        assert_eq!(estimate_script_duration_secs(0), 0);
        assert_eq!(estimate_script_duration_secs(150), 60);
        assert_eq!(estimate_script_duration_secs(9_000), 3600);
        assert_eq!(format_script_duration(9_000), "~1 h 00 min");
        assert_eq!(format_number_fr(9_000), "9 000");
        assert_eq!(format_number_fr(42), "42");
    }
}
