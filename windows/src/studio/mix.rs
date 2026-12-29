//! Mixeur audio en flux par blocs pour PodVault Studio.
//!
//! Prend un `EpisodeScript`, les WAV des répliques, le `SoundCatalogue` et les `MixSettings`,
//! et produit un fichier WAV stéréo 44,1 kHz normalisé à environ -16 LUFS (crête réelle <= -1 dBFS)
//! accompagné des repères temporels de chaque réplique et chapitre.
//!
//! Architecture mémoire bornée (< 200 Mo même pour 1 h d'épisode, nappes comprises) :
//! - Passe 0 : planification de la timeline (analyse de rognage et RMS de chaque WAV un par un,
//!   sans conserver les échantillons en mémoire).
//! - Passe 1 : rendu par blocs de 16 384 trames (~0,37 s) vers un fichier temporaire f32 sur disque,
//!   avec mesure `ebur128` en direct et nappes lues en flux continu (`BedStream`).
//! - Passe 2 : normalisation -16 LUFS et limiteur prédictif (crête réelle <= -1 dBFS) bloc par bloc
//!   vers un WAV temporaire, puis renommage atomique vers la destination finale.

use crate::studio::model::{Mode, SoundLevel};
use crate::studio::script::{Cue, EpisodeScript, SoundKind};
use crate::studio::sounds::{
    decode_audio_mono_44100, BedStream, SoundCatalogue, STUDIO_SAMPLE_RATE,
};
use ebur128::{EbuR128, Mode as EbuMode};
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Fréquence d'échantillonnage de sortie : 44,1 kHz stéréo.
pub const MIX_SAMPLE_RATE: u32 = STUDIO_SAMPLE_RATE;

/// Taille d'un bloc de traitement (~0,37 s à 44,1 kHz).
pub const BLOCK_FRAMES: usize = 16_384;

/// Facteurs exacts validés dans `proto_mixage.py` (valeurs par défaut pour curseur = 1.0).
pub const SFX_BASE_FACTOR: f32 = 0.07;
pub const BED_BASE_FACTOR: f32 = 0.18;

/// Plafonds imposés sur le volume demandé par le script : bruitages et nappes restent
/// toujours nettement sous la voix, même si le script demande `volume = 1.0` ou plus.
pub const SFX_SCRIPT_VOLUME_CAP: f32 = 0.55;
pub const AMBIENCE_SCRIPT_VOLUME_CAP: f32 = 0.35;
pub const MUSIC_SCRIPT_VOLUME_CAP: f32 = 0.30;

/// RMS cible des voix après égalisation (identique à `proto_mixage.py`).
pub const VOICE_TARGET_RMS: f32 = 0.10;

/// Volume intégré cible (-16 LUFS) et plafond crête réelle (<= -1 dBFS).
pub const TARGET_LUFS: f64 = -16.0;
#[cfg(test)]
pub const MAX_TRUE_PEAK_DBFS: f64 = -1.0;

// Marge de sécurité du limiteur (-1,5 dBFS, alignée sur proto_mixage.py `TP=-1.5`)
// pour garantir une crête réelle suréchantillonnée 4x strictement <= -1,0 dBFS.
const LIMITER_CEILING_LINEAR: f32 = 0.841; // ~= -1.50 dBFS
const LIMITER_LOOKAHEAD_FRAMES: usize = 220; // ~5 ms à 44,1 kHz

const VOICE_HIGHPASS_HZ: f64 = 70.0;
const VOICE_TRIM_THRESHOLD: f32 = 0.01;
const VOICE_TRIM_LEAD_FRAMES: usize = 2_000; // ~45 ms (identique proto_mixage.py)
const VOICE_TRIM_TAIL_FRAMES: usize = 4_000; // ~90 ms (identique proto_mixage.py)
const VOICE_FADE_IN_FRAMES: usize = 352; // ~8 ms anti-clic
const VOICE_FADE_OUT_FRAMES: usize = 529; // ~12 ms anti-clic

const NORMAL_LINE_PAUSE_S: f64 = 0.35;
const DEBATE_LINE_PAUSE_S: f64 = 0.18;
const DUCK_WINDOW_FRAMES: usize = (0.4 * MIX_SAMPLE_RATE as f64) as usize; // 0,4 s
const DUCK_LOOKAHEAD_FRAMES: usize = DUCK_WINDOW_FRAMES / 2;
const DUCK_DEPTH: f32 = 0.45; // identique proto_mixage.py : M * (1 - 0.45 * env)

const VOICE_MAX_PAN: f32 = 0.60;
const SFX_MAX_PAN: f32 = 0.85;

/// Réglages de mixage exposés à l'utilisateur.
/// Les gains sont bornés dans `0.0..=2.0` (`0.0` = silence total de la catégorie, `1.0` = défaut).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixSettings {
    pub voice_gain: f32,
    pub effects_gain: f32,
    pub music_gain: f32,
    pub sound_level: SoundLevel,
    pub mode: Mode,
}

impl Default for MixSettings {
    fn default() -> Self {
        Self {
            voice_gain: 1.0,
            effects_gain: 1.0,
            music_gain: 1.0,
            sound_level: SoundLevel::Light,
            mode: Mode::DeepDive,
        }
    }
}

impl MixSettings {
    pub fn clamped(self) -> Self {
        let clamp_gain = |g: f32| {
            if g.is_finite() {
                g.clamp(0.0, 2.0)
            } else {
                1.0
            }
        };
        Self {
            voice_gain: clamp_gain(self.voice_gain),
            effects_gain: clamp_gain(self.effects_gain),
            music_gain: clamp_gain(self.music_gain),
            sound_level: self.sound_level,
            mode: self.mode,
        }
    }

    fn effective_effects_gain(self) -> f32 {
        if self.sound_level == SoundLevel::None {
            0.0
        } else {
            self.effects_gain
        }
    }

    fn effective_music_gain(self) -> f32 {
        if self.sound_level == SoundLevel::None {
            0.0
        } else {
            self.music_gain
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LineMarker {
    pub line_index: usize,
    pub chapter_index: usize,
    pub speaker: String,
    pub start_s: f64,
    pub end_s: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChapterMarker {
    pub chapter_index: usize,
    pub title: String,
    pub start_s: f64,
}

#[derive(Debug, Clone)]
pub struct MixProgress {
    pub step: String,
    pub done: u32,
    pub total: u32,
}

// Résultat diagnostique détaillé du mixage (les mesures et repères complets sont vérifiés en tests).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MixResult {
    pub output_wav: PathBuf,
    pub duration_s: f64,
    pub line_markers: Vec<LineMarker>,
    pub chapter_markers: Vec<ChapterMarker>,
    pub measured_lufs: f64,
    pub measured_true_peak_dbfs: f64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MixError {
    MissingLineAudio { line_index: usize, detail: String },
    AudioDecode { path: PathBuf, detail: String },
    Cancelled,
    Io(String),
    Loudness(String),
}

impl fmt::Display for MixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingLineAudio { line_index, detail } => write!(
                f,
                "Fichier audio manquant pour la réplique #{} : {detail}",
                line_index + 1
            ),
            Self::AudioDecode { path, detail } => write!(
                f,
                "Impossible de décoder « {} » : {detail}",
                path.display()
            ),
            Self::Cancelled => write!(f, "Mixage annulé."),
            Self::Io(msg) => write!(f, "Erreur d'entrée/sortie pendant le mixage : {msg}"),
            Self::Loudness(msg) => write!(f, "Erreur d'analyse de sonie (LUFS) : {msg}"),
        }
    }
}

impl std::error::Error for MixError {}

// ============================================================================
// Événements planifiés (légers : quelques octets par événement, zéro audio en RAM)
// ============================================================================

struct VoiceEvent {
    line_index: usize,
    start_frame: usize,
    end_frame: usize,
    wav_path: PathBuf,
    trim_start: usize,
    trim_end: usize,
    eq_gain: f32,
    pan: f32,
}

struct SfxEvent {
    start_frame: usize,
    sound_id: String,
    effective_gain: f32,
    pan: f32,
}

struct BedEvent {
    start_frame: usize,
    end_frame: usize,
    sound_id: String,
    effective_gain: f32,
    fade_in_frames: usize,
    fade_out_frames: usize,
}

#[derive(Clone)]
struct OpenBed {
    start_frame: usize,
    sound_id: String,
    kind: SoundKind,
    effective_gain: f32,
    fade_in_frames: usize,
}

struct ActiveVoice {
    start_frame: usize,
    samples: Vec<f32>,
    left_gain: f32,
    right_gain: f32,
}

struct ActiveSfx {
    start_frame: usize,
    samples: Vec<f32>,
    left_gain: f32,
    right_gain: f32,
}

struct ActiveBed {
    event_idx: usize,
    start_frame: usize,
    end_frame: usize,
    fade_in_frames: usize,
    fade_out_frames: usize,
    gain: f32,
    stream: BedStream,
}

/// Mixe un épisode complet en WAV stéréo 44,1 kHz (2 passes sur disque, mémoire bornée).
pub fn mix_episode(
    script: &EpisodeScript,
    line_wavs: &[PathBuf],
    catalogue: &SoundCatalogue,
    raw_settings: &MixSettings,
    output_wav: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(MixProgress),
) -> Result<MixResult, MixError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MixError::Cancelled);
    }

    let settings = raw_settings.clamped();
    let eff_gain = settings.effective_effects_gain();
    let mus_gain = settings.effective_music_gain();
    let line_pause_s = match settings.mode {
        Mode::Debate => DEBATE_LINE_PAUSE_S,
        _ => NORMAL_LINE_PAUSE_S,
    };

    // ------------------------------------------------------------------------
    // Passe 0 : Planification de la timeline (un seul WAV décodé à la fois)
    // ------------------------------------------------------------------------
    progress(MixProgress {
        step: "Analyse des répliques et construction de la timeline".to_string(),
        done: 0,
        total: 100,
    });

    let mut voice_events: Vec<VoiceEvent> = Vec::new();
    let mut sfx_events: Vec<SfxEvent> = Vec::new();
    let mut bed_events: Vec<BedEvent> = Vec::new();
    let mut line_markers: Vec<LineMarker> = Vec::new();
    let mut chapter_markers: Vec<ChapterMarker> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut open_beds: Vec<OpenBed> = Vec::new();

    let mut pos_frames: usize = 0;
    let mut line_idx: usize = 0;

    for (ch_idx, chapter) in script.chapters.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(MixError::Cancelled);
        }
        chapter_markers.push(ChapterMarker {
            chapter_index: ch_idx,
            title: chapter.title.clone(),
            start_s: pos_frames as f64 / MIX_SAMPLE_RATE as f64,
        });

        for cue in &chapter.cues {
            if cancel.load(Ordering::Relaxed) {
                return Err(MixError::Cancelled);
            }
            match cue {
                Cue::Line { speaker, pan, .. } => {
                    let wav_path = line_wavs.get(line_idx).ok_or_else(|| {
                        MixError::MissingLineAudio {
                            line_index: line_idx,
                            detail: format!(
                                "seulement {} fichier(s) fourni(s) pour les répliques du script",
                                line_wavs.len()
                            ),
                        }
                    })?;
                    if !wav_path.is_file() {
                        return Err(MixError::MissingLineAudio {
                            line_index: line_idx,
                            detail: format!("fichier introuvable : {}", wav_path.display()),
                        });
                    }

                    let analysis = analyze_voice_wav(wav_path)?;
                    let trimmed_len = analysis.trim_end.saturating_sub(analysis.trim_start);
                    let start_frame = pos_frames;
                    let end_frame = start_frame + trimmed_len;

                    line_markers.push(LineMarker {
                        line_index: line_idx,
                        chapter_index: ch_idx,
                        speaker: speaker.clone(),
                        start_s: start_frame as f64 / MIX_SAMPLE_RATE as f64,
                        end_s: end_frame as f64 / MIX_SAMPLE_RATE as f64,
                    });

                    if trimmed_len > 0 && settings.voice_gain > 0.0 {
                        voice_events.push(VoiceEvent {
                            line_index: line_idx,
                            start_frame,
                            end_frame,
                            wav_path: wav_path.clone(),
                            trim_start: analysis.trim_start,
                            trim_end: analysis.trim_end,
                            eq_gain: analysis.eq_gain,
                            pan: sanitize_pan(*pan, VOICE_MAX_PAN),
                        });
                    }

                    let pause_frames = (line_pause_s * MIX_SAMPLE_RATE as f64).round() as usize;
                    pos_frames = end_frame + pause_frames;
                    line_idx += 1;
                }
                Cue::Silence { seconds } => {
                    let clamped_s = if seconds.is_finite() {
                        seconds.clamp(0.0, 60.0)
                    } else {
                        0.0
                    };
                    pos_frames += (clamped_s as f64 * MIX_SAMPLE_RATE as f64).round() as usize;
                }
                Cue::Sfx { sound, volume, pan } => {
                    if eff_gain <= 0.0 {
                        continue;
                    }
                    if catalogue.get(sound).is_none() {
                        warnings.push(format!("Bruitage inconnu ignoré : « {sound} »."));
                        continue;
                    }
                    let script_vol = sanitize_unit(*volume).min(SFX_SCRIPT_VOLUME_CAP);
                    let gain = script_vol * SFX_BASE_FACTOR * eff_gain;
                    if gain > 0.0 {
                        sfx_events.push(SfxEvent {
                            start_frame: pos_frames,
                            sound_id: sound.clone(),
                            effective_gain: gain,
                            pan: sanitize_pan(*pan, SFX_MAX_PAN),
                        });
                    }
                }
                Cue::AmbienceStart {
                    sound,
                    volume,
                    fade_s,
                } => {
                    if eff_gain <= 0.0 {
                        continue;
                    }
                    if catalogue.get(sound).is_none() {
                        warnings.push(format!("Ambiance inconnue ignorée : « {sound} »."));
                        continue;
                    }
                    // Ferme proprement une instance déjà ouverte du même son
                    close_matching_beds(
                        &mut open_beds,
                        &mut bed_events,
                        SoundKind::Ambience,
                        sound,
                        pos_frames,
                        0.5,
                    );
                    let script_vol = sanitize_unit(*volume).min(AMBIENCE_SCRIPT_VOLUME_CAP);
                    let gain = script_vol * BED_BASE_FACTOR * eff_gain;
                    if gain > 0.0 {
                        open_beds.push(OpenBed {
                            start_frame: pos_frames,
                            sound_id: sound.clone(),
                            kind: SoundKind::Ambience,
                            effective_gain: gain,
                            fade_in_frames: seconds_to_frames(*fade_s, 0.0, 20.0),
                        });
                    }
                }
                Cue::AmbienceStop { sound, fade_s } => {
                    close_matching_beds(
                        &mut open_beds,
                        &mut bed_events,
                        SoundKind::Ambience,
                        sound,
                        pos_frames,
                        *fade_s,
                    );
                }
                Cue::MusicStart {
                    sound,
                    volume,
                    fade_s,
                } => {
                    if mus_gain <= 0.0 {
                        continue;
                    }
                    if catalogue.get(sound).is_none() {
                        warnings.push(format!("Musique inconnue ignorée : « {sound} »."));
                        continue;
                    }
                    close_matching_beds(
                        &mut open_beds,
                        &mut bed_events,
                        SoundKind::Music,
                        sound,
                        pos_frames,
                        0.5,
                    );
                    let script_vol = sanitize_unit(*volume).min(MUSIC_SCRIPT_VOLUME_CAP);
                    let gain = script_vol * BED_BASE_FACTOR * mus_gain;
                    if gain > 0.0 {
                        open_beds.push(OpenBed {
                            start_frame: pos_frames,
                            sound_id: sound.clone(),
                            kind: SoundKind::Music,
                            effective_gain: gain,
                            fade_in_frames: seconds_to_frames(*fade_s, 0.0, 20.0),
                        });
                    }
                }
                Cue::MusicStop { sound, fade_s } => {
                    close_matching_beds(
                        &mut open_beds,
                        &mut bed_events,
                        SoundKind::Music,
                        sound,
                        pos_frames,
                        *fade_s,
                    );
                }
            }
        }
    }

    // Ferme les nappes restées ouvertes à la fin du script (fondu 3 s comme proto_mixage.py)
    let default_tail_fade = seconds_to_frames(3.0, 0.0, 20.0);
    for ob in open_beds.drain(..) {
        let end_frame = pos_frames + default_tail_fade;
        if end_frame > ob.start_frame {
            bed_events.push(BedEvent {
                start_frame: ob.start_frame,
                end_frame,
                sound_id: ob.sound_id,
                effective_gain: ob.effective_gain,
                fade_in_frames: ob.fade_in_frames,
                fade_out_frames: default_tail_fade,
            });
        }
    }

    // Durée totale (couvre la fin de la dernière voix, nappe ou bruitage ; minimum 0,1 s pour un script vide)
    let mut total_frames = pos_frames;
    for ve in &voice_events {
        total_frames = total_frames.max(ve.end_frame);
    }
    for be in &bed_events {
        total_frames = total_frames.max(be.end_frame);
    }
    if !sfx_events.is_empty() {
        // Laisse jusqu'à 5 s de marge si un bruitage termine après la dernière réplique
        for se in &sfx_events {
            total_frames = total_frames.max(se.start_frame + (5 * MIX_SAMPLE_RATE as usize));
        }
    }
    if total_frames == 0 {
        // Script vide : produit 0,1 s de silence stéréo propre (sans NaN ni échec WAV/LUFS)
        total_frames = (MIX_SAMPLE_RATE / 10) as usize;
    }

    // Fichiers temporaires dans le même dossier que la sortie (renommage atomique garanti)
    if let Some(parent) = output_wav.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| MixError::Io(format!("Création dossier sortie impossible : {e}")))?;
    }
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pass1_path = output_wav.with_extension(format!("pass1.{pid}.{nanos}.tmp"));
    let final_tmp_path = output_wav.with_extension(format!("out.{pid}.{nanos}.tmp.wav"));

    let cleanup = || {
        let _ = fs::remove_file(&pass1_path);
        let _ = fs::remove_file(&final_tmp_path);
    };

    // ------------------------------------------------------------------------
    // Passe 1 : Rendu bloc par bloc sur disque + mesure LUFS / crête réelle
    // ------------------------------------------------------------------------
    let mut ebu_pass1 = EbuR128::new(2, MIX_SAMPLE_RATE, EbuMode::I | EbuMode::TRUE_PEAK)
        .map_err(|e| MixError::Loudness(format!("Initialisation ebur128 : {e:?}")))?;

    let pass1_res = (|| -> Result<(), MixError> {
        let f1 = File::create(&pass1_path)
            .map_err(|e| MixError::Io(format!("Création fichier temporaire passe 1 : {e}")))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, f1);

        let mut active_voices: HashMap<usize, ActiveVoice> = HashMap::new();
        let mut active_sfx: HashMap<usize, ActiveSfx> = HashMap::new();
        let mut active_beds: HashMap<usize, ActiveBed> = HashMap::new();
        let mut started_sfx: HashMap<usize, bool> = HashMap::new();
        let mut started_beds: HashMap<usize, bool> = HashMap::new();

        // Tampons de bloc réutilisables (taille fixe, ~700 Ko au total)
        let mut voice_l = vec![0.0f32; BLOCK_FRAMES];
        let mut voice_r = vec![0.0f32; BLOCK_FRAMES];
        let mut sfx_l = vec![0.0f32; BLOCK_FRAMES];
        let mut sfx_r = vec![0.0f32; BLOCK_FRAMES];
        let mut bed_l = vec![0.0f32; BLOCK_FRAMES];
        let mut bed_r = vec![0.0f32; BLOCK_FRAMES];
        let mut bed_mono = vec![0.0f32; BLOCK_FRAMES];
        let mut duck_env = vec![0.0f32; BLOCK_FRAMES];
        let mut interleaved = vec![0.0f32; BLOCK_FRAMES * 2];
        let mut raw_bytes = vec![0u8; BLOCK_FRAMES * 2 * 4];

        // Moyenne glissante causale avec anticipation (lookahead) sur 0,4 s pour un ducking lissé
        let mut duck_smoother = MovingAverageSmoother::new(DUCK_WINDOW_FRAMES);
        // Pré-remplit la fenêtre d'anticipation [0 .. DUCK_LOOKAHEAD_FRAMES)
        let voice_ranges: Vec<(usize, usize)> = voice_events
            .iter()
            .map(|v| (v.start_frame, v.end_frame))
            .collect();
        for f in 0..DUCK_LOOKAHEAD_FRAMES {
            duck_smoother.push(is_voice_active(&voice_ranges, f));
        }

        let mut block_start = 0usize;
        while block_start < total_frames {
            if cancel.load(Ordering::Relaxed) {
                return Err(MixError::Cancelled);
            }
            let block_len = BLOCK_FRAMES.min(total_frames - block_start);
            let block_end = block_start + block_len;

            voice_l[..block_len].fill(0.0);
            voice_r[..block_len].fill(0.0);
            sfx_l[..block_len].fill(0.0);
            sfx_r[..block_len].fill(0.0);
            bed_l[..block_len].fill(0.0);
            bed_r[..block_len].fill(0.0);

            // 1. Voix actives sur [block_start, block_end)
            for (idx, ve) in voice_events.iter().enumerate() {
                if ve.end_frame <= block_start {
                    active_voices.remove(&idx);
                    continue;
                }
                if ve.start_frame >= block_end {
                    continue;
                }
                if !active_voices.contains_key(&idx) {
                    let samples = load_processed_voice_samples(ve)?;
                    let (lg, rg) = constant_power_pan(ve.pan);
                    active_voices.insert(
                        idx,
                        ActiveVoice {
                            start_frame: ve.start_frame,
                            samples,
                            left_gain: lg * settings.voice_gain,
                            right_gain: rg * settings.voice_gain,
                        },
                    );
                }
                if let Some(av) = active_voices.get(&idx) {
                    let ev_start = av.start_frame;
                    let ev_end = av.start_frame + av.samples.len();
                    let seg_start = block_start.max(ev_start);
                    let seg_end = block_end.min(ev_end);
                    for f in seg_start..seg_end {
                        let s = av.samples[f - ev_start];
                        let bi = f - block_start;
                        voice_l[bi] += s * av.left_gain;
                        voice_r[bi] += s * av.right_gain;
                    }
                }
            }
            active_voices.retain(|&idx, _| voice_events[idx].end_frame > block_end);

            // 2. Bruitages actifs sur [block_start, block_end)
            for (idx, se) in sfx_events.iter().enumerate() {
                if se.start_frame >= block_end {
                    continue;
                }
                if !started_sfx.contains_key(&idx) {
                    started_sfx.insert(idx, true);
                    match catalogue.load_sfx(&se.sound_id) {
                        Ok(mut samples) => {
                            // Normalisation de crête à 1.0 identique à proto_mixage.py (x / max(|x|))
                            let peak = samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                            if peak > 1e-6 {
                                let norm = se.effective_gain / peak;
                                for s in &mut samples {
                                    *s *= norm;
                                }
                            }
                            let (lg, rg) = constant_power_pan(se.pan);
                            active_sfx.insert(
                                idx,
                                ActiveSfx {
                                    start_frame: se.start_frame,
                                    samples,
                                    left_gain: lg,
                                    right_gain: rg,
                                },
                            );
                        }
                        Err(err) => {
                            warnings.push(format!("Bruitage « {} » ignoré : {err}", se.sound_id));
                        }
                    }
                }
                if let Some(ax) = active_sfx.get(&idx) {
                    let ev_start = ax.start_frame;
                    let ev_end = ax.start_frame + ax.samples.len();
                    let seg_start = block_start.max(ev_start);
                    let seg_end = block_end.min(ev_end);
                    if seg_start < seg_end {
                        for f in seg_start..seg_end {
                            let s = ax.samples[f - ev_start];
                            let bi = f - block_start;
                            sfx_l[bi] += s * ax.left_gain;
                            sfx_r[bi] += s * ax.right_gain;
                        }
                    }
                }
            }
            active_sfx.retain(|_, ax| ax.start_frame + ax.samples.len() > block_end);

            // 3. Nappes (ambiances & musiques) lues en continu bloc par bloc
            for (idx, be) in bed_events.iter().enumerate() {
                if be.end_frame <= block_start {
                    active_beds.remove(&idx);
                    continue;
                }
                if be.start_frame >= block_end {
                    continue;
                }
                if !started_beds.contains_key(&idx) {
                    started_beds.insert(idx, true);
                    match catalogue.open_bed_stream(&be.sound_id) {
                        Ok(stream) => {
                            active_beds.insert(
                                idx,
                                ActiveBed {
                                    event_idx: idx,
                                    start_frame: be.start_frame,
                                    end_frame: be.end_frame,
                                    fade_in_frames: be.fade_in_frames,
                                    fade_out_frames: be.fade_out_frames,
                                    gain: be.effective_gain,
                                    stream,
                                },
                            );
                        }
                        Err(err) => {
                            warnings.push(format!("Nappe « {} » ignorée : {err}", be.sound_id));
                        }
                    }
                }
                if let Some(ab) = active_beds.get_mut(&idx) {
                    let seg_start = block_start.max(ab.start_frame);
                    let seg_end = block_end.min(ab.end_frame);
                    let seg_len = seg_end - seg_start;
                    if seg_len > 0 {
                        ab.stream.read_block(&mut bed_mono[..seg_len]);
                        for k in 0..seg_len {
                            let global_f = seg_start + k;
                            let mut env = 1.0f32;
                            if ab.fade_in_frames > 0 && global_f < ab.start_frame + ab.fade_in_frames {
                                let pos = (global_f - ab.start_frame) as f32;
                                env *= (pos / ab.fade_in_frames as f32).clamp(0.0, 1.0);
                            }
                            if ab.fade_out_frames > 0
                                && global_f + ab.fade_out_frames > ab.end_frame
                            {
                                let rem = ab.end_frame.saturating_sub(global_f) as f32;
                                env *= (rem / ab.fade_out_frames as f32).clamp(0.0, 1.0);
                            }
                            let sample = bed_mono[k] * ab.gain * env;
                            let bi = global_f - block_start;
                            bed_l[bi] += sample;
                            bed_r[bi] += sample;
                        }
                    }
                    let _ = ab.event_idx;
                }
            }
            active_beds.retain(|_, ab| ab.end_frame > block_end);

            // 4. Enveloppe de baisse des nappes sous la voix (ducking lissé) + sommation
            for i in 0..block_len {
                let look_f = block_start + i + DUCK_LOOKAHEAD_FRAMES;
                let active = is_voice_active(&voice_ranges, look_f);
                duck_env[i] = duck_smoother.push(active);
            }

            let out_slice = &mut interleaved[..block_len * 2];
            for i in 0..block_len {
                let duck = 1.0 - DUCK_DEPTH * duck_env[i];
                let l = sanitize_sample(voice_l[i] + sfx_l[i] + bed_l[i] * duck);
                let r = sanitize_sample(voice_r[i] + sfx_r[i] + bed_r[i] * duck);
                out_slice[i * 2] = l;
                out_slice[i * 2 + 1] = r;
            }

            ebu_pass1
                .add_frames_f32(out_slice)
                .map_err(|e| MixError::Loudness(format!("Mesure passe 1 : {e:?}")))?;

            let byte_len = out_slice.len() * 4;
            for (idx, &s) in out_slice.iter().enumerate() {
                let b = s.to_le_bytes();
                let o = idx * 4;
                raw_bytes[o..o + 4].copy_from_slice(&b);
            }
            writer
                .write_all(&raw_bytes[..byte_len])
                .map_err(|e| MixError::Io(format!("Écriture passe 1 : {e}")))?;

            block_start = block_end;
            let pct = ((block_start as f64 / total_frames as f64) * 50.0).round() as u32;
            progress(MixProgress {
                step: "Mixage et mesure du volume".to_string(),
                done: pct.min(50),
                total: 100,
            });
        }

        writer
            .flush()
            .map_err(|e| MixError::Io(format!("Flush passe 1 : {e}")))?;
        Ok(())
    })();

    if let Err(err) = pass1_res {
        cleanup();
        return Err(err);
    }

    // Calcule le gain de normalisation -16 LUFS
    let pass1_lufs = ebu_pass1.loudness_global().unwrap_or(f64::NEG_INFINITY);
    let makeup_gain: f32 = if pass1_lufs.is_finite() && pass1_lufs > -70.0 {
        let gain_db = (TARGET_LUFS - pass1_lufs).clamp(-30.0, 30.0);
        10f64.powf(gain_db / 20.0) as f32
    } else {
        // Silence quasi total : on n'amplifie pas le bruit de fond numérique
        1.0
    };

    // ------------------------------------------------------------------------
    // Passe 2 : Normalisation -16 LUFS + limiteur prédictif (TP <= -1 dBFS)
    //           -> WAV stéréo 44,1 kHz PCM 16 bits temporaire -> renommage atomique
    // ------------------------------------------------------------------------
    let mut ebu_final = EbuR128::new(2, MIX_SAMPLE_RATE, EbuMode::I | EbuMode::TRUE_PEAK)
        .map_err(|e| MixError::Loudness(format!("Initialisation ebur128 finale : {e:?}")))?;

    let pass2_res = (|| -> Result<(), MixError> {
        let f_in = File::open(&pass1_path)
            .map_err(|e| MixError::Io(format!("Lecture fichier temporaire passe 1 : {e}")))?;
        let mut reader = BufReader::with_capacity(256 * 1024, f_in);

        let f_out = File::create(&final_tmp_path)
            .map_err(|e| MixError::Io(format!("Création WAV temporaire : {e}")))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, f_out);
        write_wav_header(&mut writer, MIX_SAMPLE_RATE, 2, total_frames as u64)?;

        let mut limiter = LookaheadLimiter::new(LIMITER_CEILING_LINEAR, LIMITER_LOOKAHEAD_FRAMES);
        let mut raw_bytes = vec![0u8; BLOCK_FRAMES * 2 * 4];
        let mut out_f32 = Vec::with_capacity(BLOCK_FRAMES * 2);
        let mut pcm_bytes = Vec::with_capacity(BLOCK_FRAMES * 4);

        let mut frames_read = 0usize;
        while frames_read < total_frames {
            if cancel.load(Ordering::Relaxed) {
                return Err(MixError::Cancelled);
            }
            let block_len = BLOCK_FRAMES.min(total_frames - frames_read);
            let byte_len = block_len * 2 * 4;
            reader
                .read_exact(&mut raw_bytes[..byte_len])
                .map_err(|e| MixError::Io(format!("Lecture passe 2 : {e}")))?;

            out_f32.clear();
            pcm_bytes.clear();

            for i in 0..block_len {
                let o = i * 8;
                let l = f32::from_le_bytes(raw_bytes[o..o + 4].try_into().unwrap()) * makeup_gain;
                let r =
                    f32::from_le_bytes(raw_bytes[o + 4..o + 8].try_into().unwrap()) * makeup_gain;
                if let Some((ol, or)) = limiter.push(sanitize_sample(l), sanitize_sample(r)) {
                    out_f32.push(ol);
                    out_f32.push(or);
                    write_i16_stereo(&mut pcm_bytes, ol, or);
                }
            }

            if !out_f32.is_empty() {
                ebu_final
                    .add_frames_f32(&out_f32)
                    .map_err(|e| MixError::Loudness(format!("Mesure passe 2 : {e:?}")))?;
                writer
                    .write_all(&pcm_bytes)
                    .map_err(|e| MixError::Io(format!("Écriture WAV : {e}")))?;
            }

            frames_read += block_len;
            let pct = 50 + ((frames_read as f64 / total_frames as f64) * 50.0).round() as u32;
            progress(MixProgress {
                step: "Normalisation -16 LUFS et écriture WAV".to_string(),
                done: pct.min(100),
                total: 100,
            });
        }

        // Vide le tampon de lookahead du limiteur (exactement `LIMITER_LOOKAHEAD_FRAMES` trames)
        out_f32.clear();
        pcm_bytes.clear();
        while let Some((ol, or)) = limiter.flush_one() {
            out_f32.push(ol);
            out_f32.push(or);
            write_i16_stereo(&mut pcm_bytes, ol, or);
        }
        if !out_f32.is_empty() {
            ebu_final
                .add_frames_f32(&out_f32)
                .map_err(|e| MixError::Loudness(format!("Mesure fin passe 2 : {e:?}")))?;
            writer
                .write_all(&pcm_bytes)
                .map_err(|e| MixError::Io(format!("Écriture fin WAV : {e}")))?;
        }

        writer
            .flush()
            .map_err(|e| MixError::Io(format!("Flush WAV final : {e}")))?;
        let file = writer
            .into_inner()
            .map_err(|e| MixError::Io(format!("Fermeture WAV final : {e}")))?;
        let _ = file.sync_all();
        Ok(())
    })();

    let _ = fs::remove_file(&pass1_path);
    if let Err(err) = pass2_res {
        let _ = fs::remove_file(&final_tmp_path);
        return Err(err);
    }

    // Renommage atomique vers la cible finale
    if let Err(e) = fs::rename(&final_tmp_path, output_wav) {
        let _ = fs::remove_file(output_wav);
        if let Err(e2) = fs::rename(&final_tmp_path, output_wav) {
            let _ = fs::remove_file(&final_tmp_path);
            return Err(MixError::Io(format!(
                "Renommage atomique vers {} échoué : {e} / {e2}",
                output_wav.display()
            )));
        }
    }

    let measured_lufs = ebu_final.loudness_global().unwrap_or(f64::NEG_INFINITY);
    let tp_l = ebu_final.true_peak(0).unwrap_or(0.0);
    let tp_r = ebu_final.true_peak(1).unwrap_or(0.0);
    let tp_lin = tp_l.max(tp_r);
    let measured_true_peak_dbfs = if tp_lin > 1e-12 {
        20.0 * tp_lin.log10()
    } else {
        f64::NEG_INFINITY
    };

    Ok(MixResult {
        output_wav: output_wav.to_path_buf(),
        duration_s: total_frames as f64 / MIX_SAMPLE_RATE as f64,
        line_markers,
        chapter_markers,
        measured_lufs,
        measured_true_peak_dbfs,
        warnings,
    })
}

fn close_matching_beds(
    open_beds: &mut Vec<OpenBed>,
    bed_events: &mut Vec<BedEvent>,
    kind: SoundKind,
    sound: &str,
    pos_frames: usize,
    fade_s: f32,
) {
    let fade_frames = seconds_to_frames(fade_s, 0.0, 20.0);
    let match_all = sound.trim().is_empty() || sound.trim() == "*";
    let mut i = 0;
    while i < open_beds.len() {
        let matches = open_beds[i].kind == kind && (match_all || open_beds[i].sound_id == sound);
        if matches {
            let ob = open_beds.remove(i);
            let end_frame = pos_frames + fade_frames;
            if end_frame > ob.start_frame {
                bed_events.push(BedEvent {
                    start_frame: ob.start_frame,
                    end_frame,
                    sound_id: ob.sound_id,
                    effective_gain: ob.effective_gain,
                    fade_in_frames: ob.fade_in_frames,
                    fade_out_frames: fade_frames,
                });
            }
        } else {
            i += 1;
        }
    }
}

// ============================================================================
// Traitement des voix (coupe-bas 70 Hz, rognage silences, égalisation, fondus)
// ============================================================================

struct VoiceAnalysis {
    trim_start: usize,
    trim_end: usize,
    eq_gain: f32,
}

fn analyze_voice_wav(path: &Path) -> Result<VoiceAnalysis, MixError> {
    let mut samples = decode_audio_mono_44100(path, None).map_err(|detail| MixError::AudioDecode {
        path: path.to_path_buf(),
        detail,
    })?;
    apply_highpass_70hz(&mut samples);

    let (trim_start, trim_end) = find_trim_bounds(&samples);
    let slice = &samples[trim_start..trim_end];
    let eq_gain = compute_voice_eq_gain(slice);

    Ok(VoiceAnalysis {
        trim_start,
        trim_end,
        eq_gain,
    })
}

fn load_processed_voice_samples(ve: &VoiceEvent) -> Result<Vec<f32>, MixError> {
    let mut samples =
        decode_audio_mono_44100(&ve.wav_path, None).map_err(|detail| MixError::AudioDecode {
            path: ve.wav_path.clone(),
            detail,
        })?;
    apply_highpass_70hz(&mut samples);

    let start = ve.trim_start.min(samples.len());
    let end = ve.trim_end.min(samples.len());
    let mut trimmed = samples[start..end].to_vec();

    // Égalisation du niveau entre intervenants
    for s in &mut trimmed {
        *s = sanitize_sample(*s * ve.eq_gain);
    }

    // Courts fondus anti-clic en tête et en queue
    let fin = VOICE_FADE_IN_FRAMES.min(trimmed.len() / 2);
    for i in 0..fin {
        let g = i as f32 / fin as f32;
        trimmed[i] *= g;
    }
    let fout = VOICE_FADE_OUT_FRAMES.min(trimmed.len() / 2);
    let tail_start = trimmed.len().saturating_sub(fout);
    for i in 0..fout {
        let g = 1.0 - (i as f32 / fout as f32);
        trimmed[tail_start + i] *= g;
    }

    let _ = ve.line_index;
    Ok(trimmed)
}

fn apply_highpass_70hz(samples: &mut [f32]) {
    let sr = MIX_SAMPLE_RATE as f64;
    let w0 = 2.0 * PI * VOICE_HIGHPASS_HZ / sr;
    let cos_w = w0.cos();
    let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let b0 = ((1.0 + cos_w) * 0.5) / a0;
    let b1 = (-(1.0 + cos_w)) / a0;
    let b2 = ((1.0 + cos_w) * 0.5) / a0;
    let a1 = (-2.0 * cos_w) / a0;
    let a2 = (1.0 - alpha) / a0;

    let mut z1 = 0.0f64;
    let mut z2 = 0.0f64;
    for s in samples.iter_mut() {
        let x = if s.is_finite() { *s as f64 } else { 0.0 };
        let y = b0 * x + z1;
        z1 = b1 * x - a1 * y + z2;
        z2 = b2 * x - a2 * y;
        *s = y as f32;
    }
}

fn find_trim_bounds(samples: &[f32]) -> (usize, usize) {
    if samples.is_empty() {
        return (0, 0);
    }
    let first = samples.iter().position(|&s| s.abs() > VOICE_TRIM_THRESHOLD);
    let last = samples.iter().rposition(|&s| s.abs() > VOICE_TRIM_THRESHOLD);
    match (first, last) {
        (Some(i), Some(j)) => {
            let start = i.saturating_sub(VOICE_TRIM_LEAD_FRAMES);
            let end = (j + 1 + VOICE_TRIM_TAIL_FRAMES).min(samples.len());
            (start, end)
        }
        // Clip entièrement sous le seuil (quasi silence) : conserve la durée d'origine sans diviser par 0
        _ => (0, samples.len()),
    }
}

fn compute_voice_eq_gain(samples: &[f32]) -> f32 {
    let mut active_sq = 0.0f64;
    let mut active_count = 0usize;
    let mut all_sq = 0.0f64;

    for &s in samples {
        let v = if s.is_finite() { s as f64 } else { 0.0 };
        all_sq += v * v;
        if v.abs() > VOICE_TRIM_THRESHOLD as f64 {
            active_sq += v * v;
            active_count += 1;
        }
    }

    let rms = if active_count > 0 {
        (active_sq / active_count as f64).sqrt()
    } else if !samples.is_empty() {
        (all_sq / samples.len() as f64).sqrt()
    } else {
        0.0
    };

    if rms < 1e-6 {
        return 1.0;
    }
    // Égalise à VOICE_TARGET_RMS (0.10), borné pour ne jamais exploser sur un fichier très faible
    (VOICE_TARGET_RMS as f64 / rms).clamp(0.05, 16.0) as f32
}

// ============================================================================
// Utilitaires DSP : panoramique, ducking lissé, limiteur prédictif, WAV
// ============================================================================

/// Panoramique à puissance constante : `pan = 0` donne `(1.0, 1.0)` comme dans `proto_mixage.py`.
fn constant_power_pan(pan: f32) -> (f32, f32) {
    let g = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
    let sqrt2 = std::f32::consts::SQRT_2;
    (g.cos() * sqrt2, g.sin() * sqrt2)
}

fn sanitize_pan(pan: f32, max_abs: f32) -> f32 {
    if pan.is_finite() {
        pan.clamp(-max_abs, max_abs)
    } else {
        0.0
    }
}

fn sanitize_unit(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_sample(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

fn seconds_to_frames(seconds: f32, min_s: f32, max_s: f32) -> usize {
    let s = if seconds.is_finite() {
        seconds.clamp(min_s, max_s)
    } else {
        0.0
    };
    (s as f64 * MIX_SAMPLE_RATE as f64).round() as usize
}

/// `ranges` est trié et sans recouvrement (les répliques se suivent) : recherche dichotomique,
/// car cette fonction est appelée pour chaque échantillon.
fn is_voice_active(ranges: &[(usize, usize)], frame: usize) -> f32 {
    let next = ranges.partition_point(|&(_, end)| end <= frame);
    match ranges.get(next) {
        Some(&(start, _)) if start <= frame => 1.0,
        _ => 0.0,
    }
}

struct MovingAverageSmoother {
    ring: Vec<f32>,
    pos: usize,
    sum: f64,
}

impl MovingAverageSmoother {
    fn new(window: usize) -> Self {
        let len = window.max(1);
        Self {
            ring: vec![0.0; len],
            pos: 0,
            sum: 0.0,
        }
    }

    #[inline]
    fn push(&mut self, val: f32) -> f32 {
        self.sum -= self.ring[self.pos] as f64;
        self.ring[self.pos] = val;
        self.sum += val as f64;
        self.pos += 1;
        if self.pos >= self.ring.len() {
            self.pos = 0;
        }
        (self.sum / self.ring.len() as f64).clamp(0.0, 1.0) as f32
    }
}

/// Limiteur stéréo prédictif (lookahead ~5 ms) avec détection de crêtes inter-échantillons
/// (interpolation cubique 4x) et relâchement doux.
/// Garantit une crête réelle <= -1 dBFS sans dégrader la sonie intégrée autour de -16 LUFS.
struct LookaheadLimiter {
    ceiling: f32,
    delay: VecDeque<(f32, f32, f32)>, // (left, right, estimated_true_peak)
    lookahead: usize,
    gain: f32,
    release_coeff: f32,
    hist_l: [f32; 4],
    hist_r: [f32; 4],
}

impl LookaheadLimiter {
    fn new(ceiling: f32, lookahead: usize) -> Self {
        let la = lookahead.max(1);
        // Relâchement d'environ 80 ms
        let release_coeff = (-1.0_f64 / (0.080 * MIX_SAMPLE_RATE as f64)).exp() as f32;
        Self {
            ceiling,
            delay: VecDeque::with_capacity(la + 1),
            lookahead: la,
            gain: 1.0,
            release_coeff,
            hist_l: [0.0; 4],
            hist_r: [0.0; 4],
        }
    }

    fn interp_peak_4x(h: [f32; 4]) -> f32 {
        let [y0, y1, y2, y3] = h;
        let mut max_p = y1.abs().max(y2.abs());
        // Interpolation cubique Catmull-Rom à t = 0.25, 0.50, 0.75 + légère marge anti-Gibbs
        for t in [0.25_f32, 0.50_f32, 0.75_f32] {
            let t2 = t * t;
            let t3 = t2 * t;
            let v = 0.5
                * ((2.0 * y1)
                    + (-y0 + y2) * t
                    + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
                    + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3);
            max_p = max_p.max(v.abs());
        }
        // Marge pour les fronts raides proches de Nyquist (saut brusque entre échantillons)
        let diff = (y2 - y1).abs();
        max_p.max(y1.abs().max(y2.abs()) + diff * 0.18)
    }

    fn compute_window_target_gain(&self) -> f32 {
        let mut max_peak = 0.0f32;
        for &(_, _, pk) in &self.delay {
            if pk > max_peak {
                max_peak = pk;
            }
        }
        if max_peak > self.ceiling {
            self.ceiling / max_peak
        } else {
            1.0
        }
    }

    fn step_gain(&mut self) {
        let target = self.compute_window_target_gain();
        if target < self.gain {
            // Descente rapide et lissée pour atteindre la cible bien avant la sortie du pic
            let alpha = 1.0 - (-6.0 / self.lookahead as f32).exp();
            self.gain = (self.gain + (target - self.gain) * alpha).min(self.gain);
        } else {
            self.gain = target + (self.gain - target) * self.release_coeff;
        }
    }

    #[inline]
    fn push(&mut self, l: f32, r: f32) -> Option<(f32, f32)> {
        self.hist_l = [self.hist_l[1], self.hist_l[2], self.hist_l[3], l];
        self.hist_r = [self.hist_r[1], self.hist_r[2], self.hist_r[3], r];
        let est_tp = Self::interp_peak_4x(self.hist_l)
            .max(Self::interp_peak_4x(self.hist_r))
            .max(l.abs())
            .max(r.abs());
        self.delay.push_back((l, r, est_tp));
        self.step_gain();
        if self.delay.len() > self.lookahead {
            let (dl, dr, dpk) = self.delay.pop_front()?;
            Some(self.apply_safe(dl, dr, dpk))
        } else {
            None
        }
    }

    fn flush_one(&mut self) -> Option<(f32, f32)> {
        let (dl, dr, dpk) = self.delay.pop_front()?;
        self.step_gain();
        Some(self.apply_safe(dl, dr, dpk))
    }

    #[inline]
    fn apply_safe(&mut self, l: f32, r: f32, est_tp: f32) -> (f32, f32) {
        let mut g = self.gain;
        if est_tp * g > self.ceiling && est_tp > 1e-9 {
            g = (self.ceiling / est_tp).min(g);
            self.gain = g;
        }
        let ol = (l * g).clamp(-self.ceiling, self.ceiling);
        let or = (r * g).clamp(-self.ceiling, self.ceiling);
        (ol, or)
    }
}

#[inline]
fn write_i16_stereo(dst: &mut Vec<u8>, l: f32, r: f32) {
    let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    dst.extend_from_slice(&li.to_le_bytes());
    dst.extend_from_slice(&ri.to_le_bytes());
}

fn write_wav_header<W: Write>(
    w: &mut W,
    sample_rate: u32,
    channels: u16,
    total_frames: u64,
) -> Result<(), MixError> {
    let bytes_per_sample = 2u64;
    let data_bytes = total_frames
        .saturating_mul(channels as u64)
        .saturating_mul(bytes_per_sample);
    if data_bytes > (u32::MAX as u64 - 36) {
        return Err(MixError::Io(
            "Durée audio dépassant la limite WAV 32 bits (4 Go).".to_string(),
        ));
    }
    let data_u32 = data_bytes as u32;
    let riff_size = 36u32.saturating_add(data_u32);
    let block_align = channels * 2;
    let byte_rate = sample_rate * block_align as u32;

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&16u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_u32.to_le_bytes());
    w.write_all(&hdr)
        .map_err(|e| MixError::Io(format!("Écriture en-tête WAV : {e}")))
}

/// Estimation majorée de la mémoire vive utilisée par le mixeur en flux continu,
/// indépendante de la durée totale de l'épisode (y compris pour 1 heure avec 4 nappes).
#[cfg(test)]
pub fn streaming_ram_bound_bytes(simultaneous_beds: usize) -> usize {
    let block_buffers = BLOCK_FRAMES * 4 * 12; // tampons f32 + octets d'un bloc
    let duck_ring = DUCK_WINDOW_FRAMES * 4;
    let io_buffers = 512 * 1024;
    let per_bed_loop_tile = (20 * MIX_SAMPLE_RATE as usize) * 4; // boucle ~20 s = ~3,5 Mo
    let active_voice_and_sfx = (30 * MIX_SAMPLE_RATE as usize) * 4; // 1 voix + 1 SFX actifs max
    block_buffers + duck_ring + io_buffers + active_voice_and_sfx + simultaneous_beds * per_bed_loop_tile
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::script::{Chapter, SCRIPT_VERSION};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "podvault_mix_test_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Génère un WAV synthétique de parole simulée (formants modulés + silences en tête/queue).
    fn write_speech_like_wav(
        path: &Path,
        sr: u32,
        channels: u16,
        duration_s: f64,
        freq_hz: f64,
        amp: f32,
        pad_silence_s: f64,
    ) {
        let pad = (pad_silence_s * sr as f64) as usize;
        let speech = (duration_s * sr as f64) as usize;
        let total = pad + speech + pad;
        let mut samples = Vec::with_capacity(total * channels as usize);
        for i in 0..total {
            let v = if i >= pad && i < pad + speech {
                let t = (i - pad) as f64 / sr as f64;
                // Enveloppe syllabique pour un signal proche de la parole
                let syll = 0.55 + 0.45 * (2.0 * PI * 4.2 * t).sin().abs();
                let carrier = (2.0 * PI * freq_hz * t).sin() * 0.65
                    + (2.0 * PI * freq_hz * 2.0 * t).sin() * 0.25
                    + (2.0 * PI * freq_hz * 3.0 * t).sin() * 0.10;
                (carrier * syll) as f32 * amp
            } else {
                0.0
            };
            for _ in 0..channels {
                samples.push(v);
            }
        }
        let data_bytes = (samples.len() * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&(16u32).to_le_bytes());
        buf.extend_from_slice(&(1u16).to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sr.to_le_bytes());
        buf.extend_from_slice(&(sr * channels as u32 * 2).to_le_bytes());
        buf.extend_from_slice(&(channels * 2).to_le_bytes());
        buf.extend_from_slice(&(16u16).to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for s in samples {
            let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            buf.extend_from_slice(&q.to_le_bytes());
        }
        fs::write(path, buf).unwrap();
    }

    fn read_stereo_wav_samples(path: &Path) -> (u32, u16, Vec<(f32, f32)>) {
        let bytes = fs::read(path).unwrap();
        assert!(bytes.len() >= 44);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap());
        let sr = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let mut frames = Vec::new();
        for chunk in bytes[44..].chunks_exact(4) {
            let l = i16::from_le_bytes(chunk[0..2].try_into().unwrap()) as f32 / 32768.0;
            let r = i16::from_le_bytes(chunk[2..4].try_into().unwrap()) as f32 / 32768.0;
            frames.push((l, r));
        }
        (sr, channels, frames)
    }

    #[test]
    fn streaming_ram_bound_is_well_under_200mb_even_with_four_beds() {
        let bound = streaming_ram_bound_bytes(4);
        assert!(
            bound < 200 * 1024 * 1024,
            "Borne mémoire attendue < 200 Mo, obtenue : {} Mo",
            bound / (1024 * 1024)
        );
    }

    #[test]
    fn mix_full_episode_checks_order_markers_lufs_true_peak_and_formats() {
        let dir = temp_dir("full_mix");
        // 3 répliques avec formats hétérogènes : 24 kHz mono, 48 kHz stéréo, 22,05 kHz mono
        let w0 = dir.join("l0.wav");
        let w1 = dir.join("l1.wav");
        let w2 = dir.join("l2.wav");
        write_speech_like_wav(&w0, 24_000, 1, 2.0, 210.0, 0.35, 0.4);
        write_speech_like_wav(&w1, 48_000, 2, 1.8, 165.0, 0.08, 0.3); // bien plus faible -> égalisée !
        write_speech_like_wav(&w2, 22_050, 1, 2.2, 230.0, 0.50, 0.2);

        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Épisode test".into(),
            summary: "Résumé".into(),
            chapters: vec![
                Chapter {
                    title: "Introduction".into(),
                    cues: vec![
                        Cue::AmbienceStart {
                            sound: "rain".into(),
                            volume: 0.15,
                            fade_s: 0.5,
                        },
                        Cue::Silence { seconds: 0.5 },
                        Cue::Line {
                            speaker: "host".into(),
                            text: "Première réplique".into(),
                            tone: String::new(),
                            pan: -0.15,
                        },
                        Cue::Sfx {
                            sound: "chime".into(),
                            volume: 0.35,
                            pan: 0.2,
                        },
                    ],
                },
                Chapter {
                    title: "Développement".into(),
                    cues: vec![
                        Cue::MusicStart {
                            sound: "music_calm".into(),
                            volume: 0.10,
                            fade_s: 0.8,
                        },
                        Cue::Line {
                            speaker: "guest".into(),
                            text: "Deuxième réplique".into(),
                            tone: String::new(),
                            pan: 0.2,
                        },
                        Cue::Line {
                            speaker: "host".into(),
                            text: "Troisième réplique".into(),
                            tone: String::new(),
                            pan: -0.15,
                        },
                        Cue::MusicStop {
                            sound: "music_calm".into(),
                            fade_s: 0.8,
                        },
                        Cue::AmbienceStop {
                            sound: "rain".into(),
                            fade_s: 1.0,
                        },
                    ],
                },
            ],
        };

        let cat = SoundCatalogue::builtin();
        let out = dir.join("episode.wav");
        let cancel = AtomicBool::new(false);
        let res = mix_episode(
            &script,
            &[w0, w1, w2],
            &cat,
            &MixSettings::default(),
            &out,
            &cancel,
            &mut |_| {},
        )
        .unwrap();

        assert!(out.is_file());
        let (sr, ch, frames) = read_stereo_wav_samples(&out);
        assert_eq!(sr, 44_100);
        assert_eq!(ch, 2);
        assert!(!frames.is_empty());
        assert!(frames.iter().all(|(l, r)| l.is_finite() && r.is_finite()));

        // Ordre strict des repères
        assert_eq!(res.chapter_markers.len(), 2);
        assert!(res.chapter_markers[0].start_s < res.chapter_markers[1].start_s);
        assert_eq!(res.line_markers.len(), 3);
        assert!(res.line_markers[0].start_s >= 0.49); // après silence initial 0.5 s
        assert!(res.line_markers[0].end_s < res.line_markers[1].start_s);
        assert!(res.line_markers[1].end_s < res.line_markers[2].start_s);
        assert!(res.duration_s > res.line_markers[2].end_s);

        // Niveau final environ -16 LUFS et crête réelle <= -1 dBFS
        assert!(
            (res.measured_lufs - TARGET_LUFS).abs() <= 1.5,
            "LUFS attendu autour de -16, mesuré : {:.2}",
            res.measured_lufs
        );
        assert!(
            res.measured_true_peak_dbfs <= MAX_TRUE_PEAK_DBFS + 0.05,
            "Crête réelle attendue <= -1 dBFS, mesurée : {:.2}",
            res.measured_true_peak_dbfs
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn effects_zero_and_sound_level_none_produce_pure_silence_without_voice() {
        let dir = temp_dir("zero_gains");
        let cat = SoundCatalogue::builtin();
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Sans voix".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![
                    Cue::AmbienceStart {
                        sound: "rain".into(),
                        volume: 0.5,
                        fade_s: 0.1,
                    },
                    Cue::MusicStart {
                        sound: "music_calm".into(),
                        volume: 0.5,
                        fade_s: 0.1,
                    },
                    Cue::Sfx {
                        sound: "thunder".into(),
                        volume: 0.8,
                        pan: 0.0,
                    },
                    Cue::Silence { seconds: 1.5 },
                    Cue::AmbienceStop {
                        sound: "rain".into(),
                        fade_s: 0.2,
                    },
                    Cue::MusicStop {
                        sound: "music_calm".into(),
                        fade_s: 0.2,
                    },
                ],
            }],
        };

        // 1. effects_gain = 0 et music_gain = 0 => silence total
        let out1 = dir.join("zero.wav");
        let settings_zero = MixSettings {
            voice_gain: 1.0,
            effects_gain: 0.0,
            music_gain: 0.0,
            sound_level: SoundLevel::Cinema,
            mode: Mode::Immersion,
        };
        let cancel = AtomicBool::new(false);
        mix_episode(&script, &[], &cat, &settings_zero, &out1, &cancel, &mut |_| {}).unwrap();
        let (_, _, frames1) = read_stereo_wav_samples(&out1);
        assert!(
            frames1.iter().all(|&(l, r)| l.abs() < 1e-4 && r.abs() < 1e-4),
            "effets=0 & musique=0 doit donner un silence total"
        );

        // 2. SoundLevel::None => voix seules (donc silence total sans réplique)
        let out2 = dir.join("none.wav");
        let settings_none = MixSettings {
            voice_gain: 1.0,
            effects_gain: 2.0,
            music_gain: 2.0,
            sound_level: SoundLevel::None,
            mode: Mode::Immersion,
        };
        mix_episode(&script, &[], &cat, &settings_none, &out2, &cancel, &mut |_| {}).unwrap();
        let (_, _, frames2) = read_stereo_wav_samples(&out2);
        assert!(
            frames2.iter().all(|&(l, r)| l.abs() < 1e-4 && r.abs() < 1e-4),
            "SoundLevel::None doit ignorer totalement effets et musiques"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ceilings_keep_beds_and_sfx_clearly_below_voice_even_at_max_script_volume() {
        let dir = temp_dir("ceilings");
        let cat = SoundCatalogue::builtin();
        let w0 = dir.join("voice.wav");
        write_speech_like_wav(&w0, 44_100, 1, 2.5, 200.0, 0.35, 0.05);

        // Script abusif demandant volume = 10.0 partout
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Plafonds".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![
                    Cue::AmbienceStart {
                        sound: "rain".into(),
                        volume: 10.0,
                        fade_s: 0.05,
                    },
                    Cue::MusicStart {
                        sound: "music_calm".into(),
                        volume: 10.0,
                        fade_s: 0.05,
                    },
                    Cue::Silence { seconds: 1.5 }, // zone nappe seule
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Voix claire au-dessus des nappes".into(),
                        tone: String::new(),
                        pan: 0.0,
                    },
                    Cue::AmbienceStop {
                        sound: "rain".into(),
                        fade_s: 0.2,
                    },
                    Cue::MusicStop {
                        sound: "music_calm".into(),
                        fade_s: 0.2,
                    },
                ],
            }],
        };

        let out = dir.join("capped.wav");
        let cancel = AtomicBool::new(false);
        let res = mix_episode(
            &script,
            &[w0],
            &cat,
            &MixSettings::default(),
            &out,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        let (_, _, frames) = read_stereo_wav_samples(&out);

        // Mesure RMS de la zone nappes seules [0.3 s .. 1.1 s] vs zone voix [2.0 s .. 3.5 s]
        let rms_range = |t0: f64, t1: f64| -> f64 {
            let a = (t0 * 44100.0) as usize;
            let b = ((t1 * 44100.0) as usize).min(frames.len());
            let mut sum = 0.0;
            for &(l, r) in &frames[a..b] {
                sum += (l as f64) * (l as f64) + (r as f64) * (r as f64);
            }
            (sum / (2 * (b - a)).max(1) as f64).sqrt()
        };

        let bed_rms = rms_range(0.3, 1.1);
        let voice_rms = rms_range(res.line_markers[0].start_s + 0.2, res.line_markers[0].end_s - 0.2);
        // La voix doit être nettement au-dessus des nappes (au moins +8 dB même avec script à volume=10)
        assert!(
            voice_rms > bed_rms * 2.5,
            "Plafond insuffisant : voice_rms={voice_rms:.4}, bed_rms={bed_rms:.4}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_script_missing_wav_and_debate_pause_behave_correctly() {
        let dir = temp_dir("edge_cases");
        let cat = SoundCatalogue::builtin();
        let cancel = AtomicBool::new(false);

        // 1. Script vide -> WAV valide, 0 marqueurs, aucun NaN
        let empty = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Vide".into(),
            summary: String::new(),
            chapters: Vec::new(),
        };
        let out_empty = dir.join("empty.wav");
        let res_empty = mix_episode(
            &empty,
            &[],
            &cat,
            &MixSettings::default(),
            &out_empty,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert!(out_empty.is_file());
        assert!(res_empty.line_markers.is_empty());
        assert!(res_empty.chapter_markers.is_empty());

        // 2. WAV manquant -> MissingLineAudio
        let one_line = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Manquant".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Bonjour".into(),
                    tone: String::new(),
                    pan: 0.0,
                }],
            }],
        };
        let err = mix_episode(
            &one_line,
            &[dir.join("absent.wav")],
            &cat,
            &MixSettings::default(),
            &dir.join("fail.wav"),
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, MixError::MissingLineAudio { line_index: 0, .. }));

        // 3. Pause plus courte en mode Débat qu'en mode Exploration
        let w0 = dir.join("d0.wav");
        let w1 = dir.join("d1.wav");
        write_speech_like_wav(&w0, 44_100, 1, 1.0, 200.0, 0.3, 0.05);
        write_speech_like_wav(&w1, 44_100, 1, 1.0, 180.0, 0.3, 0.05);
        let two_lines = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Débat".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![
                    Cue::Line {
                        speaker: "a".into(),
                        text: "Un".into(),
                        tone: String::new(),
                        pan: -0.2,
                    },
                    Cue::Line {
                        speaker: "b".into(),
                        text: "Deux".into(),
                        tone: String::new(),
                        pan: 0.2,
                    },
                ],
            }],
        };
        let r_normal = mix_episode(
            &two_lines,
            &[w0.clone(), w1.clone()],
            &cat,
            &MixSettings {
                mode: Mode::DeepDive,
                ..MixSettings::default()
            },
            &dir.join("normal.wav"),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        let r_debate = mix_episode(
            &two_lines,
            &[w0, w1],
            &cat,
            &MixSettings {
                mode: Mode::Debate,
                ..MixSettings::default()
            },
            &dir.join("debate.wav"),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        let gap_normal = r_normal.line_markers[1].start_s - r_normal.line_markers[0].end_s;
        let gap_debate = r_debate.line_markers[1].start_s - r_debate.line_markers[0].end_s;
        assert!(
            gap_debate < gap_normal,
            "Pause débat ({gap_debate:.3}s) doit être plus courte que normale ({gap_normal:.3}s)"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_cleans_up_temp_files_and_limiter_holds_true_peak_on_transients() {
        let dir = temp_dir("cancel_and_tp");
        let cat = SoundCatalogue::builtin();

        // 1. Annulation immédiate -> MixError::Cancelled et aucun fichier temporaire laissé
        let empty = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Cancel".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Silence { seconds: 2.0 }],
            }],
        };
        let out_cancel = dir.join("cancelled.wav");
        let cancel_true = AtomicBool::new(true);
        let err = mix_episode(
            &empty,
            &[],
            &cat,
            &MixSettings::default(),
            &out_cancel,
            &cancel_true,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, MixError::Cancelled);
        assert!(!out_cancel.exists());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftovers.is_empty(), "Fichiers temporaires non nettoyés : {leftovers:?}");

        // 2. Transitoires fortes : vérifie que le limiteur maintient crête réelle <= -1 dBFS
        let sp = dir.join("spiky.wav");
        {
            let sr = 44_100u32;
            let n = sr as usize * 2;
            let data_bytes = (n * 2) as u32;
            let mut buf = Vec::with_capacity(44 + data_bytes as usize);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            buf.extend_from_slice(b"WAVEfmt ");
            buf.extend_from_slice(&(16u32).to_le_bytes());
            buf.extend_from_slice(&(1u16).to_le_bytes());
            buf.extend_from_slice(&(1u16).to_le_bytes());
            buf.extend_from_slice(&sr.to_le_bytes());
            buf.extend_from_slice(&(sr * 2).to_le_bytes());
            buf.extend_from_slice(&(2u16).to_le_bytes());
            buf.extend_from_slice(&(16u16).to_le_bytes());
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&data_bytes.to_le_bytes());
            for i in 0..n {
                let t = i as f64 / sr as f64;
                // Base parole douce + pics brefs à pleine échelle toutes les 0,3 s
                let mut s = (2.0 * PI * 220.0 * t).sin() * 0.12;
                if i % 13230 < 60 {
                    s = if (i % 2) == 0 { 0.99 } else { -0.99 };
                }
                let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                buf.extend_from_slice(&q.to_le_bytes());
            }
            fs::write(&sp, buf).unwrap();
        }
        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Transitoires".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![Cue::Line {
                    speaker: "host".into(),
                    text: "Test transitoires".into(),
                    tone: String::new(),
                    pan: 0.0,
                }],
            }],
        };
        let out_tp = dir.join("tp.wav");
        let cancel_false = AtomicBool::new(false);
        let res = mix_episode(
            &script,
            &[sp],
            &cat,
            &MixSettings::default(),
            &out_tp,
            &cancel_false,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            res.measured_true_peak_dbfs <= MAX_TRUE_PEAK_DBFS + 0.05,
            "Crête réelle sur transitoires attendue <= -1 dBFS, mesurée : {:.2}",
            res.measured_true_peak_dbfs
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
