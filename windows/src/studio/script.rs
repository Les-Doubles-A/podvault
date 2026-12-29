//! Format du script d'épisode, partagé par l'écriture (agy) et la production audio.
//! Les repères sont relatifs aux répliques : aucun temps absolu n'est stocké.

use serde::{Deserialize, Serialize};

pub const SCRIPT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeScript {
    pub version: u32,
    pub title: String,
    pub summary: String,
    pub chapters: Vec<Chapter>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub cues: Vec<Cue>,
}

/// `volume` va de 0 à 1 et reste relatif : le mixeur applique ses propres plafonds.
/// `pan` va de -1 (gauche) à 1 (droite).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Cue {
    Line {
        speaker: String,
        text: String,
        #[serde(default)]
        tone: String,
        #[serde(default)]
        pan: f32,
    },
    Silence {
        seconds: f32,
    },
    Sfx {
        sound: String,
        volume: f32,
        #[serde(default)]
        pan: f32,
    },
    AmbienceStart {
        sound: String,
        volume: f32,
        fade_s: f32,
    },
    AmbienceStop {
        sound: String,
        fade_s: f32,
    },
    MusicStart {
        sound: String,
        volume: f32,
        fade_s: f32,
    },
    MusicStop {
        sound: String,
        fade_s: f32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundKind {
    Sfx,
    Ambience,
    Music,
}

/// Entrée du catalogue de sons proposée à l'auteur du script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundInfo {
    pub id: String,
    pub kind: SoundKind,
    pub description: String,
}

impl EpisodeScript {
    pub fn lines(&self) -> impl Iterator<Item = (&str, &str)> {
        self.chapters
            .iter()
            .flat_map(|c| &c.cues)
            .filter_map(|cue| match cue {
                Cue::Line { speaker, text, .. } => Some((speaker.as_str(), text.as_str())),
                _ => None,
            })
    }

    pub fn word_count(&self) -> usize {
        self.lines()
            .map(|(_, text)| text.split_whitespace().count())
            .sum()
    }
}
