//! Catalogue et synthèse procédurale déterministe de sons pour PodVault Studio.
//!
//! - 18 sons intégrés (8 ambiances, 6 bruitages, 4 musiques) générés en pur Rust,
//!   déterministes (graine), sans fichier externe ni droit d'auteur, et sans écrêtage.
//! - Prise en charge des sons utilisateur dans `sons/{bruitages,ambiances,musiques}`
//!   (WAV, MP3, FLAC, OGG) décodés par `symphonia`, avec gestion des collisions d'identifiants
//!   et tolérance aux fichiers illisibles (ignorés avec avertissement).
//! - Lecture en continu par blocs (`BedStream`) pour les nappes afin de borner la mémoire
//!   même sur un épisode d'une heure.

use crate::studio::script::{SoundInfo, SoundKind};
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Fréquence d'échantillonnage commune de la chaîne Studio (44,1 kHz).
pub const STUDIO_SAMPLE_RATE: u32 = 44_100;

/// RMS cible des nappes (ambiances et musiques), aligné sur `proto_mixage.py` (`norm(x, 0.35)`).
pub const BED_TARGET_RMS: f32 = 0.35;

/// Crête maximale garantie sur tout son synthétisé (aucun écrêtage).
pub const SYNTH_PEAK_CEILING: f32 = 0.92;

const SUPPORTED_USER_EXTS: [&str; 4] = ["wav", "mp3", "flac", "ogg"];

/// Retourne la liste des sons intégrés du catalogue PodVault Studio.
#[cfg(test)]
pub fn catalogue() -> Vec<SoundInfo> {
    BUILTIN_SOUNDS
        .iter()
        .map(|spec| SoundInfo {
            id: spec.id.to_string(),
            kind: spec.kind,
            description: spec.description.to_string(),
        })
        .collect()
}

/// Dossier par défaut des sons utilisateur : `<data_local_dir>/sons`.
pub fn default_user_sounds_dir() -> PathBuf {
    directories::ProjectDirs::from("com", "podvault", "PodVault")
        .map(|d| d.data_local_dir().join("sons"))
        .unwrap_or_else(|| PathBuf::from("sons"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundWarning {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone)]
enum SoundEntry {
    Builtin { info: SoundInfo, default_seed: u64 },
    UserFile { info: SoundInfo, path: PathBuf },
}

/// Catalogue complet (sons intégrés + éventuels sons utilisateur).
#[derive(Debug, Clone)]
pub struct SoundCatalogue {
    entries: HashMap<String, SoundEntry>,
    ordered_ids: Vec<String>,
}

impl SoundCatalogue {
    pub fn builtin() -> Self {
        let mut entries = HashMap::with_capacity(BUILTIN_SOUNDS.len());
        let mut ordered_ids = Vec::with_capacity(BUILTIN_SOUNDS.len());
        for spec in BUILTIN_SOUNDS {
            let info = SoundInfo {
                id: spec.id.to_string(),
                kind: spec.kind,
                description: spec.description.to_string(),
            };
            ordered_ids.push(info.id.clone());
            entries.insert(
                info.id.clone(),
                SoundEntry::Builtin {
                    info,
                    default_seed: spec.seed,
                },
            );
        }
        Self {
            entries,
            ordered_ids,
        }
    }

    /// Charge le catalogue intégré puis parcourt `sons_root/{bruitages,ambiances,musiques}`.
    /// Les fichiers illisibles ou corrompus sont ignorés et signalés dans les avertissements.
    pub fn with_user_dir(sons_root: &Path) -> (Self, Vec<SoundWarning>) {
        let mut cat = Self::builtin();
        let mut warnings = Vec::new();
        let mut used_ids: HashSet<String> = cat.entries.keys().cloned().collect();

        let subdirs = [
            ("bruitages", SoundKind::Sfx, "Bruitage utilisateur"),
            ("ambiances", SoundKind::Ambience, "Ambiance utilisateur"),
            ("musiques", SoundKind::Music, "Musique utilisateur"),
        ];

        for (sub, kind, label) in subdirs {
            let dir = sons_root.join(sub);
            if !dir.is_dir() {
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                warnings.push(SoundWarning {
                    path: dir,
                    message: "Impossible de lire ce dossier de sons.".to_string(),
                });
                continue;
            };

            let mut files: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|p| p.is_file() && has_supported_audio_ext(p))
                .collect();
            files.sort();

            for path in files {
                if let Err(err) = probe_audio_file(&path) {
                    warnings.push(SoundWarning {
                        path,
                        message: format!("Fichier audio ignoré (illisible) : {err}"),
                    });
                    continue;
                }

                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("son");
                let base_id = derive_sound_id(stem);
                let unique_id = resolve_collision(&base_id, &mut used_ids);

                let info = SoundInfo {
                    id: unique_id.clone(),
                    kind,
                    description: format!("{label} : {stem}"),
                };
                cat.ordered_ids.push(unique_id.clone());
                cat.entries
                    .insert(unique_id, SoundEntry::UserFile { info, path });
            }
        }

        (cat, warnings)
    }

    pub fn list(&self) -> Vec<SoundInfo> {
        self.ordered_ids
            .iter()
            .filter_map(|id| match self.entries.get(id) {
                Some(SoundEntry::Builtin { info, .. }) => Some(info.clone()),
                Some(SoundEntry::UserFile { info, .. }) => Some(info.clone()),
                None => None,
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<&SoundInfo> {
        match self.entries.get(id) {
            Some(SoundEntry::Builtin { info, .. }) => Some(info),
            Some(SoundEntry::UserFile { info, .. }) => Some(info),
            None => None,
        }
    }

    /// Synthétise ou décode un bruitage (one-shot) en mono 44,1 kHz.
    pub fn load_sfx(&self, id: &str) -> Result<Vec<f32>, String> {
        match self.entries.get(id) {
            Some(SoundEntry::Builtin { default_seed, .. }) => {
                synthesize_builtin(id, *default_seed)
                    .ok_or_else(|| format!("Son intégré introuvable : « {id} »."))
            }
            Some(SoundEntry::UserFile { path, .. }) => {
                // Limite raisonnable pour un bruitage (30 s max pour protéger la RAM)
                decode_audio_mono_44100(path, Some(STUDIO_SAMPLE_RATE as usize * 30))
            }
            None => Err(format!("Son introuvable dans le catalogue : « {id} ».")),
        }
    }

    /// Ouvre un flux de nappe (ambiance ou musique) bouclable sans couture et borné en mémoire.
    pub fn open_bed_stream(&self, id: &str) -> Result<BedStream, String> {
        match self.entries.get(id) {
            Some(SoundEntry::Builtin { default_seed, .. }) => {
                let tile = synthesize_builtin(id, *default_seed)
                    .ok_or_else(|| format!("Son intégré introuvable : « {id} »."))?;
                Ok(BedStream::LoopBuffer { tile, pos: 0 })
            }
            Some(SoundEntry::UserFile { path, .. }) => {
                let decoder = StreamingAudioDecoder::open(path)?;
                Ok(BedStream::UserStream {
                    path: path.clone(),
                    decoder,
                    crossfade_tail: Vec::new(),
                    rms_gain: measure_user_bed_rms_gain(path).unwrap_or(1.0),
                })
            }
            None => Err(format!("Nappe introuvable dans le catalogue : « {id} ».")),
        }
    }
}

/// Flux de nappe (ambiance ou musique) consommé bloc par bloc par le mixeur.
pub enum BedStream {
    /// Boucle sans couture pré-calculée (14–20 s, ~3 Mo en RAM).
    LoopBuffer { tile: Vec<f32>, pos: usize },
    /// Fichier utilisateur décodé au fil de l'eau via Symphonia (mémoire constante).
    UserStream {
        path: PathBuf,
        decoder: StreamingAudioDecoder,
        crossfade_tail: Vec<f32>,
        rms_gain: f32,
    },
}

impl BedStream {
    /// Remplit `out` avec des échantillons mono 44,1 kHz en bouclant sans couture.
    pub fn read_block(&mut self, out: &mut [f32]) {
        match self {
            BedStream::LoopBuffer { tile, pos } => {
                if tile.is_empty() {
                    out.fill(0.0);
                    return;
                }
                let len = tile.len();
                for sample in out.iter_mut() {
                    *sample = tile[*pos];
                    *pos += 1;
                    if *pos >= len {
                        *pos = 0;
                    }
                }
            }
            BedStream::UserStream {
                path,
                decoder,
                crossfade_tail,
                rms_gain,
            } => {
                let mut written = 0;
                let mut consecutive_empty = 0;
                while written < out.len() {
                    let n = decoder.read_mono_44100(&mut out[written..]);
                    if n > 0 {
                        consecutive_empty = 0;
                        // Applique un court fondu enchaîné si on vient de reboucler
                        if !crossfade_tail.is_empty() {
                            let xf = crossfade_tail.len().min(n);
                            for i in 0..xf {
                                let t = i as f32 / xf as f32;
                                let fade_in = (t * std::f32::consts::FRAC_PI_2).sin();
                                let fade_out = (t * std::f32::consts::FRAC_PI_2).cos();
                                out[written + i] =
                                    out[written + i] * fade_in + crossfade_tail[i] * fade_out;
                            }
                            crossfade_tail.clear();
                        }
                        written += n;
                    } else {
                        // Fin du fichier : sauvegarde un court segment de queue puis rouvre au début
                        consecutive_empty += 1;
                        if consecutive_empty > 2 {
                            out[written..].fill(0.0);
                            break;
                        }
                        let tail_len = written.min(2048);
                        if tail_len > 0 {
                            crossfade_tail.clear();
                            crossfade_tail.extend_from_slice(&out[written - tail_len..written]);
                        }
                        match StreamingAudioDecoder::open(path) {
                            Ok(fresh) => *decoder = fresh,
                            Err(_) => {
                                out[written..].fill(0.0);
                                break;
                            }
                        }
                    }
                }
                let g = *rms_gain;
                for s in out.iter_mut() {
                    *s = (*s * g).clamp(-SYNTH_PEAK_CEILING, SYNTH_PEAK_CEILING);
                }
            }
        }
    }
}

fn has_supported_audio_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_USER_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Dérive un identifiant propre (ASCII minuscule + `_`) depuis le nom d'un fichier utilisateur.
pub fn derive_sound_id(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len());
    let mut last_underscore = true;
    for ch in stem.chars() {
        let mapped: &str = match ch {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => "a",
            'ç' | 'Ç' => "c",
            'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => "e",
            'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => "i",
            'ñ' | 'Ñ' => "n",
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' => "o",
            'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => "u",
            'ý' | 'ÿ' | 'Ý' | 'Ÿ' => "y",
            'œ' | 'Œ' => "oe",
            'æ' | 'Æ' => "ae",
            c if c.is_ascii_alphanumeric() => {
                out.push(c.to_ascii_lowercase());
                last_underscore = false;
                continue;
            }
            _ => {
                if !last_underscore {
                    out.push('_');
                    last_underscore = true;
                }
                continue;
            }
        };
        out.push_str(mapped);
        last_underscore = false;
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "son".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_collision(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2u32;
    loop {
        let cand = format!("{base}_{suffix}");
        if used.insert(cand.clone()) {
            return cand;
        }
        suffix += 1;
    }
}

// ============================================================================
// Décodage audio Symphonia (streaming mono + rééchantillonnage vers 44,1 kHz)
// ============================================================================

pub fn probe_audio_file(path: &Path) -> Result<(u32, u16), String> {
    let mut dec = StreamingAudioDecoder::open(path)?;
    let mut scratch = [0.0f32; 256];
    let n = dec.read_mono_44100(&mut scratch);
    if n == 0 {
        return Err("aucun échantillon audio décodable".to_string());
    }
    Ok((dec.source_rate, dec.source_channels))
}

/// Décodeur Symphonia en flux continu convertissant n'importe quel format pris en charge
/// (WAV/MP3/FLAC/OGG, mono/stéréo/multicanal, toute fréquence) en mono 44,1 kHz.
pub struct StreamingAudioDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    pub source_rate: u32,
    pub source_channels: u16,
    mono_buf: Vec<f32>,
    mono_pos: usize,
    resample_phase: f64,
    prev_sample: f32,
    eof: bool,
}

impl StreamingAudioDecoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("ouverture impossible : {e}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|e| format!("format audio non reconnu : {e}"))?;

        let format = probed.format;
        let track = format
            .default_track()
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            })
            .ok_or_else(|| "aucune piste audio trouvée".to_string())?;

        let track_id = track.id;
        let params = track.codec_params.clone();
        let source_rate = params.sample_rate.unwrap_or(STUDIO_SAMPLE_RATE).max(1);
        let source_channels = params
            .channels
            .map(|c| c.count() as u16)
            .unwrap_or(1)
            .max(1);

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| format!("codec audio non pris en charge : {e}"))?;

        Ok(Self {
            format,
            decoder,
            track_id,
            source_rate,
            source_channels,
            mono_buf: Vec::new(),
            mono_pos: 0,
            resample_phase: 0.0,
            prev_sample: 0.0,
            eof: false,
        })
    }

    fn decode_next_packet(&mut self) -> bool {
        self.mono_buf.clear();
        self.mono_pos = 0;

        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    self.source_rate = spec.rate.max(1);
                    self.source_channels = (spec.channels.count() as u16).max(1);
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    let mut sample_buf = SampleBuffer::<f32>::new(frames as u64, spec);
                    copy_interleaved_ref(decoded, &mut sample_buf);
                    let interleaved = sample_buf.samples();
                    let ch = self.source_channels as usize;
                    self.mono_buf.reserve(frames);
                    if ch == 1 {
                        for &s in interleaved {
                            self.mono_buf.push(if s.is_finite() { s } else { 0.0 });
                        }
                    } else {
                        let inv_ch = 1.0 / ch as f32;
                        for frame in interleaved.chunks_exact(ch) {
                            let sum: f32 = frame
                                .iter()
                                .map(|&s| if s.is_finite() { s } else { 0.0 })
                                .sum();
                            self.mono_buf.push(sum * inv_ch);
                        }
                    }
                    return true;
                }
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            }
        }
    }

    fn next_source_sample(&mut self) -> Option<f32> {
        if self.mono_pos >= self.mono_buf.len() && !self.decode_next_packet() {
            return None;
        }
        let s = self.mono_buf[self.mono_pos];
        self.mono_pos += 1;
        Some(s)
    }

    /// Lit jusqu'à `out.len()` échantillons mono à 44,1 kHz (rééchantillonnage linéaire si besoin).
    pub fn read_mono_44100(&mut self, out: &mut [f32]) -> usize {
        if self.eof && self.mono_pos >= self.mono_buf.len() {
            return 0;
        }
        // S'assure qu'au moins un paquet est décodé afin de connaître la vraie source_rate
        if self.mono_buf.is_empty() && !self.decode_next_packet() {
            return 0;
        }

        if self.source_rate == STUDIO_SAMPLE_RATE {
            let mut written = 0;
            while written < out.len() {
                let avail = self.mono_buf.len() - self.mono_pos;
                if avail == 0 {
                    if !self.decode_next_packet() {
                        break;
                    }
                    continue;
                }
                let take = avail.min(out.len() - written);
                out[written..written + take]
                    .copy_from_slice(&self.mono_buf[self.mono_pos..self.mono_pos + take]);
                self.mono_pos += take;
                written += take;
            }
            return written;
        }

        let step = self.source_rate as f64 / STUDIO_SAMPLE_RATE as f64;
        let mut written = 0;
        while written < out.len() {
            while self.resample_phase >= 1.0 {
                match self.next_source_sample() {
                    Some(s) => {
                        self.prev_sample = s;
                        self.resample_phase -= 1.0;
                    }
                    None => return written,
                }
            }
            // Échantillon courant (peek sans consommer)
            if self.mono_pos >= self.mono_buf.len() && !self.decode_next_packet() {
                return written;
            }
            let curr = self.mono_buf[self.mono_pos];
            let frac = self.resample_phase as f32;
            out[written] = self.prev_sample + (curr - self.prev_sample) * frac;
            written += 1;
            self.resample_phase += step;
        }
        written
    }
}

fn copy_interleaved_ref(decoded: AudioBufferRef<'_>, buf: &mut SampleBuffer<f32>) {
    buf.copy_interleaved_ref(decoded);
}

/// Décode entièrement un fichier audio en mono 44,1 kHz (optionnellement plafonné en échantillons).
pub fn decode_audio_mono_44100(path: &Path, max_samples: Option<usize>) -> Result<Vec<f32>, String> {
    let mut dec = StreamingAudioDecoder::open(path)?;
    let mut out = Vec::new();
    let mut block = [0.0f32; 8192];
    loop {
        let n = dec.read_mono_44100(&mut block);
        if n == 0 {
            break;
        }
        if let Some(limit) = max_samples {
            let rem = limit.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            out.extend_from_slice(&block[..n.min(rem)]);
            if out.len() >= limit {
                break;
            }
        } else {
            out.extend_from_slice(&block[..n]);
        }
    }
    if out.is_empty() {
        return Err("fichier audio vide".to_string());
    }
    Ok(out)
}

/// Mesure rapide du RMS sur les 10 premières secondes d'une nappe utilisateur afin de l'aligner sur `BED_TARGET_RMS`.
fn measure_user_bed_rms_gain(path: &Path) -> Result<f32, String> {
    let sample = decode_audio_mono_44100(path, Some(STUDIO_SAMPLE_RATE as usize * 10))?;
    let rms = compute_rms(&sample);
    if rms < 1e-6 {
        return Ok(1.0);
    }
    Ok((BED_TARGET_RMS / rms).clamp(0.1, 4.0))
}

// ============================================================================
// Synthèse procédurale déterministe (18 sons intégrés)
// ============================================================================

struct BuiltinSpec {
    id: &'static str,
    kind: SoundKind,
    description: &'static str,
    seed: u64,
}

const BUILTIN_SOUNDS: &[BuiltinSpec] = &[
    // Ambiances (8)
    BuiltinSpec {
        id: "rain",
        kind: SoundKind::Ambience,
        description: "Pluie régulière et fines gouttes",
        seed: 101,
    },
    BuiltinSpec {
        id: "wind",
        kind: SoundKind::Ambience,
        description: "Vent doux avec rafales lointaines",
        seed: 102,
    },
    BuiltinSpec {
        id: "sea_waves",
        kind: SoundKind::Ambience,
        description: "Houle marine et ressac régulier",
        seed: 103,
    },
    BuiltinSpec {
        id: "clock_tick",
        kind: SoundKind::Ambience,
        description: "Tic-tac régulier d'horloge mécanique",
        seed: 104,
    },
    BuiltinSpec {
        id: "fireplace",
        kind: SoundKind::Ambience,
        description: "Feu de cheminée chaleureux et crépitements doux",
        seed: 105,
    },
    BuiltinSpec {
        id: "night_crickets",
        kind: SoundKind::Ambience,
        description: "Nuit calme d'été et grillons discrets",
        seed: 106,
    },
    BuiltinSpec {
        id: "room_tone",
        kind: SoundKind::Ambience,
        description: "Fond de pièce naturel très discret",
        seed: 107,
    },
    BuiltinSpec {
        id: "city_distant",
        kind: SoundKind::Ambience,
        description: "Rumeur urbaine lointaine et feutrée",
        seed: 108,
    },
    // Bruitages / SFX (6)
    BuiltinSpec {
        id: "thunder",
        kind: SoundKind::Sfx,
        description: "Coup de tonnerre lointain et grondement",
        seed: 201,
    },
    BuiltinSpec {
        id: "footsteps",
        kind: SoundKind::Sfx,
        description: "Quelques pas posés sur bois ou pierre",
        seed: 202,
    },
    BuiltinSpec {
        id: "door_close",
        kind: SoundKind::Sfx,
        description: "Fermeture feutrée d'une porte en bois",
        seed: 203,
    },
    BuiltinSpec {
        id: "foghorn",
        kind: SoundKind::Sfx,
        description: "Corne de brume maritime profonde",
        seed: 204,
    },
    BuiltinSpec {
        id: "whoosh",
        kind: SoundKind::Sfx,
        description: "Souffle de transition fluide",
        seed: 205,
    },
    BuiltinSpec {
        id: "chime",
        kind: SoundKind::Sfx,
        description: "Tintement doux de transition",
        seed: 206,
    },
    // Musiques (4)
    BuiltinSpec {
        id: "music_calm",
        kind: SoundKind::Music,
        description: "Progression harmonique douce et apaisée",
        seed: 301,
    },
    BuiltinSpec {
        id: "music_tension",
        kind: SoundKind::Music,
        description: "Progression harmonique retenue et en suspens",
        seed: 302,
    },
    BuiltinSpec {
        id: "music_curious",
        kind: SoundKind::Music,
        description: "Progression lumineuse et curieuse type documentaire",
        seed: 303,
    },
    BuiltinSpec {
        id: "jingle_short",
        kind: SoundKind::Music,
        description: "Court motif musical chaleureux (intro / transition)",
        seed: 304,
    },
];

/// Synthétise un son intégré par son identifiant avec une graine explicite (100 % déterministe).
pub fn synthesize_builtin(id: &str, seed: u64) -> Option<Vec<f32>> {
    let mut rng = Rng::new(seed);
    let samples = match id {
        // Ambiances (boucles sans couture de 16–20 s)
        "rain" => synth_rain(&mut rng, 18.0),
        "wind" => synth_wind(&mut rng, 18.0),
        "sea_waves" => synth_sea_waves(&mut rng, 20.0),
        "clock_tick" => synth_clock_tick(&mut rng, 16.0),
        "fireplace" => synth_fireplace(&mut rng, 18.0),
        "night_crickets" => synth_night_crickets(&mut rng, 16.0),
        "room_tone" => synth_room_tone(&mut rng, 16.0),
        "city_distant" => synth_city_distant(&mut rng, 18.0),
        // Bruitages (one-shot)
        "thunder" => synth_thunder(&mut rng),
        "footsteps" => synth_footsteps(&mut rng),
        "door_close" => synth_door_close(&mut rng),
        "foghorn" => synth_foghorn(&mut rng),
        "whoosh" => synth_whoosh(&mut rng),
        "chime" => synth_chime(&mut rng),
        // Musiques (progressions harmoniques douces)
        "music_calm" => synth_music_calm(&mut rng),
        "music_tension" => synth_music_tension(&mut rng),
        "music_curious" => synth_music_curious(&mut rng),
        "jingle_short" => synth_jingle_short(&mut rng),
        _ => return None,
    };
    Some(samples)
}

// --- PRNG déterministe SplitMix64 + bruit gaussien ---

struct Rng {
    state: u64,
    spare_normal: Option<f64>,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
            spare_normal: None,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    fn normal(&mut self) -> f64 {
        if let Some(v) = self.spare_normal.take() {
            return v;
        }
        let u1 = self.uniform().max(1e-12);
        let u2 = self.uniform();
        let r = (-2.0 * u1.ln()).sqrt();
        let theta = 2.0 * PI * u2;
        self.spare_normal = Some(r * theta.sin());
        r * theta.cos()
    }

    fn exponential(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.uniform().min(1.0 - 1e-12)).ln()
    }
}

// --- Filtres biquad (Audio EQ Cookbook) ---

#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn lowpass(freq: f64, q: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * freq.clamp(10.0, sr * 0.45) / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w) * 0.5) / a0,
            b1: (1.0 - cos_w) / a0,
            b2: ((1.0 - cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn highpass(freq: f64, q: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * freq.clamp(10.0, sr * 0.45) / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w) * 0.5) / a0,
            b1: (-(1.0 + cos_w)) / a0,
            b2: ((1.0 + cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn bandpass(freq: f64, q: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * freq.clamp(15.0, sr * 0.45) / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn update_bandpass(&mut self, freq: f64, q: f64, sr: f64) {
        let fresh = Self::bandpass(freq, q, sr);
        self.b0 = fresh.b0;
        self.b1 = fresh.b1;
        self.b2 = fresh.b2;
        self.a1 = fresh.a1;
        self.a2 = fresh.a2;
    }
}

/// Générateur de bruit rose (algorithme de Paul Kellet) pour un rendu naturel et doux.
struct PinkNoise {
    b0: f64,
    b1: f64,
    b2: f64,
    b3: f64,
    b4: f64,
    b5: f64,
    b6: f64,
}

impl PinkNoise {
    fn new() -> Self {
        Self {
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
            b3: 0.0,
            b4: 0.0,
            b5: 0.0,
            b6: 0.0,
        }
    }

    #[inline]
    fn next(&mut self, white: f64) -> f64 {
        self.b0 = 0.99886 * self.b0 + white * 0.0555179;
        self.b1 = 0.99332 * self.b1 + white * 0.0750759;
        self.b2 = 0.96900 * self.b2 + white * 0.1538520;
        self.b3 = 0.86650 * self.b3 + white * 0.3104856;
        self.b4 = 0.55000 * self.b4 + white * 0.5329522;
        self.b5 = -0.7616 * self.b5 - white * 0.0168980;
        let out = self.b0 + self.b1 + self.b2 + self.b3 + self.b4 + self.b5 + self.b6 + white * 0.5362;
        self.b6 = white * 0.115926;
        out * 0.11
    }
}

fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Rend une piste de durée `target_len + overlap` bouclable sans couture (fondu à puissance constante)
/// puis normalise son RMS à `target_rms` sans jamais dépasser `SYNTH_PEAK_CEILING`.
fn finalize_seamless_bed(raw: &[f64], target_len: usize, overlap: usize, target_rms: f32) -> Vec<f32> {
    let ov = overlap.min(target_len / 4).min(raw.len().saturating_sub(target_len));
    let mut out = vec![0.0f32; target_len];

    if ov > 0 && raw.len() >= target_len + ov {
        // Partie centrale
        for i in ov..target_len {
            out[i] = raw[i] as f32;
        }
        // Recouvrement de la fin sur le début à puissance constante
        for i in 0..ov {
            let t = i as f64 / ov as f64;
            let fade_in = (t * std::f64::consts::FRAC_PI_2).sin();
            let fade_out = (t * std::f64::consts::FRAC_PI_2).cos();
            out[i] = (raw[i] * fade_in + raw[target_len + i] * fade_out) as f32;
        }
    } else {
        for (o, &r) in out.iter_mut().zip(raw.iter()) {
            *o = r as f32;
        }
    }

    normalize_rms_safe(&mut out, target_rms);
    out
}

fn normalize_rms_safe(samples: &mut [f32], target_rms: f32) {
    let rms = compute_rms(samples);
    if rms < 1e-9 {
        return;
    }
    let mut gain = target_rms / rms;
    let peak = samples
        .iter()
        .map(|s| s.abs())
        .fold(0.0f32, f32::max);
    if peak * gain > SYNTH_PEAK_CEILING {
        gain = SYNTH_PEAK_CEILING / peak;
    }
    for s in samples.iter_mut() {
        let v = *s * gain;
        *s = if v.is_finite() {
            v.clamp(-SYNTH_PEAK_CEILING, SYNTH_PEAK_CEILING)
        } else {
            0.0
        };
    }
}

fn finalize_sfx(raw: &[f64]) -> Vec<f32> {
    let mut out: Vec<f32> = raw
        .iter()
        .map(|&v| if v.is_finite() { v as f32 } else { 0.0 })
        .collect();
    // Légers fondus de bord pour éliminer tout clic
    let fade = (STUDIO_SAMPLE_RATE as usize / 200).min(out.len() / 4);
    for i in 0..fade {
        let g = i as f32 / fade as f32;
        out[i] *= g;
        let tail_idx = out.len() - 1 - i;
        out[tail_idx] *= g;
    }
    let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    if peak > 1e-9 {
        let gain = SYNTH_PEAK_CEILING / peak;
        for s in &mut out {
            *s = (*s * gain).clamp(-SYNTH_PEAK_CEILING, SYNTH_PEAK_CEILING);
        }
    }
    out
}

// --- 8 Ambiances ---

fn synth_rain(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (2.5 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut hp_sheet = Biquad::highpass(850.0, 0.707, sr);
    let mut lp_sheet = Biquad::lowpass(7800.0, 0.707, sr);
    let mut lp_body = Biquad::lowpass(550.0, 0.707, sr);

    // Impulsions de gouttes
    let mut drops = vec![0.0f64; n];
    let drop_count = (n as f64 / sr * 55.0) as usize;
    for _ in 0..drop_count {
        let idx = (rng.uniform() * (n.saturating_sub(1)) as f64) as usize;
        drops[idx] += rng.exponential(1.0) * if rng.uniform() < 0.5 { 1.0 } else { -1.0 };
    }
    let mut hp_drop = Biquad::highpass(1300.0, 0.8, sr);
    let mut lp_drop = Biquad::lowpass(6200.0, 0.8, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        let swell = 0.88 + 0.12 * (2.0 * PI * t / 9.0).sin();
        let w = rng.normal();
        let p = pink.next(w);
        let sheet = lp_sheet.process(hp_sheet.process(w * 0.65 + p * 0.45));
        let body = lp_body.process(p) * 0.30;
        let d = lp_drop.process(hp_drop.process(drops[i])) * 0.60;
        raw[i] = (sheet * 0.75 + body + d) * swell;
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS)
}

fn synth_wind(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (3.0 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut bp1 = Biquad::bandpass(280.0, 2.2, sr);
    let mut bp2 = Biquad::bandpass(620.0, 2.8, sr);
    let mut lp_low = Biquad::lowpass(180.0, 0.707, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        if i % 64 == 0 {
            let f1 = 230.0 + 140.0 * (0.5 + 0.5 * (2.0 * PI * t / 7.5).sin());
            let f2 = 480.0 + 340.0 * (0.5 + 0.5 * (2.0 * PI * t / 11.3 + 1.1).sin());
            bp1.update_bandpass(f1, 2.0, sr);
            bp2.update_bandpass(f2, 2.6, sr);
        }
        let gust = 0.45
            + 0.35 * (0.5 + 0.5 * (2.0 * PI * t / 6.8).sin()).powf(1.4)
            + 0.20 * (0.5 + 0.5 * (2.0 * PI * t / 13.7 + 0.7).sin());
        let p = pink.next(rng.normal());
        let v = bp1.process(p) * 1.1 + bp2.process(p) * 0.45 * gust + lp_low.process(p) * 0.55;
        raw[i] = v * gust;
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS)
}

fn synth_sea_waves(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (3.5 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut lp_surf = Biquad::lowpass(620.0, 0.707, sr);
    let mut hp_foam = Biquad::highpass(750.0, 0.707, sr);
    let mut lp_foam = Biquad::lowpass(4200.0, 0.707, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        let phase = 2.0 * PI * t / 8.5 + 0.7 * (2.0 * PI * t / 20.0).sin();
        let crest = phase.sin().max(0.0);
        let env = 0.25 + 0.75 * crest.powf(1.6);
        let foam_env = ((phase - 0.35).sin().max(0.0)).powf(2.6);

        let w1 = rng.normal();
        let w2 = rng.normal();
        let surf = lp_surf.process(pink.next(w1)) * env * 2.1;
        let foam = lp_foam.process(hp_foam.process(w2)) * (0.12 + 0.75 * foam_env);
        raw[i] = surf + foam;
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS)
}

fn synth_clock_tick(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let beats = seconds.round().max(4.0) as usize;
    let n = (beats as f64 * sr) as usize;
    let mut out = vec![0.0f32; n];

    // Léger fond de pièce discret pour éviter le silence numérique absolu entre deux tics
    let mut lp = Biquad::lowpass(400.0, 0.707, sr);
    for s in &mut out {
        *s = (lp.process(rng.normal()) * 0.004) as f32;
    }

    let click_len = (0.032 * sr) as usize;
    for b in 0..beats {
        let is_tick = b % 2 == 0;
        let f1 = if is_tick { 2320.0 } else { 1910.0 };
        let f2 = if is_tick { 4180.0 } else { 3420.0 };
        let jitter = ((rng.uniform() - 0.5) * 0.002 * sr) as isize;
        let start = ((b as f64 * sr) as isize + jitter).clamp(0, (n - click_len) as isize) as usize;
        let amp = if is_tick { 0.85 } else { 0.72 } * (0.95 + 0.10 * rng.uniform());

        for k in 0..click_len {
            let t = k as f64 / sr;
            let env = (-t * 185.0).exp();
            let body = (-t * 380.0).exp() * (2.0 * PI * 680.0 * t).sin() * 0.35;
            let metal = (2.0 * PI * f1 * t).sin() * 0.65 + (2.0 * PI * f2 * t).sin() * 0.25;
            out[start + k] += ((metal + body) * env * amp) as f32;
        }
    }

    // Pour le tic-tac (impulsions brèves), on limite la crête sans sur-amplifier le fond
    let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    if peak > 1e-6 {
        let scale = 0.65 / peak;
        for s in &mut out {
            *s = (*s * scale).clamp(-SYNTH_PEAK_CEILING, SYNTH_PEAK_CEILING);
        }
    }
    out
}

fn synth_fireplace(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (2.5 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut lp_rumble = Biquad::lowpass(210.0, 0.707, sr);
    let mut hp_rumble = Biquad::highpass(45.0, 0.707, sr);
    let mut lp_flame = Biquad::lowpass(850.0, 0.8, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        let flicker = 0.70
            + 0.18 * (2.0 * PI * t * 1.7).sin()
            + 0.12 * (2.0 * PI * t * 3.1 + 0.5).sin();
        let p = pink.next(rng.normal());
        let rumble = hp_rumble.process(lp_rumble.process(p)) * 1.5;
        let flame = lp_flame.process(p) * 0.35 * flicker;
        raw[i] = rumble + flame;
    }

    // Crépitements brefs et naturels (bois qui claque)
    let crackle_count = (n as f64 / sr * 6.5) as usize;
    let mut hp_pop = Biquad::highpass(1900.0, 0.9, sr);
    let mut lp_pop = Biquad::lowpass(7200.0, 0.9, sr);
    for _ in 0..crackle_count {
        let start = (rng.uniform() * (n.saturating_sub(600)) as f64) as usize;
        let dur = 120 + (rng.uniform() * 380.0) as usize;
        let decay = 220.0 + rng.uniform() * 340.0;
        let amp = 0.25 + rng.exponential(0.35).min(1.0);
        for k in 0..dur {
            let t = k as f64 / sr;
            let burst = lp_pop.process(hp_pop.process(rng.normal())) * (-t * decay).exp() * amp;
            raw[start + k] += burst;
        }
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS)
}

fn synth_night_crickets(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (2.0 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut lp_air = Biquad::lowpass(600.0, 0.707, sr);
    for i in 0..n {
        raw[i] = lp_air.process(pink.next(rng.normal())) * 0.14;
    }

    // 3 grillons à hauteurs et cadences légèrement décalées
    let voices = [
        (4120.0_f64, 0.85_f64, 0.0_f64, 0.42_f64),
        (4460.0_f64, 1.07_f64, 0.37_f64, 0.30_f64),
        (3880.0_f64, 1.31_f64, 0.71_f64, 0.22_f64),
    ];
    for (freq, period, offset, gain) in voices {
        let mut t_chirp = offset;
        while t_chirp < (n as f64 / sr) - 0.3 {
            let pulses = 3 + (rng.next_u64() % 2) as usize;
            for p_idx in 0..pulses {
                let p_start = ((t_chirp + p_idx as f64 * 0.044) * sr) as usize;
                let p_len = (0.028 * sr) as usize;
                if p_start + p_len >= n {
                    break;
                }
                for k in 0..p_len {
                    let frac = k as f64 / p_len as f64;
                    let win = (PI * frac).sin().powf(1.4);
                    let t = k as f64 / sr;
                    let sig = (2.0 * PI * freq * t).sin() * 0.78
                        + (2.0 * PI * (freq * 2.0) * t).sin() * 0.12;
                    raw[p_start + k] += sig * win * gain;
                }
            }
            t_chirp += period * (0.90 + 0.20 * rng.uniform());
        }
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS * 0.85)
}

fn synth_room_tone(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (2.5 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut hp = Biquad::highpass(55.0, 0.707, sr);
    let mut lp = Biquad::lowpass(520.0, 0.65, sr);
    let mut lp_air = Biquad::lowpass(2400.0, 0.707, sr);

    for i in 0..n {
        let p = pink.next(rng.normal());
        let warm = lp.process(hp.process(p));
        let air = lp_air.process(p) * 0.12;
        raw[i] = warm + air;
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS * 0.75)
}

fn synth_city_distant(rng: &mut Rng, seconds: f64) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let target = (seconds * sr) as usize;
    let overlap = (3.0 * sr) as usize;
    let n = target + overlap;

    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut lp_bed = Biquad::lowpass(260.0, 0.707, sr);
    let mut hp_bed = Biquad::highpass(42.0, 0.707, sr);
    let mut bp_car = Biquad::bandpass(320.0, 1.4, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        let car_swell = (0.5 + 0.5 * (2.0 * PI * t / 7.2).sin()).powf(2.2) * 0.55
            + (0.5 + 0.5 * (2.0 * PI * t / 11.8 + 1.9).sin()).powf(2.4) * 0.45;
        let p = pink.next(rng.normal());
        let bed = hp_bed.process(lp_bed.process(p)) * 1.4;
        let pass = bp_car.process(p) * car_swell * 0.85;
        raw[i] = bed + pass;
    }

    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS)
}

// --- 6 Bruitages / SFX ---

fn synth_thunder(rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (5.0 * sr) as usize;
    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut lp_rumble = Biquad::lowpass(165.0, 0.75, sr);
    let mut bp_crack = Biquad::bandpass(420.0, 0.9, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        let crack_env = (t / 0.015).min(1.0) * (-t / 0.22).exp();
        let rumble_env = (t / 0.07).min(1.0)
            * (-t / 1.45).exp()
            * (1.0 + 0.55 * (2.0 * PI * 2.1 * t).sin() * (2.0 * PI * 0.85 * t).sin());
        let p = pink.next(rng.normal());
        raw[i] = lp_rumble.process(p) * rumble_env * 1.8 + bp_crack.process(rng.normal()) * crack_env * 0.45;
    }
    finalize_sfx(&raw)
}

fn synth_footsteps(rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (3.0 * sr) as usize;
    let mut raw = vec![0.0f64; n];

    for step in 0..5 {
        let start = ((0.12 + step as f64 * 0.54 + (rng.uniform() - 0.5) * 0.03) * sr) as usize;
        let gain = 0.80 + 0.20 * rng.uniform();
        let len = (0.18 * sr) as usize;
        let mut lp_heel = Biquad::lowpass(360.0 + rng.uniform() * 90.0, 0.9, sr);
        let mut bp_sole = Biquad::bandpass(1400.0 + rng.uniform() * 400.0, 1.3, sr);

        for k in 0..len {
            if start + k >= n {
                break;
            }
            let t = k as f64 / sr;
            let heel = lp_heel.process(rng.normal()) * (-t * 34.0).exp();
            let sole = if t > 0.028 {
                let ts = t - 0.028;
                bp_sole.process(rng.normal()) * (-ts * 52.0).exp() * 0.35
            } else {
                0.0
            };
            raw[start + k] += (heel + sole) * gain;
        }
    }
    finalize_sfx(&raw)
}

fn synth_door_close(rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (1.3 * sr) as usize;
    let mut raw = vec![0.0f64; n];

    let mut lp_thud = Biquad::lowpass(290.0, 0.85, sr);
    let mut bp_latch = Biquad::bandpass(2600.0, 2.2, sr);

    for i in 0..n {
        let t = i as f64 / sr;
        // 1. Petit clic de pêne à 0.05 s
        let click1 = if t >= 0.04 && t < 0.12 {
            let tc = t - 0.04;
            bp_latch.process(rng.normal()) * (-tc * 110.0).exp() * 0.35
        } else {
            0.0
        };
        // 2. Impact sourd du battant en bois à 0.11 s
        let thud = if t >= 0.10 {
            let tt = t - 0.10;
            let wood_mode = (2.0 * PI * 118.0 * tt).sin() * (-tt * 22.0).exp() * 0.55
                + (2.0 * PI * 195.0 * tt).sin() * (-tt * 32.0).exp() * 0.25;
            let impact = lp_thud.process(rng.normal()) * (-tt * 26.0).exp() * 1.1;
            wood_mode + impact
        } else {
            0.0
        };
        // 3. Verrouillage final discret à 0.24 s
        let latch2 = if t >= 0.24 && t < 0.34 {
            let tl = t - 0.24;
            (2.0 * PI * 1850.0 * tl).sin() * (-tl * 95.0).exp() * 0.22
        } else {
            0.0
        };
        raw[i] = click1 + thud + latch2;
    }
    finalize_sfx(&raw)
}

fn synth_foghorn(rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (4.0 * sr) as usize;
    let mut raw = vec![0.0f64; n];
    let mut lp = Biquad::lowpass(920.0, 0.707, sr);
    let mut bp_air = Biquad::bandpass(420.0, 1.5, sr);

    let f0 = 110.0; // La2 grave et chaleureux
    for i in 0..n {
        let t = i as f64 / sr;
        let attack = (t / 0.35).min(1.0);
        let release = if t > 2.6 {
            ((4.0 - t) / 1.4).max(0.0).powf(1.5)
        } else {
            1.0
        };
        let env = attack * release;
        let drift = 1.0 - 0.006 * (t / 4.0) + 0.002 * (2.0 * PI * 2.2 * t).sin();
        let f = f0 * drift;
        let horn = (2.0 * PI * f * t).sin() * 0.55
            + (2.0 * PI * f * 2.0 * t).sin() * 0.28
            + (2.0 * PI * f * 3.0 * t + 0.3).sin() * 0.14
            + (2.0 * PI * f * 4.0 * t + 0.7).sin() * 0.06;
        let breath = bp_air.process(rng.normal()) * 0.08;
        raw[i] = lp.process((horn + breath) * env);
    }
    finalize_sfx(&raw)
}

fn synth_whoosh(rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (1.15 * sr) as usize;
    let mut raw = vec![0.0f64; n];
    let mut pink = PinkNoise::new();
    let mut bp = Biquad::bandpass(300.0, 1.8, sr);

    for i in 0..n {
        let frac = i as f64 / n as f64;
        if i % 32 == 0 {
            let arc = (PI * frac).sin();
            let freq = 220.0 + 1550.0 * arc.powf(1.6);
            bp.update_bandpass(freq, 1.8, sr);
        }
        let env = (PI * frac).sin().powf(1.5);
        raw[i] = bp.process(pink.next(rng.normal())) * env;
    }
    finalize_sfx(&raw)
}

fn synth_chime(_rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let n = (2.2 * sr) as usize;
    let mut raw = vec![0.0f64; n];

    // Deux notes douces façon vibraphone / clochette feutrée (Mi5 -> Si5 discret)
    let notes = [(0.0_f64, 659.25_f64, 0.75_f64), (0.14_f64, 987.77_f64, 0.45_f64)];
    for (start_s, freq, amp) in notes {
        let start = (start_s * sr) as usize;
        for i in start..n {
            let t = (i - start) as f64 / sr;
            let attack = (t / 0.008).min(1.0);
            let tone = (2.0 * PI * freq * t).sin() * (-t * 2.1).exp()
                + (2.0 * PI * freq * 2.0 * t).sin() * (-t * 4.5).exp() * 0.22
                + (2.0 * PI * freq * 3.0 * t).sin() * (-t * 8.0).exp() * 0.06;
            raw[i] += tone * attack * amp;
        }
    }
    finalize_sfx(&raw)
}

// --- 4 Musiques (vraies progressions harmoniques douces, sans bourdon agressif) ---

/// Additionne une note douce (timbre clavier feutré / Rhodes chaud) dans `buf`.
fn add_warm_note(buf: &mut [f64], start_s: f64, dur_s: f64, freq: f64, amp: f64) {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let start = (start_s * sr) as usize;
    let len = (dur_s * sr) as usize;
    let attack_s = (0.045_f64).min(dur_s * 0.25);
    let release_s = (0.45_f64).min(dur_s * 0.45);

    for k in 0..len {
        let idx = start + k;
        if idx >= buf.len() {
            break;
        }
        let t = k as f64 / sr;
        let att = (t / attack_s).min(1.0);
        let rel = if t > dur_s - release_s {
            ((dur_s - t) / release_s).max(0.0)
        } else {
            1.0
        };
        let decay = (-t * 0.42).exp();
        let env = att * rel * (0.35 + 0.65 * decay);

        // Fondamentale chaude + 2e harmonique très douce + léger chorus naturel
        let fundamental = (2.0 * PI * freq * t).sin() * 0.72
            + (2.0 * PI * (freq * 1.0018) * t + 0.4).sin() * 0.18;
        let overtone = (2.0 * PI * freq * 2.0 * t).sin() * (-t * 2.2).exp() * 0.14
            + (2.0 * PI * freq * 3.0 * t).sin() * (-t * 4.5).exp() * 0.04;
        buf[idx] += (fundamental + overtone) * env * amp;
    }
}

/// Applique un passe-bas chaleureux et une légère réverbération par ligne à retard douce.
fn apply_warm_space(buf: &mut [f64]) {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let mut lp = Biquad::lowpass(2400.0, 0.707, sr);
    let d1 = (0.113 * sr) as usize;
    let d2 = (0.197 * sr) as usize;
    let mut out = vec![0.0f64; buf.len()];
    for i in 0..buf.len() {
        let dry = lp.process(buf[i]);
        let r1 = if i >= d1 { out[i - d1] * 0.24 } else { 0.0 };
        let r2 = if i >= d2 { out[i - d2] * 0.16 } else { 0.0 };
        out[i] = dry + r1 + r2;
    }
    buf.copy_from_slice(&out);
}

fn synth_music_calm(_rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let loop_s = 16.0;
    let overlap_s = 2.0;
    let target = (loop_s * sr) as usize;
    let overlap = (overlap_s * sr) as usize;
    let mut raw = vec![0.0f64; target + overlap];

    // Progression douce Am9 -> Fmaj7 -> Cmaj9 -> G6 (4 s par accord)
    let chords: [&[f64]; 4] = [
        &[220.00, 261.63, 329.63, 392.00, 493.88], // Am9
        &[174.61, 220.00, 261.63, 329.63, 392.00], // Fmaj9
        &[130.81, 261.63, 329.63, 392.00, 493.88], // Cmaj7
        &[196.00, 246.94, 293.66, 329.63, 392.00], // G6
    ];

    for rep in 0..2 {
        for (c_idx, notes) in chords.iter().enumerate() {
            let base_t = rep as f64 * loop_s + c_idx as f64 * 4.0;
            if base_t >= loop_s + overlap_s {
                break;
            }
            for (n_idx, &freq) in notes.iter().enumerate() {
                let arp = n_idx as f64 * 0.14;
                let amp = if n_idx == 0 { 0.28 } else { 0.16 };
                add_warm_note(&mut raw, base_t + arp, 4.1 - arp * 0.5, freq, amp);
            }
        }
    }

    apply_warm_space(&mut raw);
    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS * 0.85)
}

fn synth_music_tension(_rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let loop_s = 16.0;
    let overlap_s = 2.0;
    let target = (loop_s * sr) as usize;
    let overlap = (overlap_s * sr) as usize;
    let mut raw = vec![0.0f64; target + overlap];

    // Progression retenue en Ré mineur : Dm(add9) -> Bbmaj7/D -> Gm6 -> Asus4
    let chords: [&[f64]; 4] = [
        &[146.83, 220.00, 261.63, 329.63], // Dm9 retenu
        &[146.83, 233.08, 293.66, 349.23], // Bbmaj7/D
        &[196.00, 233.08, 293.66, 329.63], // Gm6
        &[110.00, 220.00, 293.66, 329.63], // Asus4
    ];

    for rep in 0..2 {
        for (c_idx, notes) in chords.iter().enumerate() {
            let base_t = rep as f64 * loop_s + c_idx as f64 * 4.0;
            if base_t >= loop_s + overlap_s {
                break;
            }
            // Basse posée + accords feutrés espacés
            for (n_idx, &freq) in notes.iter().enumerate() {
                let offset = n_idx as f64 * 0.35;
                let amp = if n_idx == 0 { 0.30 } else { 0.14 };
                add_warm_note(&mut raw, base_t + offset, 3.8, freq, amp);
            }
            // Pulsation douce à la noire pointée sur la quinte
            add_warm_note(&mut raw, base_t + 2.0, 1.8, notes[1], 0.11);
        }
    }

    apply_warm_space(&mut raw);
    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS * 0.80)
}

fn synth_music_curious(_rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let loop_s = 14.0;
    let overlap_s = 2.0;
    let target = (loop_s * sr) as usize;
    let overlap = (overlap_s * sr) as usize;
    let mut raw = vec![0.0f64; target + overlap];

    // Progression lumineuse documentaire : Gmaj7 -> Em9 -> Cmaj7 -> D6 (3.5 s par accord)
    let chords: [&[f64]; 4] = [
        &[196.00, 246.94, 293.66, 369.99, 493.88],
        &[164.81, 246.94, 293.66, 369.99, 440.00],
        &[130.81, 246.94, 261.63, 329.63, 392.00],
        &[146.83, 220.00, 293.66, 369.99, 440.00],
    ];

    for rep in 0..2 {
        for (c_idx, notes) in chords.iter().enumerate() {
            let base_t = rep as f64 * loop_s + c_idx as f64 * 3.5;
            if base_t >= loop_s + overlap_s {
                break;
            }
            // Tapis doux + petit motif arpégé curieux
            add_warm_note(&mut raw, base_t, 3.4, notes[0], 0.24);
            add_warm_note(&mut raw, base_t + 0.05, 3.3, notes[1], 0.14);
            for step in 0..4 {
                let note = notes[2 + (step % 3)];
                add_warm_note(&mut raw, base_t + step as f64 * 0.78, 1.1, note, 0.15);
            }
        }
    }

    apply_warm_space(&mut raw);
    finalize_seamless_bed(&raw, target, overlap, BED_TARGET_RMS * 0.85)
}

fn synth_jingle_short(_rng: &mut Rng) -> Vec<f32> {
    let sr = STUDIO_SAMPLE_RATE as f64;
    let total_s = 3.8;
    let mut raw = vec![0.0f64; (total_s * sr) as usize];

    // Motif ascendant chaleureux en Do majeur (Cmaj9) résolu en douceur
    add_warm_note(&mut raw, 0.05, 3.4, 130.81, 0.28); // C3
    add_warm_note(&mut raw, 0.08, 3.3, 196.00, 0.18); // G3
    add_warm_note(&mut raw, 0.12, 1.2, 261.63, 0.22); // C4
    add_warm_note(&mut raw, 0.42, 1.3, 329.63, 0.22); // E4
    add_warm_note(&mut raw, 0.72, 1.5, 392.00, 0.24); // G4
    add_warm_note(&mut raw, 1.05, 2.4, 493.88, 0.22); // B4
    add_warm_note(&mut raw, 1.38, 2.2, 587.33, 0.18); // D5

    apply_warm_space(&mut raw);
    let mut out: Vec<f32> = raw.iter().map(|&v| v as f32).collect();
    // Fondu de sortie propre sur la dernière seconde
    let fade = (0.9 * sr) as usize;
    let start_fade = out.len().saturating_sub(fade);
    for i in 0..(out.len() - start_fade) {
        let t = 1.0 - (i as f32 / fade as f32);
        out[start_fade + i] *= t * t;
    }
    normalize_rms_safe(&mut out, BED_TARGET_RMS * 0.9);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "podvault_sounds_test_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_test_wav(path: &Path, sr: u32, samples: &[f32]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let data_bytes = (samples.len() * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&(16u32).to_le_bytes());
        buf.extend_from_slice(&(1u16).to_le_bytes()); // PCM
        buf.extend_from_slice(&(1u16).to_le_bytes()); // mono
        buf.extend_from_slice(&sr.to_le_bytes());
        buf.extend_from_slice(&(sr * 2).to_le_bytes());
        buf.extend_from_slice(&(2u16).to_le_bytes());
        buf.extend_from_slice(&(16u16).to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn builtin_catalogue_contains_all_required_sounds_deterministic_and_clip_free() {
        let items = catalogue();
        let expected_ambiences = [
            "rain",
            "wind",
            "sea_waves",
            "clock_tick",
            "fireplace",
            "night_crickets",
            "room_tone",
            "city_distant",
        ];
        let expected_sfx = [
            "thunder",
            "footsteps",
            "door_close",
            "foghorn",
            "whoosh",
            "chime",
        ];
        let expected_music = [
            "music_calm",
            "music_tension",
            "music_curious",
            "jingle_short",
        ];

        for id in expected_ambiences {
            let info = items.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("Manque {id}"));
            assert_eq!(info.kind, SoundKind::Ambience);
        }
        for id in expected_sfx {
            let info = items.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("Manque {id}"));
            assert_eq!(info.kind, SoundKind::Sfx);
        }
        for id in expected_music {
            let info = items.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("Manque {id}"));
            assert_eq!(info.kind, SoundKind::Music);
        }

        // Chaque son intégré : déterministe, non silencieux, aucun NaN, aucun écrêtage
        for info in &items {
            let a = synthesize_builtin(&info.id, 42).unwrap();
            let b = synthesize_builtin(&info.id, 42).unwrap();
            assert_eq!(a.len(), b.len(), "Longueur non déterministe pour {}", info.id);
            assert_eq!(a, b, "Synthèse non déterministe pour {}", info.id);
            assert!(!a.is_empty());

            let mut peak = 0.0f32;
            for &s in &a {
                assert!(s.is_finite(), "NaN/Inf dans {}", info.id);
                peak = peak.max(s.abs());
            }
            assert!(peak > 0.02, "Son {} quasi silencieux (peak={peak})", info.id);
            assert!(
                peak <= 0.96,
                "Son {} écrête (peak={peak} > 0.96)",
                info.id
            );
        }
    }

    #[test]
    fn user_sounds_scan_handles_ids_collisions_and_unreadable_files() {
        let dir = temp_dir("user_scan");
        let tone: Vec<f32> = (0..4410)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44100.0).sin() * 0.4)
            .collect();

        // 1. Collision avec un son intégré ("rain")
        write_test_wav(&dir.join("ambiances").join("Rain.wav"), 44100, &tone);
        // 2. Nom avec accents et espaces
        write_test_wav(
            &dir.join("bruitages").join("Cloche d'église.wav"),
            22050,
            &tone,
        );
        // 3. Fichier corrompu -> ignoré avec avertissement
        fs::create_dir_all(dir.join("musiques")).unwrap();
        fs::write(dir.join("musiques").join("corrompu.mp3"), b"not an mp3").unwrap();
        // 4. Musique valide
        write_test_wav(&dir.join("musiques").join("Thème Doux.wav"), 44100, &tone);

        let (cat, warnings) = SoundCatalogue::with_user_dir(&dir);

        // Collision résolue : "rain" reste intégré, l'utilisateur devient "rain_2"
        assert!(cat.get("rain").is_some());
        let rain2 = cat.get("rain_2").expect("Collision rain_2 attendue");
        assert_eq!(rain2.kind, SoundKind::Ambience);

        // Accents normalisés
        let cloche = cat.get("cloche_d_eglise").expect("cloche_d_eglise attendu");
        assert_eq!(cloche.kind, SoundKind::Sfx);
        let decoded = cat.load_sfx("cloche_d_eglise").unwrap();
        // Rééchantillonné de 22050 Hz vers 44100 Hz -> environ 2x plus d'échantillons
        assert!(decoded.len() > tone.len() * 3 / 2);

        // Musique valide lue en flux continu
        assert!(cat.get("theme_doux").is_some());
        let mut stream = cat.open_bed_stream("theme_doux").unwrap();
        let mut block = vec![0.0f32; 8000];
        stream.read_block(&mut block);
        assert!(block.iter().any(|&s| s.abs() > 0.01));

        // Fichier corrompu -> avertissement sans faire échouer le catalogue
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].path.ends_with("corrompu.mp3"));

        // Bouclage continu au-delà de la durée du fichier utilisateur (0.1 s -> lecture sur 0.5 s)
        let mut stream = cat.open_bed_stream("theme_doux").unwrap();
        let mut long_buf = vec![0.0f32; 22_050];
        stream.read_block(&mut long_buf);
        assert!(long_buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(long_buf[18_000..].iter().any(|&s| s.abs() > 0.01));

        let _ = fs::remove_dir_all(&dir);
    }
}
