#!/usr/bin/env python3
"""
PodVault Studio — Worker persistant de synthèse vocale (Qwen3-TTS) et encodage MP3.

Protocole JSON ligne par ligne sur stdin / stdout.
Toutes les sorties tierces (bibliothèques, barres de progression, logs C/Python)
sont redirigées vers stderr afin de ne jamais corrompre le canal protocole.
"""

from __future__ import annotations

import gc
import json
import math
import os
import sys
import tempfile
import time
import traceback
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

# ---------------------------------------------------------------------------
# Redirection stricte : le fd 1 d'origine est réservé au protocole JSON.
# Tout ce qui écrit sur sys.stdout ou sur le fd 1 (print, tqdm, CUDA, libsndfile)
# part désormais sur stderr.
# Force aussi stdin/stderr en UTF-8 même sans PYTHONUTF8 / PYTHONIOENCODING.
# ---------------------------------------------------------------------------
if hasattr(sys.stdin, "reconfigure"):
    try:
        sys.stdin.reconfigure(encoding="utf-8", errors="strict")
    except Exception:
        pass
if hasattr(sys.stderr, "reconfigure"):
    try:
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass

_PROTO_FD = os.dup(1)
os.dup2(2, 1)
_PROTO_OUT = os.fdopen(_PROTO_FD, "w", encoding="utf-8", buffering=1)
sys.stdout = sys.stderr

# Réduire le bruit de HuggingFace / Transformers dans stderr
os.environ.setdefault("HF_HUB_DISABLE_PROGRESS_BARS", "1")
os.environ.setdefault("TOKENIZERS_PARALLELISM", "false")

WORKER_PROTOCOL_VERSION = 1

MODEL_VOICE_DESIGN = "Qwen/Qwen3-TTS-12Hz-1.7B-VoiceDesign"
MODEL_BASE_STANDARD = "Qwen/Qwen3-TTS-12Hz-0.6B-Base"
MODEL_BASE_HIGH = "Qwen/Qwen3-TTS-12Hz-1.7B-Base"

MODEL_ALIASES = {
    "voice_design": MODEL_VOICE_DESIGN,
    "standard": MODEL_BASE_STANDARD,
    "draft": MODEL_BASE_STANDARD,
    "high": MODEL_BASE_HIGH,
}

MAX_BATCH_SIZE = 4
MAX_DESIGN_ATTEMPTS = 2
MAX_ISOLATED_RETRIES = 4
RETRY_SEED_STRIDE = 1009
QWEN_HZ = 12.0
MP3_BLOCK_FRAMES = 65536

LANGUAGE_MAP = {
    "fr": "French",
    "french": "French",
    "français": "French",
    "francais": "French",
    "en": "English",
    "english": "English",
    "anglais": "English",
    "de": "German",
    "german": "German",
    "allemand": "German",
    "es": "Spanish",
    "spanish": "Spanish",
    "espagnol": "Spanish",
    "it": "Italian",
    "italian": "Italian",
    "italien": "Italian",
    "pt": "Portuguese",
    "portuguese": "Portuguese",
    "portugais": "Portuguese",
    "ja": "Japanese",
    "japanese": "Japanese",
    "japonais": "Japanese",
    "ko": "Korean",
    "korean": "Korean",
    "coréen": "Korean",
    "zh": "Chinese",
    "chinese": "Chinese",
    "chinois": "Chinese",
    "ru": "Russian",
    "russian": "Russian",
    "russe": "Russian",
}


def log(msg: str) -> None:
    sys.stderr.write(f"[voice_worker] {msg}\n")
    sys.stderr.flush()


def send_json(payload: Dict[str, Any]) -> None:
    line = json.dumps(payload, ensure_ascii=False)
    _PROTO_OUT.write(line + "\n")
    _PROTO_OUT.flush()


def normalize_language(lang: str) -> str:
    cleaned = (lang or "fr").strip().lower()
    if cleaned in LANGUAGE_MAP:
        return LANGUAGE_MAP[cleaned]
    if "-" in cleaned:
        prefix = cleaned.split("-", 1)[0]
        if prefix in LANGUAGE_MAP:
            return LANGUAGE_MAP[prefix]
    if "_" in cleaned:
        prefix = cleaned.split("_", 1)[0]
        if prefix in LANGUAGE_MAP:
            return LANGUAGE_MAP[prefix]
    return lang.strip() or "French"


def is_offline_env() -> bool:
    return os.environ.get("HF_HUB_OFFLINE", "").strip().lower() in ("1", "true", "yes")


def resolve_local_hf_snapshot(repo_id: str) -> Optional[str]:
    """
    HF_HUB_OFFLINE=1 fait échouer le chargement par identifiant (appel model_info).
    On résout donc le chemin local dans le cache HuggingFace si présent.
    """
    try:
        from huggingface_hub import snapshot_download  # type: ignore

        local_dir = snapshot_download(repo_id=repo_id, local_files_only=True)
        if local_dir and os.path.isdir(local_dir):
            return local_dir
    except Exception:
        pass

    # Recherche directe dans le dossier de cache HF standard
    hf_home = os.environ.get("HF_HOME") or os.path.join(
        os.path.expanduser("~"), ".cache", "huggingface"
    )
    hub_dir = os.environ.get("HUGGINGFACE_HUB_CACHE") or os.path.join(hf_home, "hub")
    folder_name = "models--" + repo_id.replace("/", "--")
    snapshots_root = Path(hub_dir) / folder_name / "snapshots"
    if snapshots_root.is_dir():
        candidates = sorted(
            [p for p in snapshots_root.iterdir() if p.is_dir()],
            key=lambda p: p.stat().st_mtime,
            reverse=True,
        )
        if candidates:
            return str(candidates[0])
    return None


def resolve_model_source(repo_id: str, explicit_model_path: Optional[str]) -> str:
    if explicit_model_path:
        p = Path(explicit_model_path)
        if not p.exists():
            raise WorkerError(
                "model_not_found",
                f"Chemin local du modèle introuvable : {explicit_model_path}",
            )
        return str(p)

    if is_offline_env():
        local_dir = resolve_local_hf_snapshot(repo_id)
        if local_dir:
            log(f"Mode hors-ligne détecté : chargement local depuis {local_dir}")
            return local_dir
        raise WorkerError(
            "offline_model_missing",
            f"Mode hors-ligne actif (HF_HUB_OFFLINE=1), mais le modèle « {repo_id} » "
            "n'est pas présent dans le cache local. Désactivez le mode hors-ligne ou "
            "fournissez un chemin local.",
        )

    return repo_id


class WorkerError(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def is_cuda_oom(exc: BaseException) -> bool:
    name = type(exc).__name__.lower()
    msg = str(exc).lower()
    return (
        "outofmemoryerror" in name
        or "cuda out of memory" in msg
        or "cublas_status_alloc_failed" in msg
        or "out of memory" in msg
    )


def compute_max_new_tokens(text: str) -> int:
    """
    Plafonne max_new_tokens selon la longueur du texte (codec 12 Hz).
    Empêche les boucles infinies tout en laissant de la marge pour un débit posé.
    """
    stripped = text.strip()
    words = max(1, len(stripped.split()))
    chars = max(1, len(stripped))
    est_seconds = max(words / 1.35, chars / 7.5) + 4.5
    tokens = int(math.ceil(est_seconds * QWEN_HZ))
    return max(96, min(tokens, 640))


def validate_waveform(
    wav: Any,
    sample_rate: int,
    text: str,
    max_new_tokens: int,
) -> Optional[str]:
    """
    Vérifie que l'audio généré n'est ni vide, ni saturé en NaN, ni bloqué au plafond
    de longueur, ni de durée aberrante par rapport au texte.
    Retourne None si valide, sinon une raison courte en français.
    """
    import numpy as np

    arr = np.asarray(wav, dtype=np.float32).reshape(-1)
    if arr.size == 0:
        return "sortie audio vide"
    if not np.all(np.isfinite(arr)):
        return "valeurs audio non finies (NaN/Inf)"

    duration_s = float(arr.size) / float(max(1, sample_rate))
    if duration_s < 0.20:
        return f"durée trop courte ({duration_s:.2f} s)"

    peak = float(np.max(np.abs(arr)))
    if peak < 1e-4:
        return "audio quasi silencieux"

    cap_seconds = float(max_new_tokens) / QWEN_HZ
    if duration_s >= cap_seconds * 0.96:
        return (
            f"plafond de longueur atteint ({duration_s:.1f} s / {cap_seconds:.1f} s)"
        )

    words = max(1, len(text.strip().split()))
    if words >= 6:
        min_expected = max(0.45, words * 0.13)
        if duration_s < min_expected:
            return (
                f"durée anormalement courte pour {words} mots "
                f"({duration_s:.2f} s < {min_expected:.2f} s)"
            )

    max_expected = max(5.0, words * 1.15 + 3.5)
    if duration_s > max_expected:
        return (
            f"durée anormalement longue pour {words} mots "
            f"({duration_s:.2f} s > {max_expected:.2f} s)"
        )

    return None


def atomic_write_wav(output_path: str, wav: Any, sample_rate: int) -> None:
    import numpy as np
    import soundfile as sf

    target = Path(output_path)
    target.parent.mkdir(parents=True, exist_ok=True)
    arr = np.asarray(wav, dtype=np.float32)

    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{target.stem}.",
        suffix=".tmp.wav",
        dir=str(target.parent),
    )
    os.close(fd)
    try:
        sf.write(tmp_name, arr, int(sample_rate), format="WAV", subtype="PCM_16")
        os.replace(tmp_name, str(target))
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def encode_mp3_streaming(
    input_wav: str,
    output_mp3: str,
    bitrate_kbps: int = 160,
) -> Dict[str, Any]:
    import soundfile as sf

    src = Path(input_wav)
    if not src.is_file():
        raise WorkerError("input_not_found", f"Fichier WAV introuvable : {input_wav}")

    dst = Path(output_mp3)
    dst.parent.mkdir(parents=True, exist_ok=True)

    # libsndfile (MPEG-1 Layer III CBR) interpole linéairement compression_level dans [0.0, 1.0]
    # entre 320 kb/s (0.0) et 32 kb/s (1.0) : 160 kb/s correspond à (320 - 160) / 288 ~= 0.5556.
    target_kbps = max(64, min(320, int(bitrate_kbps or 160)))
    compression_level = round(max(0.0, min(1.0, (320.0 - float(target_kbps)) / 288.0)), 4)

    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{dst.stem}.",
        suffix=".tmp.mp3",
        dir=str(dst.parent),
    )
    os.close(fd)

    total_frames = 0
    samplerate = 44100
    channels = 2

    try:
        with sf.SoundFile(str(src), mode="r") as fin:
            samplerate = int(fin.samplerate)
            channels = int(fin.channels)

            open_kwargs: Dict[str, Any] = {
                "mode": "w",
                "samplerate": samplerate,
                "channels": channels,
                "format": "MP3",
                "subtype": "MPEG_LAYER_III",
            }
            try:
                fout = sf.SoundFile(
                    tmp_name,
                    bitrate_mode="CONSTANT",
                    compression_level=compression_level,
                    **open_kwargs,
                )
            except TypeError:
                fout = sf.SoundFile(tmp_name, **open_kwargs)

            with fout:
                for block in fin.blocks(
                    blocksize=MP3_BLOCK_FRAMES,
                    dtype="float32",
                    always_2d=True,
                ):
                    fout.write(block)
                    total_frames += int(block.shape[0])

        os.replace(tmp_name, str(dst))
    except Exception as exc:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        if isinstance(exc, WorkerError):
            raise
        raise WorkerError("encode_mp3_failed", f"Échec de l'encodage MP3 : {exc}") from exc

    size_bytes = dst.stat().st_size if dst.exists() else 0
    duration_s = float(total_frames) / float(max(1, samplerate))
    return {
        "path": str(dst),
        "duration_s": round(duration_s, 3),
        "sample_rate": samplerate,
        "channels": channels,
        "size_bytes": size_bytes,
        "target_bitrate_kbps": target_kbps,
    }


class VoiceWorkerState:
    """Maintient au plus UN modèle Qwen3-TTS chargé en mémoire GPU."""

    def __init__(self) -> None:
        self.loaded_key: Optional[str] = None
        self.model: Any = None
        self.prompt_cache: Dict[Tuple[str, str], Any] = {}

    def unload_model(self) -> None:
        if self.model is not None or self.prompt_cache:
            log(f"Déchargement du modèle actif : {self.loaded_key}")
            self.prompt_cache.clear()
            self.model = None
            self.loaded_key = None
            gc.collect()
            try:
                import torch

                if torch.cuda.is_available():
                    torch.cuda.empty_cache()
            except Exception:
                pass

    def require_cuda(self) -> Any:
        try:
            import torch
        except ImportError as exc:
            raise WorkerError(
                "missing_dependency",
                f"PyTorch n'est pas installé dans cet environnement Python : {exc}",
            ) from exc

        if not torch.cuda.is_available():
            raise WorkerError(
                "no_cuda",
                "Aucun GPU NVIDIA compatible CUDA détecté. "
                "Qwen3-TTS est inutilisable sur processeur seul (aucun repli CPU).",
            )
        return torch

    def ensure_model(self, repo_id: str, explicit_model_path: Optional[str]) -> Any:
        torch = self.require_cuda()
        source = resolve_model_source(repo_id, explicit_model_path)
        cache_key = f"{repo_id}|{source}"
        if self.loaded_key == cache_key and self.model is not None:
            return self.model

        # Un seul modèle chargé à la fois
        self.unload_model()

        try:
            from qwen_tts import Qwen3TTSModel
        except ImportError as exc:
            raise WorkerError(
                "missing_dependency",
                f"Le paquet qwen-tts n'est pas installé : {exc}",
            ) from exc

        log(f"Chargement du modèle {source} (bfloat16, sdpa)...")
        t0 = time.time()
        try:
            model = Qwen3TTSModel.from_pretrained(
                source,
                device_map="cuda:0",
                dtype=torch.bfloat16,
                attn_implementation="sdpa",
            )
        except Exception as exc:
            self.unload_model()
            if is_cuda_oom(exc):
                raise WorkerError(
                    "cuda_oom",
                    "Mémoire vidéo (VRAM) insuffisante pour charger le modèle Qwen3-TTS. "
                    "Fermez les applications qui utilisent la carte graphique et réessayez.",
                ) from exc
            raise WorkerError(
                "model_load_failed",
                f"Impossible de charger le modèle « {source} » : {exc}",
            ) from exc

        self.model = model
        self.loaded_key = cache_key
        log(f"Modèle chargé en {time.time() - t0:.1f} s")
        return model

    def handle_info(self) -> Dict[str, Any]:
        info: Dict[str, Any] = {
            "protocol_version": WORKER_PROTOCOL_VERSION,
            "python_version": sys.version.split()[0],
            "torch_version": None,
            "cuda_version": None,
            "qwen_tts_version": None,
            "soundfile_version": None,
            "cuda_available": False,
            "device_name": None,
            "vram_total_bytes": 0,
            "vram_free_bytes": 0,
            "loaded_model": self.loaded_key,
        }

        try:
            import torch

            info["torch_version"] = getattr(torch, "__version__", None)
            info["cuda_version"] = getattr(torch.version, "cuda", None)
            if torch.cuda.is_available():
                info["cuda_available"] = True
                info["device_name"] = torch.cuda.get_device_name(0)
                free_b, total_b = torch.cuda.mem_get_info(0)
                info["vram_free_bytes"] = int(free_b)
                info["vram_total_bytes"] = int(total_b)
        except Exception as exc:
            log(f"Info torch indisponible : {exc}")

        try:
            import importlib.metadata as importlib_metadata

            info["qwen_tts_version"] = importlib_metadata.version("qwen-tts")
        except Exception:
            pass

        try:
            import soundfile as sf

            info["soundfile_version"] = getattr(sf, "__version__", None)
        except Exception:
            pass

        return info

    def handle_prepare_models(self, req: Dict[str, Any]) -> Dict[str, Any]:
        """
        Télécharge (ou vérifie dans le cache local) les modèles demandés via
        huggingface_hub.snapshot_download, sans nécessiter CUDA et avec reprise native.
        """
        raw_models = req.get("models")
        if not isinstance(raw_models, list):
            raise WorkerError(
                "invalid_request",
                "Le champ « models » doit être une liste d'identifiants de modèles.",
            )

        resolved_repos: List[str] = []
        seen = set()
        for entry in raw_models:
            raw_s = str(entry or "").strip()
            if not raw_s:
                continue
            repo_id = MODEL_ALIASES.get(raw_s.lower(), raw_s)
            if repo_id not in seen:
                seen.add(repo_id)
                resolved_repos.append(repo_id)

        prepared: List[Dict[str, str]] = []
        for repo_id in resolved_repos:
            if is_offline_env():
                local_dir = resolve_local_hf_snapshot(repo_id)
                if not local_dir:
                    raise WorkerError(
                        "offline_model_missing",
                        f"Mode hors-ligne actif (HF_HUB_OFFLINE=1), mais le modèle « {repo_id} » "
                        "n'est pas présent dans le cache local.",
                    )
                prepared.append({"repo_id": repo_id, "local_path": local_dir})
                continue

            try:
                from huggingface_hub import snapshot_download  # type: ignore
            except ImportError as exc:
                raise WorkerError(
                    "missing_dependency",
                    f"Le paquet huggingface_hub n'est pas installé : {exc}",
                ) from exc

            log(f"Préparation du modèle {repo_id}...")
            t0 = time.time()
            try:
                local_dir = snapshot_download(repo_id=repo_id)
            except Exception as exc:
                raise WorkerError(
                    "prepare_models_failed",
                    f"Impossible de télécharger le modèle « {repo_id} » : {exc}",
                ) from exc
            log(f"Modèle {repo_id} prêt en {time.time() - t0:.1f} s ({local_dir})")
            prepared.append({"repo_id": repo_id, "local_path": str(local_dir)})

        return {"prepared": prepared}

    def handle_design_voice(self, req: Dict[str, Any]) -> Dict[str, Any]:
        torch = self.require_cuda()
        description = str(req.get("description") or "").strip()
        text = str(req.get("text") or "").strip()
        language = normalize_language(str(req.get("language") or "fr"))
        seed = int(req.get("seed", 11))
        output_path = str(req.get("output_path") or "").strip()
        model_path = req.get("model_path")

        if not description:
            raise WorkerError("invalid_request", "La description de voix est vide.")
        if not text:
            raise WorkerError("invalid_request", "Le texte de référence est vide.")
        if not output_path:
            raise WorkerError("invalid_request", "Le chemin de sortie est vide.")

        model = self.ensure_model(MODEL_VOICE_DESIGN, model_path)
        max_tokens = compute_max_new_tokens(text)

        last_reason = "échec inconnu"
        for attempt in range(MAX_DESIGN_ATTEMPTS):
            attempt_seed = seed + attempt * RETRY_SEED_STRIDE
            torch.manual_seed(attempt_seed)
            torch.cuda.manual_seed_all(attempt_seed)
            try:
                wavs, sr = model.generate_voice_design(
                    text=text,
                    language=language,
                    instruct=description,
                    max_new_tokens=max_tokens,
                )
            except TypeError:
                # Compatibilité si generate_voice_design n'accepte pas max_new_tokens
                wavs, sr = model.generate_voice_design(
                    text=text,
                    language=language,
                    instruct=description,
                )
            except Exception as exc:
                if is_cuda_oom(exc):
                    torch.cuda.empty_cache()
                    raise WorkerError(
                        "cuda_oom",
                        "Mémoire GPU insuffisante lors de la création de la voix de référence.",
                    ) from exc
                raise WorkerError(
                    "design_voice_failed",
                    f"Erreur lors de la création de voix : {exc}",
                ) from exc

            wav = wavs[0] if isinstance(wavs, (list, tuple)) else wavs
            reason = validate_waveform(wav, int(sr), text, max_tokens)
            if reason is None:
                atomic_write_wav(output_path, wav, int(sr))
                duration_s = float(len(wav)) / float(max(1, int(sr)))
                return {
                    "path": output_path,
                    "duration_s": round(duration_s, 3),
                    "sample_rate": int(sr),
                    "attempts": attempt + 1,
                }

            last_reason = reason
            log(
                f"design_voice essai {attempt + 1}/{MAX_DESIGN_ATTEMPTS} rejeté ({reason}), nouvelle tentative..."
            )

        raise WorkerError(
            "design_voice_invalid",
            f"Impossible de créer une voix de référence valide après {MAX_DESIGN_ATTEMPTS} essais ({last_reason}).",
        )

    def _get_clone_prompt(self, model: Any, ref_audio: str, ref_text: str) -> Any:
        key = (ref_audio, ref_text)
        if key not in self.prompt_cache:
            if not Path(ref_audio).is_file():
                raise WorkerError(
                    "ref_audio_missing",
                    f"Fichier de voix de référence introuvable : {ref_audio}",
                )
            self.prompt_cache[key] = model.create_voice_clone_prompt(
                ref_audio=ref_audio,
                ref_text=ref_text,
            )
        return self.prompt_cache[key]

    def _run_single_line_with_retry(
        self,
        torch: Any,
        model: Any,
        line: Dict[str, Any],
        prompt_obj: Any,
        out_path: str,
        initial_reason: Optional[str],
    ) -> Tuple[Optional[Dict[str, Any]], Optional[Dict[str, Any]]]:
        """
        Synthétise (ou répète) une réplique isolée (lot de 1) en essayant jusqu'à
        MAX_ISOLATED_RETRIES (4) graines distinctes.
        Retourne (result_dict, None) en cas de succès, ou (None, failure_dict) si tous les
        essais échouent (afin de laisser les autres répliques du lot aboutir).
        Les erreurs fatales (CUDA OOM en lot unitaire) sont propagées immédiatement.
        """
        text = str(line["text"])
        lang = normalize_language(str(line.get("language") or "fr"))
        base_seed = int(line.get("seed", 20))
        max_tokens = compute_max_new_tokens(text)

        # Si un premier essai en lot a déjà échoué avec base_seed, on démarre à +1*stride
        # pour essayer 4 nouvelles graines distinctes ; sinon on commence à base_seed.
        seed_offset_start = 1 if initial_reason is not None else 0
        prior_attempts = 1 if initial_reason is not None else 0
        last_reason = initial_reason or "échec inconnu"

        for retry_idx in range(MAX_ISOLATED_RETRIES):
            attempt_seed = base_seed + (seed_offset_start + retry_idx) * RETRY_SEED_STRIDE
            torch.manual_seed(attempt_seed)
            torch.cuda.manual_seed_all(attempt_seed)
            try:
                wavs, sr = model.generate_voice_clone(
                    text=text,
                    language=lang,
                    voice_clone_prompt=prompt_obj,
                    max_new_tokens=max_tokens,
                )
            except Exception as exc:
                if is_cuda_oom(exc):
                    gc.collect()
                    torch.cuda.empty_cache()
                    raise WorkerError(
                        "cuda_oom",
                        "Mémoire GPU insuffisante même en lot unitaire (1 réplique). "
                        "Fermez d'autres programmes utilisant la carte graphique ou choisissez la qualité Standard.",
                    ) from exc
                last_reason = f"erreur modèle : {exc}"
                log(
                    f"Réplique #{line.get('index')} essai isolé {retry_idx + 1}/{MAX_ISOLATED_RETRIES} "
                    f"(graine {attempt_seed}) en erreur ({exc})"
                )
                continue

            wav = wavs[0] if isinstance(wavs, (list, tuple)) else wavs
            reason = validate_waveform(wav, int(sr), text, max_tokens)
            if reason is None:
                atomic_write_wav(out_path, wav, int(sr))
                return (
                    {
                        "index": int(line["index"]),
                        "path": out_path,
                        "duration_s": round(float(len(wav)) / float(max(1, int(sr))), 3),
                        "sample_rate": int(sr),
                        "attempts": prior_attempts + retry_idx + 1,
                        "seed_used": attempt_seed,
                    },
                    None,
                )

            last_reason = reason
            log(
                f"Réplique #{line.get('index')} essai isolé {retry_idx + 1}/{MAX_ISOLATED_RETRIES} "
                f"(graine {attempt_seed}) rejeté ({reason})"
            )

        return (
            None,
            {
                "index": int(line["index"]),
                "reason": last_reason,
                "attempts": prior_attempts + MAX_ISOLATED_RETRIES,
            },
        )

    def handle_synth(self, req: Dict[str, Any]) -> Dict[str, Any]:
        torch = self.require_cuda()
        variant = str(req.get("model_variant") or "standard").strip().lower()
        if variant == "high":
            repo_id = MODEL_BASE_HIGH
        else:
            repo_id = MODEL_BASE_STANDARD

        model_path = req.get("model_path")
        references: Dict[str, Dict[str, str]] = req.get("references") or {}
        lines: List[Dict[str, Any]] = req.get("lines") or []
        output_dir = str(req.get("output_dir") or "").strip()
        requested_batch = int(req.get("max_batch_size") or MAX_BATCH_SIZE)
        batch_size = max(1, min(MAX_BATCH_SIZE, requested_batch))

        if not lines:
            return {"results": [], "failed": [], "final_batch_size": batch_size}

        model = self.ensure_model(repo_id, model_path)

        # Prépare les prompts de clonage pour les intervenants utilisés
        prompts: Dict[str, Any] = {}
        for line in lines:
            spk = str(line.get("speaker") or "")
            if spk not in prompts:
                ref = references.get(spk)
                if not ref:
                    raise WorkerError(
                        "missing_reference",
                        f"Aucune voix de référence fournie pour l'intervenant « {spk} ».",
                    )
                prompts[spk] = self._get_clone_prompt(
                    model,
                    str(ref.get("ref_audio") or ""),
                    str(ref.get("ref_text") or ""),
                )

        def out_path_for(line: Dict[str, Any]) -> str:
            explicit = str(line.get("output_path") or "").strip()
            if explicit:
                return explicit
            if not output_dir:
                raise WorkerError(
                    "invalid_request",
                    "Ni output_path ni output_dir fourni pour la synthèse.",
                )
            idx = int(line.get("index", 0))
            return str(Path(output_dir) / f"{idx:04d}.wav")

        results: List[Dict[str, Any]] = []
        failed: List[Dict[str, Any]] = []
        pos = 0
        total = len(lines)

        while pos < total:
            chunk = lines[pos : pos + batch_size]
            if len(chunk) == 1:
                line = chunk[0]
                res, err_item = self._run_single_line_with_retry(
                    torch=torch,
                    model=model,
                    line=line,
                    prompt_obj=prompts[str(line["speaker"])],
                    out_path=out_path_for(line),
                    initial_reason=None,
                )
                if res is not None:
                    results.append(res)
                elif err_item is not None:
                    failed.append(err_item)
                pos += 1
                continue

            # Lot de 2 à 4 répliques
            batch_max_tokens = max(compute_max_new_tokens(str(l["text"])) for l in chunk)
            batch_seed = int(chunk[0].get("seed", 20))
            torch.manual_seed(batch_seed)
            torch.cuda.manual_seed_all(batch_seed)

            try:
                wavs, sr = model.generate_voice_clone(
                    text=[str(l["text"]) for l in chunk],
                    language=[normalize_language(str(l.get("language") or "fr")) for l in chunk],
                    voice_clone_prompt=[prompts[str(l["speaker"])][0] for l in chunk],
                    max_new_tokens=batch_max_tokens,
                )
            except Exception as exc:
                if is_cuda_oom(exc):
                    gc.collect()
                    torch.cuda.empty_cache()
                    next_bs = 2 if batch_size > 2 else 1
                    log(
                        f"Manque de VRAM sur un lot de {batch_size} répliques : repli vers lot {next_bs}"
                    )
                    batch_size = next_bs
                    continue
                raise WorkerError(
                    "synth_failed",
                    f"Erreur lors de la synthèse en lot : {exc}",
                ) from exc

            for item, wav in zip(chunk, wavs):
                out_path = out_path_for(item)
                # En lot, le plafond effectif est batch_max_tokens
                reason = validate_waveform(wav, int(sr), str(item["text"]), batch_max_tokens)
                if reason is None:
                    atomic_write_wav(out_path, wav, int(sr))
                    results.append(
                        {
                            "index": int(item["index"]),
                            "path": out_path,
                            "duration_s": round(
                                float(len(wav)) / float(max(1, int(sr))), 3
                            ),
                            "sample_rate": int(sr),
                            "attempts": 1,
                        }
                    )
                else:
                    log(
                        f"Réplique #{item.get('index')} rejetée en lot ({reason}) : reprise isolée (jusqu'à {MAX_ISOLATED_RETRIES} graines)..."
                    )
                    res, err_item = self._run_single_line_with_retry(
                        torch=torch,
                        model=model,
                        line=item,
                        prompt_obj=prompts[str(item["speaker"])],
                        out_path=out_path,
                        initial_reason=reason,
                    )
                    if res is not None:
                        results.append(res)
                    elif err_item is not None:
                        failed.append(err_item)

            pos += len(chunk)

        return {"results": results, "failed": failed, "final_batch_size": batch_size}


def main() -> int:
    state = VoiceWorkerState()
    log("Worker démarré, en attente de commandes JSON sur stdin.")

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue

        req_id: Any = None
        try:
            req = json.loads(line)
            if not isinstance(req, dict):
                raise WorkerError("invalid_json", "La commande doit être un objet JSON.")
            req_id = req.get("id")
            cmd = str(req.get("cmd") or "").strip().lower()

            if cmd == "info":
                data = state.handle_info()
                send_json({"id": req_id, "ok": True, "data": data})
            elif cmd == "prepare_models":
                data = state.handle_prepare_models(req)
                send_json({"id": req_id, "ok": True, "data": data})
            elif cmd == "design_voice":
                data = state.handle_design_voice(req)
                send_json({"id": req_id, "ok": True, "data": data})
            elif cmd == "synth":
                data = state.handle_synth(req)
                send_json({"id": req_id, "ok": True, "data": data})
            elif cmd == "encode_mp3":
                data = encode_mp3_streaming(
                    input_wav=str(req.get("input_wav") or ""),
                    output_mp3=str(req.get("output_mp3") or ""),
                    bitrate_kbps=int(req.get("bitrate_kbps") or 160),
                )
                send_json({"id": req_id, "ok": True, "data": data})
            elif cmd == "shutdown":
                state.unload_model()
                send_json({"id": req_id, "ok": True, "data": {"bye": True}})
                return 0
            else:
                raise WorkerError("unknown_cmd", f"Commande inconnue : « {cmd} ».")

        except WorkerError as err:
            send_json(
                {
                    "id": req_id,
                    "ok": False,
                    "code": err.code,
                    "error": err.message,
                }
            )
        except json.JSONDecodeError as err:
            send_json(
                {
                    "id": req_id,
                    "ok": False,
                    "code": "invalid_json",
                    "error": f"JSON invalide : {err}",
                }
            )
        except Exception as exc:
            tb = traceback.format_exc()
            log(f"Exception inattendue :\n{tb}")
            send_json(
                {
                    "id": req_id,
                    "ok": False,
                    "code": "internal_error",
                    "error": f"Erreur interne du worker : {exc}",
                }
            )

    # EOF sur stdin : nettoyage propre
    state.unload_model()
    return 0


if __name__ == "__main__":
    sys.exit(main())
