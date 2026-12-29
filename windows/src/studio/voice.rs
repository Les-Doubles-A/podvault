//! Moteur vocal local PodVault Studio (Qwen3-TTS via worker Python persistant).
//!
//! - Installation à la demande dans `%LOCALAPPDATA%/podvault/PodVault/data/studio-voix` via `uv`.
//! - Variable d'environnement `PODVAULT_VOICE_PYTHON` pour pointer vers un Python déjà prêt.
//! - Protocole JSON ligne par ligne avec un worker persistant (`voice_worker.py`), isolé dans un
//!   Job Object Windows pour garantir l'arrêt propre de l'arbre de processus lancé (et lui seul).
//! - Caches persistants pour les voix de référence (partagées sur toute une série) et les répliques
//!   (reprise après coupure et régénération d'une réplique isolée).
//! - `VoiceQuality::Draft` est traité comme `VoiceQuality::Standard` (Qwen3-TTS-12Hz-0.6B-Base),
//!   car 0.6B est le plus petit modèle Qwen3-TTS exploitable sur GPU et aucun repli CPU n'est viable.

use crate::studio::model::{Participant, VoiceQuality};
use crate::studio::script::{Cue, EpisodeScript};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Script Python persistant embarqué dans le binaire et écrit sur disque au lancement.
pub const VOICE_WORKER_SCRIPT: &str = include_str!("voice_worker.py");

pub const ENV_VOICE_PYTHON: &str = "PODVAULT_VOICE_PYTHON";
pub const VOICE_SUBDIR_NAME: &str = "studio-voix";
pub const INSTALL_MARKER_FILE: &str = "install_ready.json";

/// Versions figées, validées sur GTX 1070 Ti 8 Go (cu128 ne gère pas Pascal ; float16 plante en 0.6B).
pub const PINNED_PYTHON_VERSION: &str = "3.12";
pub const PINNED_TORCH_VERSION: &str = "2.8.0";
pub const PINNED_TORCHAUDIO_VERSION: &str = "2.8.0";
pub const PYTORCH_CU126_INDEX: &str = "https://download.pytorch.org/whl/cu126";
pub const PINNED_QWEN_TTS_VERSION: &str = "0.1.1";
pub const PINNED_SOUNDFILE_VERSION: &str = "0.14.0";

pub const MODEL_VOICE_DESIGN_ID: &str = "Qwen/Qwen3-TTS-12Hz-1.7B-VoiceDesign";
pub const MODEL_BASE_STANDARD_ID: &str = "Qwen/Qwen3-TTS-12Hz-0.6B-Base";
pub const MODEL_BASE_HIGH_ID: &str = "Qwen/Qwen3-TTS-12Hz-1.7B-Base";

pub const VOICE_CACHE_VERSION: u32 = 2;
pub const LINE_CACHE_VERSION: u32 = 2;
pub const MAX_BATCH_SIZE: usize = 4;

/// Seuils de VRAM libre exigés avant chargement.
pub const MIN_VRAM_VOICE_DESIGN_BYTES: u64 = 5 * 1024 * 1024 * 1024; // 5,0 Go (modèle 4,4 Go)
pub const MIN_VRAM_STANDARD_BYTES: u64 = 5 * 1024 * 1024 * 1024; // 5,0 Go (modèle 0.6B 4,6 Go)
pub const MIN_VRAM_HIGH_BYTES: u64 = 6656 * 1024 * 1024; // 6,5 Go (modèle 1.7B 6,1 Go)

const STDERR_TAIL_LIMIT: usize = 40;
const MIN_VALID_WAV_BYTES: u64 = 44;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Variante effective du modèle de clonage vocal.
///
/// `VoiceQuality::Draft` est mappé sur `ModelVariant::Standard` (`0.6B-Base`),
/// le plus petit modèle Qwen3-TTS local fonctionnel sur GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVariant {
    Standard,
    High,
}

impl ModelVariant {
    pub fn from_quality(quality: VoiceQuality) -> Self {
        match quality {
            // VoiceQuality::Draft est volontairement traité comme Standard (0.6B-Base) :
            // aucun modèle Qwen3-TTS plus léger n'existe et le CPU seul est inutilisable.
            VoiceQuality::Draft | VoiceQuality::Standard => Self::Standard,
            VoiceQuality::High => Self::High,
        }
    }

    pub fn model_id(self) -> &'static str {
        match self {
            Self::Standard => MODEL_BASE_STANDARD_ID,
            Self::High => MODEL_BASE_HIGH_ID,
        }
    }

    pub fn required_vram_bytes(self) -> u64 {
        match self {
            Self::Standard => MIN_VRAM_STANDARD_BYTES,
            Self::High => MIN_VRAM_HIGH_BYTES,
        }
    }

    pub fn label_fr(self) -> &'static str {
        match self {
            Self::Standard => "Standard (0.6B)",
            Self::High => "Haute qualité (1.7B)",
        }
    }
}

#[cfg(test)]
pub fn required_vram_bytes(quality: VoiceQuality) -> u64 {
    ModelVariant::from_quality(quality).required_vram_bytes()
}

/// Estimation de l'espace disque annoncé à l'utilisateur avant installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallEstimate {
    pub runtime_gb_tenths: u32,
    pub voice_design_model_gb_tenths: u32,
    pub standard_model_gb_tenths: u32,
    pub high_model_gb_tenths: u32,
    pub initial_install_total_gb_tenths: u32,
    pub summary_fr: String,
}

pub fn install_size_estimate() -> InstallEstimate {
    InstallEstimate {
        runtime_gb_tenths: 70,
        voice_design_model_gb_tenths: 36,
        standard_model_gb_tenths: 24,
        high_model_gb_tenths: 36,
        initial_install_total_gb_tenths: 130,
        summary_fr: "Installation complète du moteur vocal local : environ 13 Go au total \
                     (~7 Go pour Python 3.12, PyTorch CUDA 12.6 et Qwen3-TTS, + ~3,6 Go pour le modèle \
                     de création de voix VoiceDesign, + ~2,4 Go pour le modèle Standard 0.6B). \
                     Le modèle Haute qualité 1.7B (~3,6 Go supplémentaires) n'est téléchargé que si vous choisissez cette qualité."
            .to_string(),
    }
}

/// Détail d'une réplique qui a échoué après toutes les reprises isolées.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedLine {
    pub index: usize,
    pub stable_key: String,
    pub speaker: String,
    pub reason: String,
}

/// Erreurs structurées du sous-système vocal, toutes accompagnées d'un message clair en français.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceError {
    NotInstalled(String),
    UvNotFound(String),
    NoCuda(String),
    InsufficientVram {
        required_bytes: u64,
        free_bytes: u64,
        total_bytes: u64,
        device_name: String,
        quality_label: String,
    },
    PartialSynthFailure {
        succeeded_count: usize,
        failed_lines: Vec<FailedLine>,
    },
    WorkerCrashed {
        exit_code: Option<i32>,
        stderr_tail: Vec<String>,
    },
    Timeout {
        command: String,
        timeout_s: u64,
        stderr_tail: Vec<String>,
    },
    Cancelled,
    Protocol(String),
    WorkerRemote {
        code: String,
        message: String,
    },
    Io(String),
    InvalidInput(String),
}

impl fmt::Display for VoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled(msg) => write!(f, "Moteur vocal non installé : {msg}"),
            Self::UvNotFound(msg) => write!(f, "{msg}"),
            Self::NoCuda(msg) => write!(f, "{msg}"),
            Self::InsufficientVram {
                required_bytes,
                free_bytes,
                total_bytes,
                device_name,
                quality_label,
            } => write!(
                f,
                "Mémoire vidéo (VRAM) libre insuffisante sur {} pour {} : {:.1} Go libres sur {:.1} Go ({:.1} Go requis). \
                 Un autre programme (navigateur, jeu, logiciel vidéo ou autre outil IA) occupe probablement la carte graphique. \
                 Fermez-le manuellement puis réessayez.",
                device_name,
                quality_label,
                bytes_to_gib(*free_bytes),
                bytes_to_gib(*total_bytes),
                bytes_to_gib(*required_bytes),
            ),
            Self::PartialSynthFailure {
                succeeded_count,
                failed_lines,
            } => {
                writeln!(
                    f,
                    "Synthèse partielle : {} réplique(s) réussie(s) et mise(s) en cache, {} en échec :",
                    succeeded_count,
                    failed_lines.len()
                )?;
                for fl in failed_lines {
                    writeln!(
                        f,
                        "  - Réplique #{} ({}) : {}",
                        fl.index + 1,
                        fl.speaker,
                        fl.reason
                    )?;
                }
                Ok(())
            }
            Self::WorkerCrashed {
                exit_code,
                stderr_tail,
            } => {
                write!(
                    f,
                    "Le processus vocal s'est arrêté de façon inattendue (code {:?}).",
                    exit_code
                )?;
                if !stderr_tail.is_empty() {
                    write!(f, "\nDernières lignes stderr :\n{}", stderr_tail.join("\n"))?;
                }
                Ok(())
            }
            Self::Timeout {
                command,
                timeout_s,
                stderr_tail,
            } => {
                write!(
                    f,
                    "Délai dépassé ({timeout_s} s) lors de la commande vocale « {command} »."
                )?;
                if !stderr_tail.is_empty() {
                    write!(f, "\nDernières lignes stderr :\n{}", stderr_tail.join("\n"))?;
                }
                Ok(())
            }
            Self::Cancelled => write!(f, "Synthèse vocale annulée."),
            Self::Protocol(msg) => write!(f, "Erreur de protocole du worker vocal : {msg}"),
            Self::WorkerRemote { code, message } => {
                write!(f, "Erreur du moteur vocal [{code}] : {message}")
            }
            Self::Io(msg) => write!(f, "Erreur d'entrée/sortie vocale : {msg}"),
            Self::InvalidInput(msg) => write!(f, "Entrée vocale invalide : {msg}"),
        }
    }
}

impl std::error::Error for VoiceError {}

fn bytes_to_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

// ============================================================================
// Gestion de l'installation à la demande (%LOCALAPPDATA%/.../studio-voix)
// ============================================================================

#[cfg(test)]
pub fn default_voice_root() -> PathBuf {
    directories::ProjectDirs::from("com", "podvault", "PodVault")
        .map(|d| d.data_local_dir().join(VOICE_SUBDIR_NAME))
        .unwrap_or_else(|| PathBuf::from(VOICE_SUBDIR_NAME))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonSource {
    EnvOverride,
    ManagedVenv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallState {
    Ready {
        python_path: PathBuf,
        source: PythonSource,
    },
    NotInstalled {
        reason: String,
    },
    Incomplete {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstallMarker {
    version: u32,
    python: String,
    torch: String,
    torchaudio: String,
    qwen_tts: String,
    soundfile: String,
    cuda_verified: bool,
    models_prepared: bool,
    installed_at: String,
}

#[derive(Debug, Clone)]
pub struct InstallProgress {
    pub step: String,
    pub done: u32,
    pub total: u32,
}

pub fn venv_python_path(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        root.join("venv").join("Scripts").join("python.exe")
    }
    #[cfg(not(windows))]
    {
        root.join("venv").join("bin").join("python")
    }
}

pub fn check_install_state(root: &Path) -> InstallState {
    check_install_state_with_env(root, std::env::var_os(ENV_VOICE_PYTHON))
}

pub fn check_install_state_with_env(
    root: &Path,
    env_override: Option<std::ffi::OsString>,
) -> InstallState {
    if let Some(raw) = env_override {
        let trimmed = raw.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(&trimmed);
            if candidate.is_file() {
                return InstallState::Ready {
                    python_path: candidate,
                    source: PythonSource::EnvOverride,
                };
            }
            return InstallState::NotInstalled {
                reason: format!(
                    "La variable {ENV_VOICE_PYTHON} pointe vers un fichier introuvable : « {trimmed} »."
                ),
            };
        }
    }

    let py = venv_python_path(root);
    let marker_path = root.join(INSTALL_MARKER_FILE);

    if !py.is_file() && !marker_path.is_file() {
        return InstallState::NotInstalled {
            reason: "Le moteur vocal local n'est pas encore installé.".to_string(),
        };
    }

    if !py.is_file() {
        return InstallState::Incomplete {
            reason: "L'environnement virtuel Python est absent ou corrompu (reprise d'installation nécessaire).".to_string(),
        };
    }

    if !marker_path.is_file() {
        return InstallState::Incomplete {
            reason: "Une installation précédente n'a pas été finalisée (reprise possible).".to_string(),
        };
    }

    match fs::read_to_string(&marker_path)
        .ok()
        .and_then(|s| serde_json::from_str::<InstallMarker>(&s).ok())
    {
        Some(marker)
            if marker.cuda_verified
                && marker.models_prepared
                && marker.python == PINNED_PYTHON_VERSION
                && marker.torch == PINNED_TORCH_VERSION
                && marker.torchaudio == PINNED_TORCHAUDIO_VERSION
                && marker.qwen_tts == PINNED_QWEN_TTS_VERSION
                && marker.soundfile == PINNED_SOUNDFILE_VERSION =>
        {
            InstallState::Ready {
                python_path: py,
                source: PythonSource::ManagedVenv,
            }
        }
        _ => InstallState::Incomplete {
            reason: "La version installée du moteur vocal est obsolète ou non vérifiée (mise à jour nécessaire).".to_string(),
        },
    }
}

pub fn uv_missing_instructions() -> String {
    "L'outil « uv » est introuvable sur cet ordinateur. Il permet d'installer rapidement Python 3.12 et le moteur vocal local sans toucher au reste du système.\n\
     Pour l'installer sous Windows (PowerShell) :\n  \
     powershell -ExecutionPolicy ByPass -c \"irm https://astral.sh/uv/install.ps1 | iex\"\n\
     ou via winget :\n  \
     winget install --id=astral-sh.uv -e\n\
     Redémarrez ensuite PodVault et relancez l'installation."
        .to_string()
}

pub fn find_uv() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "uv.exe" } else { "uv" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let base = PathBuf::from(home);
        for rel in [
            Path::new(".local").join("bin").join(exe_name),
            Path::new(".cargo").join("bin").join(exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local).join("uv").join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Installe (ou reprend l'installation) du moteur vocal dans `root` via `uv`.
///
/// Ne jamais appeler automatiquement au démarrage : uniquement à la demande explicite
/// de l'utilisateur (plusieurs Go à télécharger).
pub fn install_voice_engine(
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(InstallProgress),
) -> Result<PathBuf, VoiceError> {
    install_voice_engine_with_uv(root, find_uv(), cancel, progress)
}

fn install_voice_engine_with_uv(
    root: &Path,
    uv_bin: Option<PathBuf>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(InstallProgress),
) -> Result<PathBuf, VoiceError> {
    let uv = uv_bin.ok_or_else(|| VoiceError::UvNotFound(uv_missing_instructions()))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(VoiceError::Cancelled);
    }

    fs::create_dir_all(root).map_err(|e| {
        VoiceError::Io(format!(
            "Impossible de créer le dossier « {} » : {e}",
            root.display()
        ))
    })?;

    // Supprime un éventuel marqueur obsolète avant de commencer
    let marker_path = root.join(INSTALL_MARKER_FILE);
    let _ = fs::remove_file(&marker_path);

    let venv_dir = root.join("venv");
    let py_path = venv_python_path(root);

    // Étape 1 : création de l'environnement virtuel Python 3.12 (reprise si déjà présent)
    progress(InstallProgress {
        step: format!("Préparation de l'environnement Python {PINNED_PYTHON_VERSION}"),
        done: 0,
        total: 5,
    });
    if !py_path.is_file() {
        run_cancellable_command(
            &uv,
            &[
                "venv",
                "--python",
                PINNED_PYTHON_VERSION,
                &venv_dir.to_string_lossy(),
            ],
            cancel,
            Duration::from_secs(600),
            "uv venv",
        )?;
    }

    // Étape 2 : PyTorch 2.8.0+cu126 & torchaudio 2.8.0+cu126
    progress(InstallProgress {
        step: "Installation de PyTorch 2.8.0 (CUDA 12.6)".to_string(),
        done: 1,
        total: 5,
    });
    let torch_spec = format!("torch=={PINNED_TORCH_VERSION}+cu126");
    let torchaudio_spec = format!("torchaudio=={PINNED_TORCHAUDIO_VERSION}+cu126");
    run_cancellable_command(
        &uv,
        &[
            "pip",
            "install",
            "--python",
            &py_path.to_string_lossy(),
            "--extra-index-url",
            PYTORCH_CU126_INDEX,
            "--index-strategy",
            "unsafe-best-match",
            &torch_spec,
            &torchaudio_spec,
        ],
        cancel,
        Duration::from_secs(3600),
        "uv pip install torch+cu126",
    )?;

    // Fichier de contraintes pour empêcher qwen-tts d'écraser torch+cu126 par un wheel CPU
    let constraints_path = root.join("constraints.txt");
    let constraints = format!("{torch_spec}\n{torchaudio_spec}\n");
    fs::write(&constraints_path, constraints)
        .map_err(|e| VoiceError::Io(format!("Écriture de constraints.txt impossible : {e}")))?;

    // Étape 3 : qwen-tts & soundfile figés
    progress(InstallProgress {
        step: format!(
            "Installation de qwen-tts {PINNED_QWEN_TTS_VERSION} et soundfile {PINNED_SOUNDFILE_VERSION}"
        ),
        done: 2,
        total: 5,
    });
    let qwen_spec = format!("qwen-tts=={PINNED_QWEN_TTS_VERSION}");
    let sf_spec = format!("soundfile=={PINNED_SOUNDFILE_VERSION}");
    run_cancellable_command(
        &uv,
        &[
            "pip",
            "install",
            "--python",
            &py_path.to_string_lossy(),
            "--extra-index-url",
            PYTORCH_CU126_INDEX,
            "--index-strategy",
            "unsafe-best-match",
            "-c",
            &constraints_path.to_string_lossy(),
            &qwen_spec,
            &sf_spec,
        ],
        cancel,
        Duration::from_secs(1800),
        "uv pip install qwen-tts",
    )?;

    // Étape 4 : test d'import et de disponibilité CUDA avant le téléchargement des modèles
    progress(InstallProgress {
        step: "Vérification des modules et du GPU CUDA".to_string(),
        done: 3,
        total: 5,
    });
    let probe_code = "import torch, torchaudio, qwen_tts, soundfile; \
                      assert torch.cuda.is_available(), 'CUDA indisponible sur cette machine'; \
                      print(torch.__version__, torch.cuda.get_device_name(0))";
    run_cancellable_command(
        &py_path,
        &["-c", probe_code],
        cancel,
        Duration::from_secs(120),
        "vérification CUDA et imports",
    )?;

    // Étape 5 : téléchargement des modèles de base (VoiceDesign + 0.6B-Base, reprise possible)
    progress(InstallProgress {
        step: "Téléchargement des modèles vocaux (VoiceDesign + Standard 0.6B, ~9 Go)".to_string(),
        done: 4,
        total: 5,
    });
    {
        let mut engine = ProcessVoiceEngine::spawn(&py_path, root, WorkerTimeouts::default())?;
        let prep_res = engine.prepare_models(
            &PrepareModelsRequest {
                models: vec![
                    MODEL_VOICE_DESIGN_ID.to_string(),
                    MODEL_BASE_STANDARD_ID.to_string(),
                ],
            },
            cancel,
        );
        let _ = engine.shutdown();
        prep_res?;
    }

    let marker = InstallMarker {
        version: 2,
        python: PINNED_PYTHON_VERSION.to_string(),
        torch: PINNED_TORCH_VERSION.to_string(),
        torchaudio: PINNED_TORCHAUDIO_VERSION.to_string(),
        qwen_tts: PINNED_QWEN_TTS_VERSION.to_string(),
        soundfile: PINNED_SOUNDFILE_VERSION.to_string(),
        cuda_verified: true,
        models_prepared: true,
        installed_at: chrono::Utc::now().to_rfc3339(),
    };
    let json = serde_json::to_string_pretty(&marker)
        .map_err(|e| VoiceError::Io(format!("Sérialisation du marqueur : {e}")))?;
    atomic_write_bytes(&marker_path, json.as_bytes())?;

    progress(InstallProgress {
        step: "Moteur vocal et modèles prêts".to_string(),
        done: 5,
        total: 5,
    });
    Ok(py_path)
}

fn configure_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn run_cancellable_command(
    program: &Path,
    args: &[&str],
    cancel: &AtomicBool,
    timeout: Duration,
    label: &str,
) -> Result<(), VoiceError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(VoiceError::Cancelled);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_no_window(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| VoiceError::Io(format!("Impossible de lancer « {label} » : {e}")))?;
    let mut tree = ProcessTreeGuard::attach(&child);

    // Draine stdout & stderr pour éviter tout interblocage sur les tubes Windows
    let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
        STDERR_TAIL_LIMIT,
    )));
    let stdout_handle = child.stdout.take().map(|out| {
        thread::spawn(move || {
            let reader = BufReader::new(out);
            for _ in reader.lines() {}
        })
    });
    let stderr_tail_clone = Arc::clone(&stderr_tail);
    let stderr_handle = child.stderr.take().map(|err| {
        thread::spawn(move || {
            drain_stderr(BufReader::new(err), &stderr_tail_clone);
        })
    });

    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            tree.terminate(&mut child);
            let _ = child.wait();
            if let Some(h) = stdout_handle {
                let _ = h.join();
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            return Err(VoiceError::Cancelled);
        }
        if started.elapsed() > timeout {
            tree.terminate(&mut child);
            let _ = child.wait();
            if let Some(h) = stdout_handle {
                let _ = h.join();
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            let tail = snapshot_tail(&stderr_tail);
            return Err(VoiceError::Timeout {
                command: label.to_string(),
                timeout_s: timeout.as_secs(),
                stderr_tail: tail,
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                if status.success() {
                    return Ok(());
                }
                let tail = snapshot_tail(&stderr_tail);
                return Err(VoiceError::WorkerCrashed {
                    exit_code: status.code(),
                    stderr_tail: tail,
                });
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                tree.terminate(&mut child);
                return Err(VoiceError::Io(format!("Attente de « {label} » : {e}")));
            }
        }
    }
}

fn snapshot_tail(tail: &Arc<Mutex<VecDeque<String>>>) -> Vec<String> {
    tail.lock()
        .map(|b| b.iter().cloned().collect())
        .unwrap_or_default()
}

// ============================================================================
// Job Object Windows : tue uniquement l'arbre lancé, jamais autre chose
// ============================================================================

struct ProcessTreeGuard {
    #[cfg(windows)]
    job_handle: *mut std::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    pub struct IoCounters {
        pub read_operation_count: u64,
        pub write_operation_count: u64,
        pub other_operation_count: u64,
        pub read_transfer_count: u64,
        pub write_transfer_count: u64,
        pub other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectBasicLimitInformation {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectExtendedLimitInformation {
        pub basic_limit_information: JobObjectBasicLimitInformation,
        pub io_info: IoCounters,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        pub fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        pub fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        pub fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> i32;
        pub fn CloseHandle(h_object: Handle) -> i32;
    }
}

impl ProcessTreeGuard {
    fn attach(child: &Child) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            unsafe {
                let job = win_job::CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return Self {
                        job_handle: std::ptr::null_mut(),
                    };
                }
                let mut info = win_job::JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags =
                    win_job::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_set = win_job::SetInformationJobObject(
                    job,
                    win_job::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const win_job::JobObjectExtendedLimitInformation).cast(),
                    std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>() as u32,
                );
                let proc_handle = child.as_raw_handle();
                let ok_assign = if ok_set != 0 {
                    win_job::AssignProcessToJobObject(job, proc_handle)
                } else {
                    0
                };
                if ok_assign == 0 {
                    win_job::CloseHandle(job);
                    return Self {
                        job_handle: std::ptr::null_mut(),
                    };
                }
                Self { job_handle: job }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    fn terminate(&mut self, child: &mut Child) {
        #[cfg(windows)]
        {
            if !self.job_handle.is_null() {
                unsafe {
                    win_job::TerminateJobObject(self.job_handle, 1);
                }
            }
        }
        let _ = child.kill();
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if !self.job_handle.is_null() {
                unsafe {
                    win_job::CloseHandle(self.job_handle);
                }
                self.job_handle = std::ptr::null_mut();
            }
        }
    }
}

// ============================================================================
// Protocole & Trait VoiceEngine (injectable en test)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub protocol_version: u32,
    pub python_version: Option<String>,
    pub torch_version: Option<String>,
    pub cuda_version: Option<String>,
    pub qwen_tts_version: Option<String>,
    pub soundfile_version: Option<String>,
    pub cuda_available: bool,
    pub device_name: Option<String>,
    pub vram_total_bytes: u64,
    pub vram_free_bytes: u64,
    pub loaded_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareModelsRequest {
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedModel {
    pub repo_id: String,
    pub local_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareModelsResponse {
    #[serde(default)]
    pub prepared: Vec<PreparedModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesignVoiceRequest {
    pub description: String,
    pub text: String,
    pub language: String,
    pub seed: u64,
    pub output_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesignVoiceResponse {
    pub path: PathBuf,
    pub duration_s: f64,
    pub sample_rate: u32,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceReference {
    pub ref_audio: PathBuf,
    pub ref_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthLineItem {
    pub index: usize,
    pub speaker: String,
    pub text: String,
    pub language: String,
    pub seed: u64,
    pub output_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthRequest {
    pub model_variant: ModelVariant,
    pub references: HashMap<String, VoiceReference>,
    pub lines: Vec<SynthLineItem>,
    pub max_batch_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthLineResult {
    pub index: usize,
    pub path: PathBuf,
    pub duration_s: f64,
    pub sample_rate: u32,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthLineFailure {
    pub index: usize,
    pub reason: String,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthResponse {
    pub results: Vec<SynthLineResult>,
    #[serde(default)]
    pub failed: Vec<SynthLineFailure>,
    #[serde(default)]
    pub final_batch_size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodeMp3Request {
    pub input_wav: PathBuf,
    pub output_mp3: PathBuf,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodeMp3Response {
    pub path: PathBuf,
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub size_bytes: u64,
    #[serde(default)]
    pub target_bitrate_kbps: u32,
}

/// Trait injectable permettant de tester toute l'orchestration vocale sans GPU ni réseau.
pub trait VoiceEngine: Send {
    fn info(&mut self, cancel: &AtomicBool) -> Result<WorkerInfo, VoiceError>;
    fn prepare_models(
        &mut self,
        req: &PrepareModelsRequest,
        cancel: &AtomicBool,
    ) -> Result<PrepareModelsResponse, VoiceError>;
    fn design_voice(
        &mut self,
        req: &DesignVoiceRequest,
        cancel: &AtomicBool,
    ) -> Result<DesignVoiceResponse, VoiceError>;
    fn synth(
        &mut self,
        req: &SynthRequest,
        cancel: &AtomicBool,
    ) -> Result<SynthResponse, VoiceError>;
    fn encode_mp3(
        &mut self,
        req: &EncodeMp3Request,
        cancel: &AtomicBool,
    ) -> Result<EncodeMp3Response, VoiceError>;
    fn shutdown(&mut self) -> Result<(), VoiceError>;
}

/// Délais maximaux par commande du worker persistant.
#[derive(Debug, Clone, Copy)]
pub struct WorkerTimeouts {
    pub info: Duration,
    pub prepare_models: Duration,
    pub design_voice: Duration,
    pub synth: Duration,
    pub encode_mp3: Duration,
    pub shutdown: Duration,
}

impl Default for WorkerTimeouts {
    fn default() -> Self {
        Self {
            // 120 s : import torch + initialisation CUDA peuvent dépasser 10-30 s sur disque lent
            info: Duration::from_secs(120),
            // 6 heures (annulable à tout moment via cancel) : téléchargement de plusieurs Go
            prepare_models: Duration::from_secs(6 * 3600),
            design_voice: Duration::from_secs(600),
            synth: Duration::from_secs(900),
            encode_mp3: Duration::from_secs(600),
            shutdown: Duration::from_secs(10),
        }
    }
}

/// Client du processus persistant `voice_worker.py`.
pub struct ProcessVoiceEngine {
    child: Child,
    tree_guard: ProcessTreeGuard,
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<Result<String, String>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    next_id: u64,
    timeouts: WorkerTimeouts,
    stopped: bool,
}

/// Lit stderr jusqu'à la fin du processus, quel que soit l'encodage : `cmd.exe` écrit dans la
/// page de code locale (« exécutable » n'y est pas de l'UTF-8). Cesser de lire fermerait le
/// tuyau et ferait planter le worker à sa prochaine écriture.
fn drain_stderr(mut reader: impl BufRead, tail: &Mutex<VecDeque<String>>) {
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        let line = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string();
        if let Ok(mut buf) = tail.lock() {
            if buf.len() >= STDERR_TAIL_LIMIT {
                buf.pop_front();
            }
            buf.push_back(line);
        }
    }
}

impl ProcessVoiceEngine {
    /// Écrit `voice_worker.py` sur disque dans `script_dir` puis lance le processus persistant.
    pub fn spawn(
        python_path: &Path,
        script_dir: &Path,
        timeouts: WorkerTimeouts,
    ) -> Result<Self, VoiceError> {
        let script_path = materialize_worker_script(script_dir)?;
        Self::spawn_custom_script(python_path, &script_path, timeouts)
    }

    /// Lance un script Python donné (utilisé par `spawn` et par les tests avec script factice).
    pub fn spawn_custom_script(
        python_path: &Path,
        script_path: &Path,
        timeouts: WorkerTimeouts,
    ) -> Result<Self, VoiceError> {
        let mut cmd = Command::new(python_path);
        cmd.arg("-u")
            .arg(script_path)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_no_window(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::Io(format!(
                "Impossible de démarrer le worker vocal ({}) : {e}",
                python_path.display()
            ))
        })?;
        let tree_guard = ProcessTreeGuard::attach(&child);

        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::Io("Impossible d'ouvrir stdout du worker vocal.".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::Io("Impossible d'ouvrir stderr du worker vocal.".into()))?;

        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });

        let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
            STDERR_TAIL_LIMIT,
        )));
        let stderr_clone = Arc::clone(&stderr_tail);
        thread::spawn(move || {
            drain_stderr(BufReader::new(stderr), &stderr_clone);
        });

        Ok(Self {
            child,
            tree_guard,
            stdin,
            stdout_rx: rx,
            stderr_tail,
            next_id: 1,
            timeouts,
            stopped: false,
        })
    }

    pub fn stderr_tail(&self) -> Vec<String> {
        snapshot_tail(&self.stderr_tail)
    }

    fn kill_tree(&mut self) {
        self.stdin.take();
        self.tree_guard.terminate(&mut self.child);
        let _ = self.child.wait();
        self.stopped = true;
    }

    fn send_command(
        &mut self,
        cmd_name: &str,
        mut body: serde_json::Map<String, serde_json::Value>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<serde_json::Value, VoiceError> {
        if self.stopped {
            return Err(VoiceError::Protocol(
                "Le worker vocal est déjà arrêté.".to_string(),
            ));
        }
        if cancel.load(Ordering::Relaxed) {
            self.kill_tree();
            return Err(VoiceError::Cancelled);
        }

        let req_id = self.next_id;
        self.next_id += 1;
        body.insert("id".to_string(), serde_json::json!(req_id));
        body.insert("cmd".to_string(), serde_json::json!(cmd_name));

        let encoded = serde_json::to_string(&serde_json::Value::Object(body))
            .map_err(|e| VoiceError::Protocol(format!("Sérialisation JSON : {e}")))?;

        if let Some(stdin) = self.stdin.as_mut() {
            if let Err(e) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
                // Donne un court instant à stderr pour capter la trace Python éventuelle
                thread::sleep(Duration::from_millis(50));
                let code = self.child.try_wait().ok().flatten().and_then(|s| s.code());
                let tail = self.stderr_tail();
                self.kill_tree();
                return Err(VoiceError::WorkerCrashed {
                    exit_code: code,
                    stderr_tail: if tail.is_empty() {
                        vec![format!("Échec d'écriture stdin : {e}")]
                    } else {
                        tail
                    },
                });
            }
        } else {
            return Err(VoiceError::Protocol("Canal stdin fermé.".to_string()));
        }

        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Relaxed) {
                self.kill_tree();
                return Err(VoiceError::Cancelled);
            }

            let now = Instant::now();
            if now >= deadline {
                let tail = self.stderr_tail();
                self.kill_tree();
                return Err(VoiceError::Timeout {
                    command: cmd_name.to_string(),
                    timeout_s: timeout.as_secs(),
                    stderr_tail: tail,
                });
            }

            let wait_slice = Duration::from_millis(50).min(deadline - now);
            match self.stdout_rx.recv_timeout(wait_slice) {
                Ok(Ok(raw_line)) => {
                    let trimmed = raw_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let val: serde_json::Value =
                        serde_json::from_str(trimmed).map_err(|e| {
                            VoiceError::Protocol(format!(
                                "Réponse JSON invalide du worker : {e} (ligne : {trimmed})"
                            ))
                        })?;

                    let ok = val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if !ok {
                        let code = val
                            .get("code")
                            .and_then(|v| v.as_str())
                            .unwrap_or("worker_error")
                            .to_string();
                        let message = val
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Erreur inconnue du worker")
                            .to_string();
                        if code == "no_cuda" {
                            return Err(VoiceError::NoCuda(message));
                        }
                        return Err(VoiceError::WorkerRemote { code, message });
                    }

                    let resp_id = val.get("id").and_then(|v| v.as_u64());
                    if let Some(got_id) = resp_id {
                        if got_id != req_id {
                            return Err(VoiceError::Protocol(format!(
                                "Désynchronisation d'identifiant de requête (attendu {req_id}, reçu {got_id})."
                            )));
                        }
                    }

                    return Ok(val.get("data").cloned().unwrap_or(serde_json::Value::Null));
                }
                Ok(Err(io_err)) => {
                    thread::sleep(Duration::from_millis(50));
                    let code = self.child.try_wait().ok().flatten().and_then(|s| s.code());
                    let mut tail = self.stderr_tail();
                    tail.push(format!("Erreur lecture stdout : {io_err}"));
                    self.kill_tree();
                    return Err(VoiceError::WorkerCrashed {
                        exit_code: code,
                        stderr_tail: tail,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Processus fermé : attend brièvement le code retour et les dernières lignes stderr
                    let exit_code = self.child.wait().ok().and_then(|s| s.code());
                    thread::sleep(Duration::from_millis(40));
                    let tail = self.stderr_tail();
                    self.stopped = true;
                    return Err(VoiceError::WorkerCrashed {
                        exit_code,
                        stderr_tail: tail,
                    });
                }
            }
        }
    }
}

impl VoiceEngine for ProcessVoiceEngine {
    fn info(&mut self, cancel: &AtomicBool) -> Result<WorkerInfo, VoiceError> {
        let data = self.send_command("info", serde_json::Map::new(), self.timeouts.info, cancel)?;
        serde_json::from_value(data)
            .map_err(|e| VoiceError::Protocol(format!("Décodage WorkerInfo : {e}")))
    }

    fn prepare_models(
        &mut self,
        req: &PrepareModelsRequest,
        cancel: &AtomicBool,
    ) -> Result<PrepareModelsResponse, VoiceError> {
        let body = match serde_json::to_value(req) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => return Err(VoiceError::Protocol("Sérialisation PrepareModelsRequest".into())),
        };
        let data = self.send_command(
            "prepare_models",
            body,
            self.timeouts.prepare_models,
            cancel,
        )?;
        serde_json::from_value(data)
            .map_err(|e| VoiceError::Protocol(format!("Décodage PrepareModelsResponse : {e}")))
    }

    fn design_voice(
        &mut self,
        req: &DesignVoiceRequest,
        cancel: &AtomicBool,
    ) -> Result<DesignVoiceResponse, VoiceError> {
        let body = match serde_json::to_value(req) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => return Err(VoiceError::Protocol("Sérialisation DesignVoiceRequest".into())),
        };
        let data = self.send_command("design_voice", body, self.timeouts.design_voice, cancel)?;
        serde_json::from_value(data)
            .map_err(|e| VoiceError::Protocol(format!("Décodage DesignVoiceResponse : {e}")))
    }

    fn synth(
        &mut self,
        req: &SynthRequest,
        cancel: &AtomicBool,
    ) -> Result<SynthResponse, VoiceError> {
        let body = match serde_json::to_value(req) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => return Err(VoiceError::Protocol("Sérialisation SynthRequest".into())),
        };
        let data = self.send_command("synth", body, self.timeouts.synth, cancel)?;
        serde_json::from_value(data)
            .map_err(|e| VoiceError::Protocol(format!("Décodage SynthResponse : {e}")))
    }

    fn encode_mp3(
        &mut self,
        req: &EncodeMp3Request,
        cancel: &AtomicBool,
    ) -> Result<EncodeMp3Response, VoiceError> {
        let body = match serde_json::to_value(req) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => return Err(VoiceError::Protocol("Sérialisation EncodeMp3Request".into())),
        };
        let data = self.send_command("encode_mp3", body, self.timeouts.encode_mp3, cancel)?;
        serde_json::from_value(data)
            .map_err(|e| VoiceError::Protocol(format!("Décodage EncodeMp3Response : {e}")))
    }

    fn shutdown(&mut self) -> Result<(), VoiceError> {
        if self.stopped {
            return Ok(());
        }
        let never_cancel = AtomicBool::new(false);
        let res = self.send_command(
            "shutdown",
            serde_json::Map::new(),
            self.timeouts.shutdown,
            &never_cancel,
        );
        self.stdin.take();
        // Laisse jusqu'à 2 s pour une sortie propre, sinon tue l'arbre
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.stopped = true;
                return res.map(|_| ());
            }
            thread::sleep(Duration::from_millis(30));
        }
        self.kill_tree();
        res.map(|_| ())
    }
}

impl Drop for ProcessVoiceEngine {
    fn drop(&mut self) {
        if !self.stopped {
            // Essaie un shutdown très court puis tue l'arbre de processus
            self.timeouts.shutdown = Duration::from_millis(500);
            let _ = self.shutdown();
            if !self.stopped {
                self.kill_tree();
            }
        }
    }
}

/// Écrit `voice_worker.py` sur disque de manière atomique si absent ou différent.
pub fn materialize_worker_script(dir: &Path) -> Result<PathBuf, VoiceError> {
    fs::create_dir_all(dir)
        .map_err(|e| VoiceError::Io(format!("Création du dossier worker impossible : {e}")))?;
    let target = dir.join("voice_worker.py");
    if let Ok(existing) = fs::read_to_string(&target) {
        if existing == VOICE_WORKER_SCRIPT {
            return Ok(target);
        }
    }
    atomic_write_bytes(&target, VOICE_WORKER_SCRIPT.as_bytes())?;
    Ok(target)
}

fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), VoiceError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| VoiceError::Io(format!("Création du dossier parent impossible : {e}")))?;
    }
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = target.with_extension(format!("tmp.{pid}.{nanos}"));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| VoiceError::Io(format!("Création fichier temporaire : {e}")))?;
        f.write_all(bytes)
            .map_err(|e| VoiceError::Io(format!("Écriture fichier temporaire : {e}")))?;
        let _ = f.sync_all();
    }
    if let Err(e) = fs::rename(&tmp, target) {
        // Sur Windows, rename échoue parfois si la cible existe déjà selon la version / verrou
        let _ = fs::remove_file(target);
        if let Err(e2) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            return Err(VoiceError::Io(format!(
                "Renommage atomique vers {} échoué : {e} / {e2}",
                target.display()
            )));
        }
    }
    Ok(())
}

// ============================================================================
// Vérification VRAM, clés de cache, regroupement par longueur & orchestration
// ============================================================================

/// Vérifie la disponibilité CUDA et la VRAM libre sans jamais fermer aucun programme tiers.
pub fn check_vram(
    info: &WorkerInfo,
    required_bytes: u64,
    quality_label: &str,
) -> Result<(), VoiceError> {
    if !info.cuda_available {
        return Err(VoiceError::NoCuda(
            "Aucun GPU NVIDIA CUDA disponible. Le processeur seul est inutilisable avec Qwen3-TTS (aucun repli CPU)."
                .to_string(),
        ));
    }
    if info.vram_free_bytes < required_bytes {
        return Err(VoiceError::InsufficientVram {
            required_bytes,
            free_bytes: info.vram_free_bytes,
            total_bytes: info.vram_total_bytes,
            device_name: info
                .device_name
                .clone()
                .unwrap_or_else(|| "GPU NVIDIA".to_string()),
            quality_label: quality_label.to_string(),
        });
    }
    Ok(())
}

fn sha256_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hasher.update(b"\x1f");
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn seed_from_hex_key(hex_key: &str) -> u64 {
    let prefix = hex_key.get(0..8).unwrap_or("0000000b");
    u64::from_str_radix(prefix, 16).unwrap_or(11) & 0x7FFF_FFFF
}

/// Clé de cache d'une voix de référence : hachage(participant_id + description + langue + version).
///
/// L'identifiant du participant est inclus pour que deux participants partageant la même
/// description de voix reçoivent tout de même une voix (et une graine) distinctes.
pub fn voice_ref_cache_key(
    participant_id: &str,
    voice_description: &str,
    language: &str,
) -> String {
    let pid = participant_id.trim();
    let desc = voice_description.trim();
    let lang = language.trim().to_lowercase();
    let ver = VOICE_CACHE_VERSION.to_string();
    sha256_hex(&[&ver, pid, desc, &lang])
}

/// Clé stable d'une réplique : hachage(locuteur + texte + numéro d'occurrence de ce couple).
///
/// Indépendante de la position dans le script : insérer ou supprimer une réplique n'invalide pas
/// la clé ni la graine des répliques suivantes.
pub fn line_stable_key(speaker: &str, text: &str, occurrence: usize) -> String {
    let occ_s = occurrence.to_string();
    sha256_hex(&["line_stable", speaker.trim(), text.trim(), &occ_s])
}

/// Calcule la clé stable de chaque `Cue::Line` d'un script, dans l'ordre logique du script.
/// À utiliser pour indexer `EpisodeSynthOptions::line_seed_overrides` de manière résistante aux insertions.
pub fn script_line_stable_keys(script: &EpisodeScript) -> Vec<String> {
    let mut counts: HashMap<(&str, &str), usize> = HashMap::new();
    let mut keys = Vec::new();
    for chapter in &script.chapters {
        for cue in &chapter.cues {
            if let Cue::Line { speaker, text, .. } = cue {
                let spk = speaker.trim();
                let txt = text.trim();
                let occ = counts.entry((spk, txt)).or_insert(0);
                keys.push(line_stable_key(spk, txt, *occ));
                *occ += 1;
            }
        }
    }
    keys
}

/// Dérive une graine déterministe et indépendante de la position pour une réplique.
pub fn stable_line_seed(base_seed: u64, stable_key: &str) -> u64 {
    let base_s = base_seed.to_string();
    let digest = sha256_hex(&["line_seed", &base_s, stable_key]);
    seed_from_hex_key(&digest)
}

/// Clé de cache d'une réplique : hachage(texte, voix, modèle, graine, version).
pub fn line_cache_key(
    text: &str,
    voice_ref_key: &str,
    model_id: &str,
    seed: u64,
) -> String {
    let ver = LINE_CACHE_VERSION.to_string();
    let seed_s = seed.to_string();
    sha256_hex(&[&ver, text.trim(), voice_ref_key, model_id, &seed_s])
}

/// Texte de référence phonétiquement riche utilisé pour créer la voix de référence d'un participant.
pub fn reference_prompt_text(language: &str) -> &'static str {
    let norm = language.trim().to_lowercase();
    if norm.starts_with("en") {
        "Good evening everyone. Tonight we take a calm, clear look at how small details shape great stories over time."
    } else if norm.starts_with("es") {
        "Buenas noches a todos. Hoy exploramos con calma y claridad cómo los pequeños detalles construyen las grandes historias."
    } else if norm.starts_with("de") {
        "Guten Abend zusammen. Heute schauen wir ruhig und klar darauf, wie kleine Details große Geschichten formen."
    } else if norm.starts_with("it") {
        "Buonasera a tutti. Oggi osserviamo con calma e chiarezza come i piccoli dettagli costruiscono le grandi storie."
    } else {
        "Bonsoir à toutes et à tous. Ce soir, nous prenons le temps d'observer calmement comment les petits détails façonnent les grandes histoires."
    }
}

/// Regroupe les indices de répliques par longueur voisine (lots de `max_batch_size` max, plafonné à 4)
/// tout en ordonnant les lots selon leur premier indice logique.
///
/// L'appelant reconstitue ensuite le vecteur final dans l'ordre logique `0..n`.
pub fn group_lines_for_batching(
    indices_and_lengths: &[(usize, usize)],
    max_batch_size: usize,
) -> Vec<Vec<usize>> {
    if indices_and_lengths.is_empty() {
        return Vec::new();
    }
    let cap = max_batch_size.clamp(1, MAX_BATCH_SIZE);
    let mut sorted = indices_and_lengths.to_vec();
    sorted.sort_by_key(|&(idx, len)| (len, idx));

    let mut batches: Vec<Vec<usize>> = sorted
        .chunks(cap)
        .map(|chunk| {
            let mut ids: Vec<usize> = chunk.iter().map(|&(idx, _)| idx).collect();
            ids.sort_unstable();
            ids
        })
        .collect();

    // Trie les lots par plus petit indice logique pour une progression naturelle
    batches.sort_by_key(|b| b.first().copied().unwrap_or(usize::MAX));
    batches
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VoiceRefMetadata {
    version: u32,
    participant_id: String,
    key: String,
    description: String,
    language: String,
    ref_text: String,
    seed: u64,
}

#[derive(Debug, Clone)]
pub struct SynthProgress {
    pub step: String,
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone)]
pub struct EpisodeSynthOptions {
    pub quality: VoiceQuality,
    pub language: String,
    pub cache_dir: PathBuf,
    pub base_seed: u64,
    /// Surcharge optionnelle de graine indexée par clé stable (`script_line_stable_keys`).
    /// Survit aux insertions/suppressions de répliques dans le script.
    pub line_seed_overrides: HashMap<String, u64>,
    /// Chemins locaux optionnels des modèles (pour un fonctionnement 100 % hors-ligne).
    pub voice_design_model_path: Option<PathBuf>,
    pub base_model_path: Option<PathBuf>,
}

// Statistiques de cache et références vocales utilisées par les diagnostics et tests.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SynthesizedEpisode {
    /// Un chemin WAV par `Cue::Line`, strictement dans l'ordre logique du script.
    pub line_paths: Vec<PathBuf>,
    /// Voix de référence par identifiant de participant.
    pub voice_ref_paths: HashMap<String, PathBuf>,
    pub voice_ref_cache_hits: usize,
    pub line_cache_hits: usize,
    pub lines_synthesized: usize,
}

fn is_valid_cached_wav(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > MIN_VALID_WAV_BYTES)
        .unwrap_or(false)
}

/// Synthétise toutes les répliques d'un épisode (avec caches de voix de référence et de répliques,
/// vérification VRAM, regroupement par longueur, reprise après coupure et annulation).
pub fn synthesize_episode(
    engine: &mut dyn VoiceEngine,
    script: &EpisodeScript,
    participants: &[Participant],
    opts: &EpisodeSynthOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(SynthProgress),
) -> Result<SynthesizedEpisode, VoiceError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(VoiceError::Cancelled);
    }

    let participant_map: HashMap<&str, &Participant> = participants
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    // Extrait toutes les répliques dans l'ordre logique exact
    let mut script_lines: Vec<(&str, &str)> = Vec::new();
    for chapter in &script.chapters {
        for cue in &chapter.cues {
            if let Cue::Line { speaker, text, .. } = cue {
                if !participant_map.contains_key(speaker.as_str()) {
                    return Err(VoiceError::InvalidInput(format!(
                        "Intervenant « {speaker} » absent de la liste des participants."
                    )));
                }
                script_lines.push((speaker.as_str(), text.as_str()));
            }
        }
    }

    let voices_dir = opts.cache_dir.join("voices");
    let lines_dir = opts.cache_dir.join("lines");
    fs::create_dir_all(&voices_dir)
        .map_err(|e| VoiceError::Io(format!("Création cache voix impossible : {e}")))?;
    fs::create_dir_all(&lines_dir)
        .map_err(|e| VoiceError::Io(format!("Création cache répliques impossible : {e}")))?;

    let variant = ModelVariant::from_quality(opts.quality);
    let model_id = variant.model_id();

    // Identifie les participants réellement utilisés dans le script (ordre déterministe)
    let mut used_speakers: Vec<&str> = Vec::new();
    let mut seen_speakers: HashSet<&str> = HashSet::new();
    for &(spk, _) in &script_lines {
        if seen_speakers.insert(spk) {
            used_speakers.push(spk);
        }
    }

    // Calcule les clés de cache et chemins des voix de référence
    struct SpeakerRefPlan<'a> {
        speaker_id: &'a str,
        description: String,
        key: String,
        wav_path: PathBuf,
        meta_path: PathBuf,
        ref_text: String,
        seed: u64,
    }

    let mut ref_plans: HashMap<String, SpeakerRefPlan<'_>> = HashMap::new();
    let mut missing_refs: Vec<String> = Vec::new();
    let mut voice_ref_cache_hits = 0usize;

    for &spk in &used_speakers {
        let p = participant_map[spk];
        let desc = if p.voice_description.trim().is_empty() {
            format!("Voix naturelle et claire de {}", p.name)
        } else {
            p.voice_description.trim().to_string()
        };
        let key = voice_ref_cache_key(spk, &desc, &opts.language);
        let wav_path = voices_dir.join(format!("{key}.wav"));
        let meta_path = voices_dir.join(format!("{key}.json"));
        let default_ref_text = reference_prompt_text(&opts.language).to_string();

        let (cached, ref_text) = if is_valid_cached_wav(&wav_path) {
            let loaded_text = fs::read_to_string(&meta_path)
                .ok()
                .and_then(|s| serde_json::from_str::<VoiceRefMetadata>(&s).ok())
                .map(|m| m.ref_text)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(default_ref_text);
            (true, loaded_text)
        } else {
            (false, default_ref_text)
        };

        if cached {
            voice_ref_cache_hits += 1;
        } else {
            missing_refs.push(spk.to_string());
        }

        let seed = seed_from_hex_key(&key);
        ref_plans.insert(
            spk.to_string(),
            SpeakerRefPlan {
                speaker_id: spk,
                description: desc,
                key,
                wav_path,
                meta_path,
                ref_text,
                seed,
            },
        );
    }

    // Calcule les clés stables, graines stables et chemins de cache pour chaque réplique
    struct LinePlan {
        index: usize,
        stable_key: String,
        speaker: String,
        text: String,
        seed: u64,
        wav_path: PathBuf,
    }

    let stable_keys = script_line_stable_keys(script);
    let mut line_plans: Vec<LinePlan> = Vec::with_capacity(script_lines.len());
    let mut line_cache_hits = 0usize;
    let mut uncached_indices_and_len: Vec<(usize, usize)> = Vec::new();

    for (idx, (&(spk, text), stable_key)) in script_lines.iter().zip(stable_keys.into_iter()).enumerate() {
        let ref_plan = &ref_plans[spk];
        let seed = opts
            .line_seed_overrides
            .get(&stable_key)
            .copied()
            .unwrap_or_else(|| stable_line_seed(opts.base_seed, &stable_key));
        let key = line_cache_key(text, &ref_plan.key, model_id, seed);
        let wav_path = lines_dir.join(format!("{key}.wav"));
        let cached = is_valid_cached_wav(&wav_path);
        if cached {
            line_cache_hits += 1;
        } else {
            uncached_indices_and_len.push((idx, text.chars().count()));
        }
        line_plans.push(LinePlan {
            index: idx,
            stable_key,
            speaker: spk.to_string(),
            text: text.to_string(),
            seed,
            wav_path,
        });
    }

    let total_work = (missing_refs.len() + uncached_indices_and_len.len()) as u32;
    let mut done_work = 0u32;

    // Si tout est déjà en cache (reprise complète), aucun appel GPU ni téléchargement n'est nécessaire !
    if total_work == 0 {
        progress(SynthProgress {
            step: "Toutes les répliques proviennent du cache".to_string(),
            done: 1,
            total: 1,
        });
        let voice_ref_paths = ref_plans
            .into_iter()
            .map(|(k, v)| (k, v.wav_path))
            .collect();
        let line_paths = line_plans.into_iter().map(|l| l.wav_path).collect();
        return Ok(SynthesizedEpisode {
            line_paths,
            voice_ref_paths,
            voice_ref_cache_hits,
            line_cache_hits,
            lines_synthesized: 0,
        });
    }

    // Étape 0 : préparation / téléchargement préalable des seuls modèles nécessaires
    // (délai long et annulable pour éviter un timeout dans design_voice / synth au 1er lancement).
    let mut models_to_prepare: Vec<String> = Vec::new();
    if !missing_refs.is_empty() && opts.voice_design_model_path.is_none() {
        models_to_prepare.push(MODEL_VOICE_DESIGN_ID.to_string());
    }
    if !uncached_indices_and_len.is_empty() && opts.base_model_path.is_none() {
        models_to_prepare.push(model_id.to_string());
    }
    if !models_to_prepare.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return Err(VoiceError::Cancelled);
        }
        progress(SynthProgress {
            step: "Préparation des modèles vocaux (téléchargement si nécessaire)".to_string(),
            done: 0,
            total: total_work,
        });
        engine.prepare_models(
            &PrepareModelsRequest {
                models: models_to_prepare,
            },
            cancel,
        )?;
    }

    // Vérifie CUDA + VRAM libre avant de charger les modèles
    let worker_info = engine.info(cancel)?;
    if !missing_refs.is_empty() {
        check_vram(
            &worker_info,
            MIN_VRAM_VOICE_DESIGN_BYTES,
            "Création de voix (VoiceDesign 1.7B)",
        )?;
    }
    if !uncached_indices_and_len.is_empty() {
        check_vram(
            &worker_info,
            variant.required_vram_bytes(),
            variant.label_fr(),
        )?;
    }

    // Étape 1 : création des voix de référence manquantes
    for spk in &missing_refs {
        if cancel.load(Ordering::Relaxed) {
            return Err(VoiceError::Cancelled);
        }
        let plan = &ref_plans[spk];
        progress(SynthProgress {
            step: format!("Création de la voix de référence : {}", plan.speaker_id),
            done: done_work,
            total: total_work,
        });
        let req = DesignVoiceRequest {
            description: plan.description.clone(),
            text: plan.ref_text.clone(),
            language: opts.language.clone(),
            seed: plan.seed,
            output_path: plan.wav_path.clone(),
            model_path: opts.voice_design_model_path.clone(),
        };
        engine.design_voice(&req, cancel)?;

        let meta = VoiceRefMetadata {
            version: VOICE_CACHE_VERSION,
            participant_id: plan.speaker_id.to_string(),
            key: plan.key.clone(),
            description: plan.description.clone(),
            language: opts.language.clone(),
            ref_text: plan.ref_text.clone(),
            seed: plan.seed,
        };
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            let _ = atomic_write_bytes(&plan.meta_path, json.as_bytes());
        }
        done_work += 1;
    }

    // Étape 2 : synthèse des répliques manquantes par lots de longueur voisine (max 4).
    // Si une réplique échoue même après les 4 reprises isolées, les autres répliques du lot
    // et des lots suivants sont tout de même produites et mises en cache.
    let references: HashMap<String, VoiceReference> = ref_plans
        .iter()
        .map(|(spk, plan)| {
            (
                spk.clone(),
                VoiceReference {
                    ref_audio: plan.wav_path.clone(),
                    ref_text: plan.ref_text.clone(),
                },
            )
        })
        .collect();

    let batches = group_lines_for_batching(&uncached_indices_and_len, MAX_BATCH_SIZE);
    let mut lines_synthesized = 0usize;
    let mut failed_lines: Vec<FailedLine> = Vec::new();

    for batch in batches {
        if cancel.load(Ordering::Relaxed) {
            return Err(VoiceError::Cancelled);
        }
        progress(SynthProgress {
            step: format!(
                "Synthèse vocale ({}/{})",
                line_cache_hits + lines_synthesized,
                line_plans.len()
            ),
            done: done_work,
            total: total_work,
        });

        let batch_items: Vec<SynthLineItem> = batch
            .iter()
            .map(|&idx| {
                let lp = &line_plans[idx];
                SynthLineItem {
                    index: lp.index,
                    speaker: lp.speaker.clone(),
                    text: lp.text.clone(),
                    language: opts.language.clone(),
                    seed: lp.seed,
                    output_path: lp.wav_path.clone(),
                }
            })
            .collect();

        let req = SynthRequest {
            model_variant: variant,
            references: references.clone(),
            lines: batch_items,
            max_batch_size: MAX_BATCH_SIZE,
            model_path: opts.base_model_path.clone(),
        };
        let resp = engine.synth(&req, cancel)?;
        lines_synthesized += resp.results.len();
        for fail in resp.failed {
            if let Some(lp) = line_plans.get(fail.index) {
                failed_lines.push(FailedLine {
                    index: lp.index,
                    stable_key: lp.stable_key.clone(),
                    speaker: lp.speaker.clone(),
                    reason: fail.reason,
                });
            }
        }
        done_work += batch.len() as u32;
    }

    if !failed_lines.is_empty() {
        failed_lines.sort_by_key(|f| f.index);
        return Err(VoiceError::PartialSynthFailure {
            succeeded_count: line_cache_hits + lines_synthesized,
            failed_lines,
        });
    }

    progress(SynthProgress {
        step: "Synthèse vocale terminée".to_string(),
        done: total_work,
        total: total_work,
    });

    // Restitue les chemins strictement dans l'ordre logique 0..n
    let voice_ref_paths = ref_plans
        .into_iter()
        .map(|(k, v)| (k, v.wav_path))
        .collect();
    let line_paths = line_plans.into_iter().map(|l| l.wav_path).collect();

    Ok(SynthesizedEpisode {
        line_paths,
        voice_ref_paths,
        voice_ref_cache_hits,
        line_cache_hits,
        lines_synthesized,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::script::{Chapter, SCRIPT_VERSION};
    use std::sync::atomic::AtomicUsize;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "podvault_voice_test_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_dummy_wav(path: &Path) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        // En-tête WAV PCM 16-bit mono minimal (44 octets + 32 octets de données = 76 octets)
        let mut bytes = Vec::with_capacity(76);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(68u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&(16u32).to_le_bytes());
        bytes.extend_from_slice(&(1u16).to_le_bytes()); // PCM
        bytes.extend_from_slice(&(1u16).to_le_bytes()); // mono
        bytes.extend_from_slice(&(24000u32).to_le_bytes());
        bytes.extend_from_slice(&(48000u32).to_le_bytes());
        bytes.extend_from_slice(&(2u16).to_le_bytes());
        bytes.extend_from_slice(&(16u16).to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(32u32).to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        fs::write(path, bytes).unwrap();
    }

    fn sample_participants() -> Vec<Participant> {
        vec![
            Participant {
                id: "host".into(),
                name: "Claire".into(),
                role: "Animatrice".into(),
                personality: "Clair".into(),
                voice_description: "Voix féminine chaleureuse".into(),
            },
            Participant {
                id: "guest".into(),
                name: "Marc".into(),
                role: "Expert".into(),
                personality: "Posé".into(),
                voice_description: "Voix masculine calme".into(),
            },
        ]
    }

    fn sample_script() -> EpisodeScript {
        EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Test".into(),
            summary: "Test".into(),
            chapters: vec![Chapter {
                title: "Chapitre 1".into(),
                cues: vec![
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Court.".into(),
                        tone: String::new(),
                        pan: -0.1,
                    },
                    Cue::Line {
                        speaker: "guest".into(),
                        text: "Voici une réplique beaucoup plus longue qui parle de sujets variés et détaillés sur la physique des océans.".into(),
                        tone: String::new(),
                        pan: 0.2,
                    },
                    Cue::Line {
                        speaker: "host".into(),
                        text: "Oui !".into(),
                        tone: String::new(),
                        pan: -0.1,
                    },
                    Cue::Line {
                        speaker: "guest".into(),
                        text: "Et voici une autre longue explication très développée sur la météorologie marine en hiver.".into(),
                        tone: String::new(),
                        pan: 0.2,
                    },
                    Cue::Line {
                        speaker: "host".into(),
                        text: "D'accord.".into(),
                        tone: String::new(),
                        pan: -0.1,
                    },
                ],
            }],
        }
    }

    struct FakeEngine {
        info: WorkerInfo,
        prepared_models_calls: Vec<Vec<String>>,
        design_calls: usize,
        design_seeds: Vec<u64>,
        synth_batches: Vec<Vec<usize>>,
        fail_after_batches: Option<usize>,
        fail_line_indices: HashSet<usize>,
    }

    impl FakeEngine {
        fn healthy_8gb() -> Self {
            Self {
                info: WorkerInfo {
                    protocol_version: 1,
                    python_version: Some("3.12.10".into()),
                    torch_version: Some("2.8.0+cu126".into()),
                    cuda_version: Some("12.6".into()),
                    qwen_tts_version: Some("0.1.1".into()),
                    soundfile_version: Some("0.14.0".into()),
                    cuda_available: true,
                    device_name: Some("NVIDIA GeForce GTX 1070 Ti".into()),
                    vram_total_bytes: 8 * 1024 * 1024 * 1024,
                    vram_free_bytes: 7 * 1024 * 1024 * 1024,
                    loaded_model: None,
                },
                prepared_models_calls: Vec::new(),
                design_calls: 0,
                design_seeds: Vec::new(),
                synth_batches: Vec::new(),
                fail_after_batches: None,
                fail_line_indices: HashSet::new(),
            }
        }
    }

    impl VoiceEngine for FakeEngine {
        fn info(&mut self, _cancel: &AtomicBool) -> Result<WorkerInfo, VoiceError> {
            Ok(self.info.clone())
        }

        fn prepare_models(
            &mut self,
            req: &PrepareModelsRequest,
            cancel: &AtomicBool,
        ) -> Result<PrepareModelsResponse, VoiceError> {
            if cancel.load(Ordering::Relaxed) {
                return Err(VoiceError::Cancelled);
            }
            self.prepared_models_calls.push(req.models.clone());
            Ok(PrepareModelsResponse {
                prepared: req
                    .models
                    .iter()
                    .map(|m| PreparedModel {
                        repo_id: m.clone(),
                        local_path: PathBuf::from(format!("/fake/cache/{m}")),
                    })
                    .collect(),
            })
        }

        fn design_voice(
            &mut self,
            req: &DesignVoiceRequest,
            _cancel: &AtomicBool,
        ) -> Result<DesignVoiceResponse, VoiceError> {
            self.design_calls += 1;
            self.design_seeds.push(req.seed);
            write_dummy_wav(&req.output_path);
            Ok(DesignVoiceResponse {
                path: req.output_path.clone(),
                duration_s: 3.5,
                sample_rate: 24000,
                attempts: 1,
            })
        }

        fn synth(
            &mut self,
            req: &SynthRequest,
            _cancel: &AtomicBool,
        ) -> Result<SynthResponse, VoiceError> {
            if let Some(limit) = self.fail_after_batches {
                if self.synth_batches.len() >= limit {
                    return Err(VoiceError::WorkerCrashed {
                        exit_code: Some(1),
                        stderr_tail: vec!["Simulated crash".into()],
                    });
                }
            }
            let batch_indices: Vec<usize> = req.lines.iter().map(|l| l.index).collect();
            self.synth_batches.push(batch_indices);
            let mut results = Vec::new();
            let mut failed = Vec::new();
            for item in &req.lines {
                if self.fail_line_indices.contains(&item.index) {
                    failed.push(SynthLineFailure {
                        index: item.index,
                        reason: "sortie audio vide après 4 essais isolés".into(),
                        attempts: 5,
                    });
                    continue;
                }
                write_dummy_wav(&item.output_path);
                results.push(SynthLineResult {
                    index: item.index,
                    path: item.output_path.clone(),
                    duration_s: 2.0,
                    sample_rate: 24000,
                    attempts: 1,
                });
            }
            Ok(SynthResponse {
                results,
                failed,
                final_batch_size: req.lines.len(),
            })
        }

        fn encode_mp3(
            &mut self,
            req: &EncodeMp3Request,
            _cancel: &AtomicBool,
        ) -> Result<EncodeMp3Response, VoiceError> {
            fs::write(&req.output_mp3, b"ID3fake").unwrap();
            Ok(EncodeMp3Response {
                path: req.output_mp3.clone(),
                duration_s: 2.0,
                sample_rate: 44100,
                channels: 2,
                size_bytes: 7,
                target_bitrate_kbps: req.bitrate_kbps,
            })
        }

        fn shutdown(&mut self) -> Result<(), VoiceError> {
            Ok(())
        }
    }

    #[test]
    fn draft_quality_maps_to_standard_and_vram_checks_work() {
        assert_eq!(
            ModelVariant::from_quality(VoiceQuality::Draft),
            ModelVariant::Standard
        );
        assert_eq!(required_vram_bytes(VoiceQuality::Draft), MIN_VRAM_STANDARD_BYTES);
        assert_eq!(required_vram_bytes(VoiceQuality::Standard), MIN_VRAM_STANDARD_BYTES);
        assert_eq!(required_vram_bytes(VoiceQuality::High), MIN_VRAM_HIGH_BYTES);

        // Pas de CUDA -> erreur claire sans repli CPU
        let mut info = FakeEngine::healthy_8gb().info;
        info.cuda_available = false;
        let err = check_vram(&info, MIN_VRAM_STANDARD_BYTES, "Standard").unwrap_err();
        assert!(matches!(err, VoiceError::NoCuda(_)));
        assert!(err.to_string().contains("CPU"));

        // VRAM insuffisante -> message français mentionnant un autre programme
        info.cuda_available = true;
        info.vram_free_bytes = 3 * 1024 * 1024 * 1024;
        let err = check_vram(&info, MIN_VRAM_STANDARD_BYTES, "Standard").unwrap_err();
        assert!(matches!(err, VoiceError::InsufficientVram { .. }));
        let msg = err.to_string();
        assert!(msg.contains("autre programme"));
        assert!(msg.contains("carte graphique"));
    }

    #[test]
    fn batch_grouping_groups_similar_lengths_and_caps_at_four() {
        let items = vec![
            (0, 12),
            (1, 220),
            (2, 15),
            (3, 210),
            (4, 18),
            (5, 10),
            (6, 200),
            (7, 230),
            (8, 195),
        ];
        let batches = group_lines_for_batching(&items, 10); // doit plafonner à 4
        assert!(batches.iter().all(|b| b.len() <= MAX_BATCH_SIZE));
        // Les 4 répliques courtes (0, 2, 4, 5) doivent être ensemble dans le premier lot
        assert_eq!(batches[0], vec![0, 2, 4, 5]);
        // Toutes les 9 répliques sont présentes exactement une fois
        let mut flat: Vec<usize> = batches.into_iter().flatten().collect();
        flat.sort_unstable();
        assert_eq!(flat, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn caches_resume_and_single_line_regen_preserve_logical_order() {
        let dir = temp_test_dir("cache_resume");
        let participants = sample_participants();
        let script = sample_script();
        let cancel = AtomicBool::new(false);

        let opts = EpisodeSynthOptions {
            quality: VoiceQuality::Standard,
            language: "fr".into(),
            cache_dir: dir.clone(),
            base_seed: 100,
            line_seed_overrides: HashMap::new(),
            voice_design_model_path: None,
            base_model_path: None,
        };

        // 1. Premier essai : plante après le 1er lot (4 répliques sur 5)
        let mut engine1 = FakeEngine::healthy_8gb();
        engine1.fail_after_batches = Some(1);
        let err = synthesize_episode(&mut engine1, &script, &participants, &opts, &cancel, &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, VoiceError::WorkerCrashed { .. }));
        assert_eq!(engine1.design_calls, 2); // 2 voix de référence créées
        assert_eq!(engine1.synth_batches.len(), 1); // 1 lot de 4 écrit sur disque

        // 2. Reprise : réutilise les 2 voix + les 4 répliques déjà en cache, ne synthétise que la 5e !
        let mut engine2 = FakeEngine::healthy_8gb();
        let res = synthesize_episode(&mut engine2, &script, &participants, &opts, &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(engine2.design_calls, 0);
        assert_eq!(res.voice_ref_cache_hits, 2);
        assert_eq!(res.line_cache_hits, 4);
        assert_eq!(res.lines_synthesized, 1);
        assert_eq!(res.line_paths.len(), 5);
        assert!(res.line_paths.iter().all(|p| p.is_file()));

        // Vérifie que l'ordre logique est respecté (clé de la ligne 2 == chemin à l'index 2)
        let stable_keys = script_line_stable_keys(&script);
        let host_ref_key =
            voice_ref_cache_key("host", &participants[0].voice_description, "fr");
        let line2_seed = stable_line_seed(opts.base_seed, &stable_keys[2]);
        let expected_line2 = dir
            .join("lines")
            .join(format!(
                "{}.wav",
                line_cache_key(
                    "Oui !",
                    &host_ref_key,
                    ModelVariant::Standard.model_id(),
                    line2_seed
                )
            ));
        assert_eq!(res.line_paths[2], expected_line2);

        // 3. Refaire une seule réplique (index 2, via sa clé stable) avec une nouvelle graine : 4 cache hits, 1 synthèse
        let mut opts_regen = opts.clone();
        opts_regen
            .line_seed_overrides
            .insert(stable_keys[2].clone(), 999);
        let mut engine3 = FakeEngine::healthy_8gb();
        let res3 = synthesize_episode(
            &mut engine3,
            &script,
            &participants,
            &opts_regen,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(res3.line_cache_hits, 4);
        assert_eq!(res3.lines_synthesized, 1);
        assert_ne!(res3.line_paths[2], res.line_paths[2]);
        assert_eq!(res3.line_paths[0], res.line_paths[0]);
        assert_eq!(res3.line_paths[4], res.line_paths[4]);

        // 4. Relance complète à chaud : 5 cache hits, zéro appel GPU même si VRAM = 0 !
        let mut engine4 = FakeEngine::healthy_8gb();
        engine4.info.cuda_available = false;
        let res4 = synthesize_episode(
            &mut engine4,
            &script,
            &participants,
            &opts_regen,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(res4.line_cache_hits, 5);
        assert_eq!(res4.lines_synthesized, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_state_checks_env_override_marker_and_missing_uv() {
        let dir = temp_test_dir("install_state");
        assert!(matches!(
            check_install_state_with_env(&dir, None),
            InstallState::NotInstalled { .. }
        ));

        // PODVAULT_VOICE_PYTHON pointant vers un fichier existant -> Ready
        let fake_py = dir.join("fake_python.exe");
        fs::write(&fake_py, b"stub").unwrap();
        let state = check_install_state_with_env(&dir, Some(fake_py.as_os_str().to_os_string()));
        assert_eq!(
            state,
            InstallState::Ready {
                python_path: fake_py,
                source: PythonSource::EnvOverride
            }
        );

        // Venv présent mais marqueur absent -> Incomplete
        let managed_py = venv_python_path(&dir);
        fs::create_dir_all(managed_py.parent().unwrap()).unwrap();
        fs::write(&managed_py, b"stub").unwrap();
        assert!(matches!(
            check_install_state_with_env(&dir, None),
            InstallState::Incomplete { .. }
        ));

        // Sans uv -> message explicatif
        let cancel = AtomicBool::new(false);
        let err = install_voice_engine_with_uv(&dir, None, &cancel, &mut |_| {}).unwrap_err();
        assert!(matches!(err, VoiceError::UvNotFound(_)));
        assert!(err.to_string().contains("uv"));

        let _ = fs::remove_dir_all(&dir);
    }

    fn find_system_python() -> Option<PathBuf> {
        for cand in ["python", "python3", "py"] {
            let mut cmd = Command::new(cand);
            cmd.arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_no_window(&mut cmd);
            if cmd.status().map(|s| s.success()).unwrap_or(false) {
                return Some(PathBuf::from(cand));
            }
        }
        None
    }

    #[test]
    fn process_protocol_roundtrip_crash_and_timeout_with_fake_python_worker() {
        let Some(python) = find_system_python() else {
            // Pas de Python sur la machine de CI : on ne bloque pas les tests unitaires Rust
            return;
        };
        let dir = temp_test_dir("proc_proto");
        let fake_worker = dir.join("fake_worker.py");
        fs::write(
            &fake_worker,
            r#"
import json, os, sys, time
proto_fd = os.dup(1)
os.dup2(2, 1)
proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
sys.stdout = sys.stderr

# Test de bruit sur stdout redirigé vers stderr
print("chatty library log on stdout -> should go to stderr", flush=True)

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    cmd = req.get("cmd")
    rid = req.get("id")
    if cmd == "info":
        resp = {
            "id": rid, "ok": True,
            "data": {
                "protocol_version": 1,
                "python_version": "3.11.0",
                "torch_version": "2.8.0+cu126",
                "cuda_version": "12.6",
                "qwen_tts_version": "0.1.1",
                "soundfile_version": "0.14.0",
                "cuda_available": True,
                "device_name": "Fake GPU",
                "vram_total_bytes": 8589934592,
                "vram_free_bytes": 7516192768,
                "loaded_model": None
            }
        }
        proto_out.write(json.dumps(resp) + "\n")
        proto_out.flush()
    elif cmd == "design_voice":
        if req.get("description") == "TRIGGER_CRASH":
            sys.stderr.write("FATAL: simulated worker crash\n")
            sys.stderr.flush()
            sys.exit(42)
        if req.get("description") == "TRIGGER_HANG":
            time.sleep(10)
        out = req["output_path"]
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "wb") as f:
            f.write(b"RIFF" + b"\x00" * 64)
        proto_out.write(json.dumps({"id": rid, "ok": True, "data": {"path": out, "duration_s": 2.5, "sample_rate": 24000, "attempts": 1}}) + "\n")
        proto_out.flush()
    elif cmd == "shutdown":
        proto_out.write(json.dumps({"id": rid, "ok": True, "data": {"bye": True}}) + "\n")
        proto_out.flush()
        sys.exit(0)
"#,
        )
        .unwrap();

        let timeouts = WorkerTimeouts {
            info: Duration::from_secs(5),
            prepare_models: Duration::from_secs(5),
            design_voice: Duration::from_millis(400),
            synth: Duration::from_secs(5),
            encode_mp3: Duration::from_secs(5),
            shutdown: Duration::from_secs(3),
        };
        let cancel = AtomicBool::new(false);

        // 1. Roundtrip info + design_voice + shutdown
        {
            let mut engine =
                ProcessVoiceEngine::spawn_custom_script(&python, &fake_worker, timeouts).unwrap();
            let info = engine.info(&cancel).unwrap();
            assert!(info.cuda_available);
            assert_eq!(info.device_name.as_deref(), Some("Fake GPU"));

            let out_wav = dir.join("out.wav");
            let resp = engine
                .design_voice(
                    &DesignVoiceRequest {
                        description: "Voix claire".into(),
                        text: "Bonjour".into(),
                        language: "fr".into(),
                        seed: 11,
                        output_path: out_wav.clone(),
                        model_path: None,
                    },
                    &cancel,
                )
                .unwrap();
            assert_eq!(resp.path, out_wav);
            assert!(out_wav.is_file());
            engine.shutdown().unwrap();
        }

        // 2. Détection de plantage + dernières lignes de stderr
        {
            let mut engine =
                ProcessVoiceEngine::spawn_custom_script(&python, &fake_worker, timeouts).unwrap();
            let err = engine
                .design_voice(
                    &DesignVoiceRequest {
                        description: "TRIGGER_CRASH".into(),
                        text: "Bonjour".into(),
                        language: "fr".into(),
                        seed: 11,
                        output_path: dir.join("crash.wav"),
                        model_path: None,
                    },
                    &cancel,
                )
                .unwrap_err();
            match err {
                VoiceError::WorkerCrashed {
                    exit_code,
                    stderr_tail,
                } => {
                    assert_eq!(exit_code, Some(42));
                    assert!(
                        stderr_tail.iter().any(|l| l.contains("FATAL: simulated worker crash")),
                        "stderr_tail inattendu: {stderr_tail:?}"
                    );
                }
                other => panic!("Attendu WorkerCrashed, obtenu : {other:?}"),
            }
        }

        // 3. Délai dépassé (timeout) + arrêt propre de l'arbre lancé
        {
            let mut engine =
                ProcessVoiceEngine::spawn_custom_script(&python, &fake_worker, timeouts).unwrap();
            let err = engine
                .design_voice(
                    &DesignVoiceRequest {
                        description: "TRIGGER_HANG".into(),
                        text: "Bonjour".into(),
                        language: "fr".into(),
                        seed: 11,
                        output_path: dir.join("hang.wav"),
                        model_path: None,
                    },
                    &cancel,
                )
                .unwrap_err();
            assert!(matches!(err, VoiceError::Timeout { .. }), "obtenu {err:?}");
        }

        // 4. Annulation en cours d'attente
        {
            let mut engine =
                ProcessVoiceEngine::spawn_custom_script(&python, &fake_worker, WorkerTimeouts {
                    design_voice: Duration::from_secs(10),
                    ..timeouts
                })
                .unwrap();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_clone = Arc::clone(&cancel_flag);
            let done_counter = Arc::new(AtomicUsize::new(0));
            let done_clone = Arc::clone(&done_counter);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(120));
                cancel_clone.store(true, Ordering::Relaxed);
                done_clone.fetch_add(1, Ordering::Relaxed);
            });
            let err = engine
                .design_voice(
                    &DesignVoiceRequest {
                        description: "TRIGGER_HANG".into(),
                        text: "Bonjour".into(),
                        language: "fr".into(),
                        seed: 11,
                        output_path: dir.join("cancel.wav"),
                        model_path: None,
                    },
                    &cancel_flag,
                )
                .unwrap_err();
            assert!(matches!(err, VoiceError::Cancelled), "obtenu {err:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_voice_worker_script_info_and_shutdown_roundtrip() {
        let Some(python) = find_system_python() else {
            return;
        };
        let dir = temp_test_dir("real_worker_proto");
        let cancel = AtomicBool::new(false);
        let mut engine = ProcessVoiceEngine::spawn(
            &python,
            &dir,
            WorkerTimeouts {
                info: Duration::from_secs(20),
                shutdown: Duration::from_secs(5),
                ..WorkerTimeouts::default()
            },
        )
        .unwrap();
        let info = engine.info(&cancel).unwrap();
        assert_eq!(info.protocol_version, 1);
        assert!(info.python_version.is_some());
        engine.shutdown().unwrap();
        assert!(dir.join("voice_worker.py").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inserting_a_line_in_the_middle_synthesizes_only_the_new_line_and_preserves_overrides() {
        let dir = temp_test_dir("stable_insert");
        let participants = sample_participants();
        let mut script = sample_script();
        let cancel = AtomicBool::new(false);

        let keys_before = script_line_stable_keys(&script);
        assert_eq!(keys_before.len(), 5);

        // Surcharge sur la réplique #3 ("Et voici une autre longue explication...")
        let mut overrides = HashMap::new();
        overrides.insert(keys_before[3].clone(), 7777);

        let opts = EpisodeSynthOptions {
            quality: VoiceQuality::Standard,
            language: "fr".into(),
            cache_dir: dir.clone(),
            base_seed: 42,
            line_seed_overrides: overrides,
            voice_design_model_path: None,
            base_model_path: None,
        };

        let mut engine1 = FakeEngine::healthy_8gb();
        let res1 = synthesize_episode(
            &mut engine1,
            &script,
            &participants,
            &opts,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(res1.lines_synthesized, 5);

        // Insère une nouvelle réplique au milieu (position 2, avant "Oui !" et la réplique surchargée)
        script.chapters[0].cues.insert(
            2,
            Cue::Line {
                speaker: "host".into(),
                text: "Une réplique nouvellement insérée au milieu du script.".into(),
                tone: String::new(),
                pan: -0.1,
            },
        );

        let mut engine2 = FakeEngine::healthy_8gb();
        let res2 = synthesize_episode(
            &mut engine2,
            &script,
            &participants,
            &opts,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(res2.lines_synthesized, 1, "Une seule synthèse attendue après insertion");
        assert_eq!(res2.line_cache_hits, 5);
        assert_eq!(res2.line_paths.len(), 6);
        // Les 5 anciennes répliques conservent exactement leurs fichiers en cache (y compris celle avec surcharge)
        assert_eq!(res2.line_paths[0], res1.line_paths[0]);
        assert_eq!(res2.line_paths[1], res1.line_paths[1]);
        assert_eq!(res2.line_paths[3], res1.line_paths[2]);
        assert_eq!(res2.line_paths[4], res1.line_paths[3]);
        assert_eq!(res2.line_paths[5], res1.line_paths[4]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_synth_failure_caches_other_lines_across_batches_and_lists_failures() {
        let dir = temp_test_dir("partial_fail");
        let participants = sample_participants();
        let script = sample_script(); // 5 répliques -> 2 lots (4 + 1)
        let cancel = AtomicBool::new(false);

        let opts = EpisodeSynthOptions {
            quality: VoiceQuality::Standard,
            language: "fr".into(),
            cache_dir: dir.clone(),
            base_seed: 100,
            line_seed_overrides: HashMap::new(),
            voice_design_model_path: None,
            base_model_path: None,
        };

        // La réplique #0 échoue dans le 1er lot : les 3 autres du 1er lot + la réplique du 2e lot doivent réussir !
        let mut engine1 = FakeEngine::healthy_8gb();
        engine1.fail_line_indices.insert(0);
        let err = synthesize_episode(
            &mut engine1,
            &script,
            &participants,
            &opts,
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();

        assert_eq!(
            engine1.synth_batches.len(),
            2,
            "Tous les lots suivants doivent être exécutés malgré un échec isolé"
        );
        match err {
            VoiceError::PartialSynthFailure {
                succeeded_count,
                failed_lines,
            } => {
                assert_eq!(succeeded_count, 4);
                assert_eq!(failed_lines.len(), 1);
                assert_eq!(failed_lines[0].index, 0);
                assert_eq!(failed_lines[0].speaker, "host");
            }
            other => panic!("Attendu PartialSynthFailure, obtenu : {other:?}"),
        }

        // À la relance (ex. sans échec ou avec surcharge de graine), les 4 autres répliques viennent du cache !
        let mut engine2 = FakeEngine::healthy_8gb();
        let res2 = synthesize_episode(
            &mut engine2,
            &script,
            &participants,
            &opts,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(res2.line_cache_hits, 4);
        assert_eq!(res2.lines_synthesized, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_isolated_retry_tries_four_distinct_seeds_and_continues_batch() {
        let Some(python) = find_system_python() else {
            return;
        };
        let dir = temp_test_dir("worker_4_seeds");
        let worker_path = materialize_worker_script(&dir).unwrap();
        let ref_wav = dir.join("ref.wav");
        write_dummy_wav(&ref_wav);

        // Teste directement VoiceWorkerState.handle_synth avec un modèle factice (sans GPU) :
        // - ligne 0 : rejetée en lot, réussit au 4e essai isolé (4 graines distinctes essayées)
        // - ligne 1 : toujours vide -> échoue après 4 graines isolées distinctes
        // - ligne 2 : valide dès le lot -> produite et écrite sur disque malgré l'échec de ligne 1
        let test_py = dir.join("test_retry.py");
        fs::write(
            &test_py,
            r#"
import importlib.util, json, sys, types
from pathlib import Path

worker_path = sys.argv[1]
ref_wav = sys.argv[2]
out_dir = Path(sys.argv[3])

spec = importlib.util.spec_from_file_location("vw", worker_path)
vw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vw)

# Faux torch / numpy / soundfile minimaliste si besoin : on mocke torch + atomic_write_wav + validate_waveform
recorded_seeds = []
class FakeCuda:
    @staticmethod
    def is_available(): return True
    @staticmethod
    def manual_seed_all(s): pass
    @staticmethod
    def empty_cache(): pass

fake_torch = types.SimpleNamespace(
    cuda=FakeCuda(),
    bfloat16="bfloat16",
    manual_seed=lambda s: recorded_seeds.append(s),
)

line0_isolated_seeds = []
line1_isolated_seeds = []

class FakeModel:
    def create_voice_clone_prompt(self, ref_audio, ref_text):
        return ["prompt"]
    def generate_voice_clone(self, text, language, voice_clone_prompt, max_new_tokens=400):
        sr = 24000
        good = [0.2] * (sr * 2)  # 2 s valide
        bad = []                  # vide -> rejeté
        if isinstance(text, list):
            # Lot : ligne 0 et ligne 1 rejetées, ligne 2 OK
            return [bad, bad, good], sr
        # Reprise isolée (lot de 1)
        last_seed = recorded_seeds[-1]
        if text == "Ligne 0":
            line0_isolated_seeds.append(last_seed)
            # Réussit au 4e essai isolé !
            return ([good] if len(line0_isolated_seeds) == 4 else [bad]), sr
        if text == "Ligne 1":
            line1_isolated_seeds.append(last_seed)
            return [bad], sr
        return [good], sr

state = vw.VoiceWorkerState()
state.require_cuda = lambda: fake_torch
state.ensure_model = lambda repo, mp: FakeModel()
written = []
vw.atomic_write_wav = lambda p, w, sr: (Path(p).write_bytes(b"RIFF" + b"\x00" * 64), written.append(p))
vw.validate_waveform = lambda wav, sr, text, cap: None if len(wav) > 0 else "sortie audio vide"

resp = state.handle_synth({
    "model_variant": "standard",
    "references": {"spk": {"ref_audio": ref_wav, "ref_text": "ref"}},
    "lines": [
        {"index": 0, "speaker": "spk", "text": "Ligne 0", "language": "fr", "seed": 50, "output_path": str(out_dir / "0.wav")},
        {"index": 1, "speaker": "spk", "text": "Ligne 1", "language": "fr", "seed": 60, "output_path": str(out_dir / "1.wav")},
        {"index": 2, "speaker": "spk", "text": "Ligne 2", "language": "fr", "seed": 70, "output_path": str(out_dir / "2.wav")},
    ],
    "max_batch_size": 4,
})

assert len(line0_isolated_seeds) == 4, f"Attendu 4 graines isolées pour ligne 0: {line0_isolated_seeds}"
assert len(set(line0_isolated_seeds)) == 4, f"Graines non distinctes pour ligne 0: {line0_isolated_seeds}"
assert 50 not in line0_isolated_seeds, "La graine initiale du lot ne doit pas être répétée en reprise isolée"

assert len(line1_isolated_seeds) == 4, f"Attendu 4 graines isolées pour ligne 1: {line1_isolated_seeds}"
assert len(set(line1_isolated_seeds)) == 4, f"Graines non distinctes pour ligne 1: {line1_isolated_seeds}"

ok_indices = sorted(r["index"] for r in resp["results"])
fail_indices = [f["index"] for f in resp["failed"]]
assert ok_indices == [0, 2], f"Attendu [0, 2] réussis, obtenu {ok_indices}"
assert fail_indices == [1], f"Attendu [1] échoué, obtenu {fail_indices}"
assert (out_dir / "0.wav").is_file() and (out_dir / "2.wav").is_file()
assert not (out_dir / "1.wav").exists()
"#,
        )
        .unwrap();

        let mut cmd = Command::new(&python);
        cmd.arg(&test_py)
            .arg(&worker_path)
            .arg(&ref_wav)
            .arg(&dir);
        configure_no_window(&mut cmd);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "Test Python 4 graines échoué :\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_models_called_for_needed_models_with_progress_and_cancellable() {
        let dir = temp_test_dir("prepare_models");
        let participants = sample_participants();
        let script = sample_script();
        let cancel = AtomicBool::new(false);

        let opts = EpisodeSynthOptions {
            quality: VoiceQuality::High,
            language: "fr".into(),
            cache_dir: dir.clone(),
            base_seed: 10,
            line_seed_overrides: HashMap::new(),
            voice_design_model_path: None,
            base_model_path: None,
        };

        // 1. Premier lancement : prépare VoiceDesign + 1.7B-Base avec étape de progression claire
        let mut engine1 = FakeEngine::healthy_8gb();
        let mut steps = Vec::new();
        synthesize_episode(&mut engine1, &script, &participants, &opts, &cancel, &mut |p| {
            steps.push(p.step);
        })
        .unwrap();

        assert_eq!(engine1.prepared_models_calls.len(), 1);
        assert_eq!(
            engine1.prepared_models_calls[0],
            vec![
                MODEL_VOICE_DESIGN_ID.to_string(),
                MODEL_BASE_HIGH_ID.to_string()
            ]
        );
        assert!(
            steps.first().map(|s| s.contains("modèles")).unwrap_or(false),
            "Première étape attendue sur la préparation des modèles, reçu : {steps:?}"
        );

        // 2. Nouvelle réplique avec voix déjà en cache : prépare uniquement 1.7B-Base (pas VoiceDesign)
        let mut script2 = script.clone();
        script2.chapters[0].cues.push(Cue::Line {
            speaker: "host".into(),
            text: "Encore une phrase.".into(),
            tone: String::new(),
            pan: 0.0,
        });
        let mut engine2 = FakeEngine::healthy_8gb();
        synthesize_episode(&mut engine2, &script2, &participants, &opts, &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(
            engine2.prepared_models_calls,
            vec![vec![MODEL_BASE_HIGH_ID.to_string()]]
        );

        // 3. Annulation pendant prepare_models (via faux worker processus)
        if let Some(python) = find_system_python() {
            let fake_worker = dir.join("slow_prepare.py");
            fs::write(
                &fake_worker,
                r#"
import json, os, sys, time
proto_fd = os.dup(1)
os.dup2(2, 1)
proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
sys.stdout = sys.stderr
for raw in sys.stdin:
    req = json.loads(raw)
    if req.get("cmd") == "prepare_models":
        time.sleep(10)
    elif req.get("cmd") == "shutdown":
        proto_out.write(json.dumps({"id": req["id"], "ok": True, "data": {"bye": True}}) + "\n")
        proto_out.flush()
        break
"#,
            )
            .unwrap();
            let mut proc_engine = ProcessVoiceEngine::spawn_custom_script(
                &python,
                &fake_worker,
                WorkerTimeouts::default(),
            )
            .unwrap();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_clone = Arc::clone(&cancel_flag);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(120));
                cancel_clone.store(true, Ordering::Relaxed);
            });
            let err = proc_engine
                .prepare_models(
                    &PrepareModelsRequest {
                        models: vec![MODEL_VOICE_DESIGN_ID.to_string()],
                    },
                    &cancel_flag,
                )
                .unwrap_err();
            assert_eq!(err, VoiceError::Cancelled);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_participants_with_same_description_get_distinct_voices_and_seeds() {
        let dir = temp_test_dir("distinct_voices");
        let same_desc = "Voix posée, claire et chaleureuse";
        let participants = vec![
            Participant {
                id: "alice".into(),
                name: "Alice".into(),
                role: "Animatrice".into(),
                personality: "Claire".into(),
                voice_description: same_desc.into(),
            },
            Participant {
                id: "bob".into(),
                name: "Bob".into(),
                role: "Invité".into(),
                personality: "Calme".into(),
                voice_description: same_desc.into(),
            },
        ];

        let key_a = voice_ref_cache_key("alice", same_desc, "fr");
        let key_b = voice_ref_cache_key("bob", same_desc, "fr");
        assert_ne!(key_a, key_b);

        let script = EpisodeScript {
            version: SCRIPT_VERSION,
            title: "Même description".into(),
            summary: String::new(),
            chapters: vec![Chapter {
                title: "C1".into(),
                cues: vec![
                    Cue::Line {
                        speaker: "alice".into(),
                        text: "Bonjour.".into(),
                        tone: String::new(),
                        pan: -0.2,
                    },
                    Cue::Line {
                        speaker: "bob".into(),
                        text: "Salut.".into(),
                        tone: String::new(),
                        pan: 0.2,
                    },
                ],
            }],
        };

        let opts = EpisodeSynthOptions {
            quality: VoiceQuality::Standard,
            language: "fr".into(),
            cache_dir: dir.clone(),
            base_seed: 1,
            line_seed_overrides: HashMap::new(),
            voice_design_model_path: None,
            base_model_path: None,
        };
        let cancel = AtomicBool::new(false);
        let mut engine = FakeEngine::healthy_8gb();
        let res = synthesize_episode(&mut engine, &script, &participants, &opts, &cancel, &mut |_| {})
            .unwrap();

        assert_eq!(engine.design_calls, 2);
        assert_eq!(engine.design_seeds.len(), 2);
        assert_ne!(
            engine.design_seeds[0], engine.design_seeds[1],
            "Deux participants avec la même description doivent recevoir des graines différentes"
        );
        assert_ne!(res.voice_ref_paths["alice"], res.voice_ref_paths["bob"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn python_312_pinned_and_install_estimate_and_default_timeouts() {
        assert_eq!(PINNED_PYTHON_VERSION, "3.12");

        let est = install_size_estimate();
        assert_eq!(est.initial_install_total_gb_tenths, 130);
        assert!(est.summary_fr.contains("3.12"));
        assert!(est.summary_fr.contains("13 Go"));
        assert!(uv_missing_instructions().contains("3.12"));

        let timeouts = WorkerTimeouts::default();
        assert_eq!(timeouts.info, Duration::from_secs(120));
        assert!(timeouts.prepare_models >= Duration::from_secs(3600));
    }

    #[test]
    fn worker_reads_utf8_stdin_without_pythonutf8_env() {
        let Some(python) = find_system_python() else {
            return;
        };
        let dir = temp_test_dir("utf8_stdin");
        let script_path = materialize_worker_script(&dir).unwrap();

        // Lance voice_worker.py SANS PYTHONUTF8 ni PYTHONIOENCODING pour vérifier sys.stdin.reconfigure
        let mut cmd = Command::new(&python);
        cmd.arg("-u")
            .arg(&script_path)
            .env_remove("PYTHONUTF8")
            .env_remove("PYTHONIOENCODING")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_no_window(&mut cmd);

        let mut child = cmd.spawn().unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            let accented = serde_json::json!({
                "id": 1,
                "cmd": "épreuve_accentuée_cœur_œil"
            });
            writeln!(stdin, "{accented}").unwrap();
            writeln!(stdin, r#"{{"id": 2, "cmd": "shutdown"}}"#).unwrap();
            stdin.flush().unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2, "stdout inattendu : {stdout}");
        let resp1: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(resp1["code"], "unknown_cmd");
        let err_msg = resp1["error"].as_str().unwrap();
        assert!(
            err_msg.contains("épreuve_accentuée_cœur_œil"),
            "Texte UTF-8 altéré sur stdin : {err_msg}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "Nécessite un GPU NVIDIA CUDA et un environnement Qwen3-TTS prêt (PODVAULT_VOICE_PYTHON ou installation locale)"]
    fn gpu_real_worker_info_and_synth() {
        let root = default_voice_root();
        let python = match check_install_state(&root) {
            InstallState::Ready { python_path, .. } => python_path,
            other => panic!("Environnement vocal non prêt : {other:?}"),
        };
        let cancel = AtomicBool::new(false);
        let mut engine =
            ProcessVoiceEngine::spawn(&python, &root, WorkerTimeouts::default()).unwrap();
        let info = engine.info(&cancel).unwrap();
        assert!(info.cuda_available, "CUDA requis pour ce test GPU");
        engine.shutdown().unwrap();
    }

    /// Installation réelle dans `PODVAULT_TEST_OUT` (environ 7 Go, plus les modèles s'ils manquent).
    #[test]
    #[ignore = "Installation réelle : réseau, plusieurs gigaoctets et carte NVIDIA"]
    fn real_install_in_test_folder() {
        let root = PathBuf::from(std::env::var_os("PODVAULT_TEST_OUT").unwrap()).join("moteur");
        let started = Instant::now();
        let mut last = String::new();
        install_voice_engine(&root, &AtomicBool::new(false), &mut |p| {
            let line = format!("{p:?}");
            if line != last {
                println!("{:>4}s {line}", started.elapsed().as_secs());
                last = line;
            }
        })
        .unwrap();
        let state = check_install_state_with_env(&root, None);
        assert!(matches!(state, InstallState::Ready { .. }), "{state:?}");
    }

    #[test]
    fn stderr_keeps_being_read_after_non_utf8_bytes() {
        let tail = Mutex::new(VecDeque::new());
        drain_stderr(&b"ou un programme ex\x82cutable\r\nsuite\n"[..], &tail);
        let lines = tail.into_inner().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], "suite");
    }
}
