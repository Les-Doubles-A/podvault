use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::str::FromStr;

pub const MIN_TARGET_MINUTES: u32 = 1;
pub const MAX_TARGET_MINUTES: u32 = 90;
pub const MIN_PARTICIPANTS: usize = 1;
pub const MAX_PARTICIPANTS: usize = 4;
pub const MIN_EPISODE_COUNT: u32 = 1;
pub const MAX_EPISODE_COUNT: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Immersion,
    Briefing,
    DeepDive,
    Debate,
    Interview,
    Course,
}

impl Mode {
    pub const ALL: [Self; 6] = [
        Self::Immersion,
        Self::Briefing,
        Self::DeepDive,
        Self::Debate,
        Self::Interview,
        Self::Course,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Immersion => "immersion",
            Self::Briefing => "briefing",
            Self::DeepDive => "deep_dive",
            Self::Debate => "debate",
            Self::Interview => "interview",
            Self::Course => "course",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Immersion => "Immersion",
            Self::Briefing => "Briefing",
            Self::DeepDive => "Exploration approfondie",
            Self::Debate => "Débat",
            Self::Interview => "Interview",
            Self::Course => "Cours",
        }
    }
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "immersion" => Ok(Self::Immersion),
            "briefing" => Ok(Self::Briefing),
            "deep_dive" => Ok(Self::DeepDive),
            "debate" => Ok(Self::Debate),
            "interview" => Ok(Self::Interview),
            "course" => Ok(Self::Course),
            _ => Err(format!("Mode de podcast inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundLevel {
    None,
    Light,
    Cinema,
}

impl SoundLevel {
    pub const ALL: [Self; 3] = [Self::None, Self::Light, Self::Cinema];

    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Light => "light",
            Self::Cinema => "cinema",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Aucun",
            Self::Light => "Léger",
            Self::Cinema => "Cinéma",
        }
    }
}

impl FromStr for SoundLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "light" => Ok(Self::Light),
            "cinema" => Ok(Self::Cinema),
            _ => Err(format!("Niveau d'habillage sonore inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceQuality {
    Draft,
    Standard,
    High,
}

impl VoiceQuality {
    #[cfg(test)]
    pub const ALL: [Self; 3] = [Self::Draft, Self::Standard, Self::High];

    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "Brouillon",
            Self::Standard => "Standard",
            Self::High => "Haute",
        }
    }
}

impl FromStr for VoiceQuality {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "draft" => Ok(Self::Draft),
            "standard" => Ok(Self::Standard),
            "high" => Ok(Self::High),
            _ => Err(format!("Qualité vocale inconnue : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    pub id: String,
    pub name: String,
    pub role: String,
    pub personality: String,
    pub voice_description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    pub mode: Mode,
    pub target_minutes: u32,
    pub participants: Vec<Participant>,
    pub episode_count: u32,
    pub tone: String,
    pub audience: String,
    pub language: String,
    pub extra_instructions: String,
    pub sound_level: SoundLevel,
    pub voice_quality: VoiceQuality,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            mode: Mode::DeepDive,
            target_minutes: 15,
            participants: vec![
                Participant {
                    id: "host".to_string(),
                    name: "Claire".to_string(),
                    role: "Animatrice".to_string(),
                    personality: "Curieuse, claire et structurée".to_string(),
                    voice_description: "Voix féminine chaleureuse et posée".to_string(),
                },
                Participant {
                    id: "guest".to_string(),
                    name: "Marc".to_string(),
                    role: "Expert".to_string(),
                    personality: "Pédagogue et nuancé".to_string(),
                    voice_description: "Voix masculine calme et expressive".to_string(),
                },
            ],
            episode_count: 1,
            tone: "naturel et engageant".to_string(),
            audience: "grand public curieux".to_string(),
            language: "fr".to_string(),
            extra_instructions: String::new(),
            sound_level: SoundLevel::Light,
            voice_quality: VoiceQuality::Standard,
        }
    }
}

impl ProjectSettings {
    pub fn is_series(&self) -> bool {
        self.episode_count > 1
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_TARGET_MINUTES..=MAX_TARGET_MINUTES).contains(&self.target_minutes) {
            return Err(format!(
                "La durée cible doit être comprise entre {MIN_TARGET_MINUTES} et {MAX_TARGET_MINUTES} minutes."
            ));
        }

        if !(MIN_EPISODE_COUNT..=MAX_EPISODE_COUNT).contains(&self.episode_count) {
            return Err(format!(
                "Le nombre d'épisodes doit être compris entre {MIN_EPISODE_COUNT} et {MAX_EPISODE_COUNT}."
            ));
        }

        if !(MIN_PARTICIPANTS..=MAX_PARTICIPANTS).contains(&self.participants.len()) {
            return Err(format!(
                "Un projet doit compter entre {MIN_PARTICIPANTS} et {MAX_PARTICIPANTS} participants."
            ));
        }

        let mut seen_ids = HashSet::with_capacity(self.participants.len());
        for (idx, participant) in self.participants.iter().enumerate() {
            let trimmed_id = participant.id.trim();
            if trimmed_id.is_empty() {
                return Err(format!(
                    "L'identifiant du participant n°{} ne peut pas être vide.",
                    idx + 1
                ));
            }
            if !seen_ids.insert(trimmed_id.to_string()) {
                return Err(format!(
                    "L'identifiant de participant « {trimmed_id} » est utilisé plusieurs fois."
                ));
            }
            if participant.name.trim().is_empty() {
                return Err(format!(
                    "Le nom du participant « {trimmed_id} » ne peut pas être vide."
                ));
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: i64,
    pub title: String,
    pub description: String,
    pub settings: ProjectSettings,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Text,
    Pdf,
    Docx,
    TextFile,
    Web,
    Topic,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::TextFile => "text_file",
            Self::Web => "web",
            Self::Topic => "topic",
        }
    }
}

impl FromStr for SourceKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(Self::Text),
            "pdf" => Ok(Self::Pdf),
            "docx" => Ok(Self::Docx),
            "text_file" => Ok(Self::TextFile),
            "web" => Ok(Self::Web),
            "topic" => Ok(Self::Topic),
            _ => Err(format!("Type de source inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub id: i64,
    pub project_id: i64,
    pub kind: SourceKind,
    pub title: String,
    pub origin: String,
    pub content: String,
    pub created_at: i64,
}

impl Source {
    pub fn with_project(mut self, project_id: i64) -> Self {
        self.project_id = project_id;
        self
    }
}

/// Version légère d'une source pour l'interface (sans charger son contenu complet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSummary {
    pub id: i64,
    pub kind: SourceKind,
    pub title: String,
    pub content_chars: usize,
}

/// Version légère d'un épisode Studio pour l'interface (sans charger `script_json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeSummary {
    pub id: i64,
    pub episode_number: i32,
    pub title: String,
    pub status: StudioEpisodeStatus,
    pub has_script: bool,
    pub audio_path: Option<String>,
    pub library_episode_id: Option<i64>,
}

/// Horodatage d'un chapitre écrit dans `<ep>.chapitres.json` et affiché dans l'écran projet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChapterTimestamp {
    pub index: usize,
    pub title: String,
    pub start_s: f64,
    pub start_ms: i64,
}

/// Fichier compagnon `<ep>.chapitres.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeChaptersFile {
    pub version: u32,
    pub episode_title: String,
    pub duration_ms: i64,
    pub chapters: Vec<ChapterTimestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudioEpisodeStatus {
    Draft,
    Scripting,
    ScriptReady,
    Synthesizing,
    Ready,
    Failed,
}

impl StudioEpisodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Scripting => "scripting",
            Self::ScriptReady => "script_ready",
            Self::Synthesizing => "synthesizing",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }
}

impl FromStr for StudioEpisodeStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "draft" => Ok(Self::Draft),
            "scripting" => Ok(Self::Scripting),
            "script_ready" => Ok(Self::ScriptReady),
            "synthesizing" => Ok(Self::Synthesizing),
            "ready" => Ok(Self::Ready),
            "failed" => Ok(Self::Failed),
            _ => Err(format!("Statut d'épisode Studio inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioEpisode {
    pub id: i64,
    pub project_id: i64,
    pub episode_number: i32,
    pub title: String,
    pub status: StudioEpisodeStatus,
    pub script_json: Option<String>,
    pub audio_path: Option<String>,
    pub library_episode_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    AnalyzeSources,
    GenerateOutline,
    GenerateScript,
    SynthesizeAudio,
    MixAudio,
    FullPipeline,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnalyzeSources => "analyze_sources",
            Self::GenerateOutline => "generate_outline",
            Self::GenerateScript => "generate_script",
            Self::SynthesizeAudio => "synthesize_audio",
            Self::MixAudio => "mix_audio",
            Self::FullPipeline => "full_pipeline",
        }
    }
}

impl FromStr for JobKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "analyze_sources" => Ok(Self::AnalyzeSources),
            "generate_outline" => Ok(Self::GenerateOutline),
            "generate_script" => Ok(Self::GenerateScript),
            "synthesize_audio" => Ok(Self::SynthesizeAudio),
            "mix_audio" => Ok(Self::MixAudio),
            "full_pipeline" => Ok(Self::FullPipeline),
            _ => Err(format!("Type de tâche Studio inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

impl FromStr for JobStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(format!("Statut de tâche Studio inconnu : « {s} ».")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub project_id: i64,
    pub episode_id: Option<i64>,
    pub kind: JobKind,
    pub status: JobStatus,
    pub current_step: String,
    pub progress_done: u32,
    pub progress_total: u32,
    pub error: Option<String>,
    pub checkpoint_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_participant(id: &str, name: &str) -> Participant {
        Participant {
            id: id.to_string(),
            name: name.to_string(),
            role: "Intervenant".to_string(),
            personality: "Clair".to_string(),
            voice_description: "Voix posée".to_string(),
        }
    }

    #[test]
    fn enum_text_conversions_roundtrip_and_reject_unknown() {
        for mode in Mode::ALL {
            assert_eq!(Mode::from_str(mode.as_str()).unwrap(), mode);
        }
        assert!(Mode::from_str("inconnu").is_err());

        for level in SoundLevel::ALL {
            assert_eq!(SoundLevel::from_str(level.as_str()).unwrap(), level);
        }
        assert!(SoundLevel::from_str("loud").is_err());

        for q in VoiceQuality::ALL {
            assert_eq!(VoiceQuality::from_str(q.as_str()).unwrap(), q);
        }
        assert!(VoiceQuality::from_str("ultra").is_err());

        for kind in [
            SourceKind::Text,
            SourceKind::Pdf,
            SourceKind::Docx,
            SourceKind::TextFile,
            SourceKind::Web,
            SourceKind::Topic,
        ] {
            assert_eq!(SourceKind::from_str(kind.as_str()).unwrap(), kind);
        }
        assert!(SourceKind::from_str("audio").is_err());

        for status in [
            StudioEpisodeStatus::Draft,
            StudioEpisodeStatus::Scripting,
            StudioEpisodeStatus::ScriptReady,
            StudioEpisodeStatus::Synthesizing,
            StudioEpisodeStatus::Ready,
            StudioEpisodeStatus::Failed,
        ] {
            assert_eq!(
                StudioEpisodeStatus::from_str(status.as_str()).unwrap(),
                status
            );
        }
        assert!(StudioEpisodeStatus::from_str("unknown").is_err());

        for kind in [
            JobKind::AnalyzeSources,
            JobKind::GenerateOutline,
            JobKind::GenerateScript,
            JobKind::SynthesizeAudio,
            JobKind::MixAudio,
            JobKind::FullPipeline,
        ] {
            assert_eq!(JobKind::from_str(kind.as_str()).unwrap(), kind);
        }
        assert!(JobKind::from_str("noop").is_err());

        for status in [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Paused,
            JobStatus::Done,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            assert_eq!(JobStatus::from_str(status.as_str()).unwrap(), status);
        }
        assert!(JobStatus::from_str("aborted").is_err());
    }

    #[test]
    fn settings_serde_roundtrip() {
        let settings = ProjectSettings::default();
        assert!(settings.validate().is_ok());
        let json = serde_json::to_string(&settings).unwrap();
        let decoded: ProjectSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, settings);
    }

    #[test]
    fn settings_validation_boundaries() {
        // target_minutes: 0 invalid, 1 valid, 90 valid, 91 invalid
        let mut s = ProjectSettings::default();
        s.target_minutes = 0;
        assert!(s.validate().is_err());
        s.target_minutes = 1;
        assert!(s.validate().is_ok());
        s.target_minutes = 90;
        assert!(s.validate().is_ok());
        s.target_minutes = 91;
        assert!(s.validate().is_err());

        // episode_count: 0 invalid, 1 valid (single), 2..=12 valid (series), 13 invalid
        let mut s = ProjectSettings::default();
        s.episode_count = 0;
        assert!(s.validate().is_err());
        s.episode_count = 1;
        assert!(s.validate().is_ok());
        assert!(!s.is_series());
        s.episode_count = 2;
        assert!(s.validate().is_ok());
        assert!(s.is_series());
        s.episode_count = 12;
        assert!(s.validate().is_ok());
        s.episode_count = 13;
        assert!(s.validate().is_err());

        // participants: 0 invalid, 1 valid, 4 valid, 5 invalid
        let mut s = ProjectSettings::default();
        s.participants.clear();
        assert!(s.validate().is_err());

        s.participants = vec![sample_participant("p1", "Alice")];
        assert!(s.validate().is_ok());

        s.participants = vec![
            sample_participant("p1", "Alice"),
            sample_participant("p2", "Bob"),
            sample_participant("p3", "Chloé"),
            sample_participant("p4", "David"),
        ];
        assert!(s.validate().is_ok());

        s.participants.push(sample_participant("p5", "Éva"));
        assert!(s.validate().is_err());

        // empty / whitespace participant id
        let mut s = ProjectSettings::default();
        s.participants = vec![sample_participant("   ", "Alice")];
        assert!(s.validate().is_err());

        // duplicate participant ids (including surrounding whitespace)
        let mut s = ProjectSettings::default();
        s.participants = vec![
            sample_participant("host", "Alice"),
            sample_participant(" host ", "Bob"),
        ];
        assert!(s.validate().is_err());

        // empty participant name
        let mut s = ProjectSettings::default();
        s.participants = vec![sample_participant("host", "  ")];
        assert!(s.validate().is_err());
    }
}
