"""One local model per companion, with WAV input and JSON results over pipes."""
import base64
import io
import json
import os
import sys
from pathlib import Path

os.environ["HF_HUB_OFFLINE"] = "1"
bins = [str(p) for p in (Path(sys.prefix) / "Lib/site-packages/nvidia").glob("*/bin")]
if bins:
    os.environ["PATH"] = os.pathsep.join([*bins, os.environ["PATH"]])

import ctranslate2
import numpy as np
from faster_whisper import WhisperModel


def load_model(device):
    directory = Path(__file__).resolve().parent
    model = (directory / "model.txt").read_text(encoding="utf-8-sig").strip()
    if not Path(model, "model.bin").is_file():
        raise FileNotFoundError("Missing local Whisper model")
    engine = WhisperModel(
        model, device=device, compute_type="float16" if device == "cuda" else "int8",
        cpu_threads=4, local_files_only=True,
    )
    if device == "cuda":
        # Initialize CUDA kernels while the user picks a window.
        parts, _ = engine.transcribe(np.zeros(16000, dtype=np.float32), beam_size=1, max_new_tokens=2)
        list(parts)
    return engine


def preferred_model():
    if os.getenv("ZEST_VOICE_DEVICE") != "cpu":
        try:
            if ctranslate2.get_cuda_device_count():
                return load_model("cuda")
        except Exception:
            pass
    return load_model("cpu")


def transcribe(model, audio):
    if not audio.startswith(b"RIFF") or len(audio) > 960044:
        raise ValueError("Expected up to 30 seconds of mono 16 kHz WAV")
    parts, _ = model.transcribe(io.BytesIO(audio), beam_size=1, condition_on_previous_text=False)
    return "".join(part.text for part in parts).strip()


if __name__ == "__main__":
    engine = preferred_model()
    for line in sys.stdin.buffer:
        try:
            audio = base64.b64decode(line.strip(), validate=True)
            try:
                output = {"text": transcribe(engine, audio)}
            except RuntimeError:
                if engine.model.device != "cuda":
                    raise
                del engine
                engine = load_model("cpu")
                output = {"text": transcribe(engine, audio)}
        except Exception:
            output = {"error": "Local Whisper could not decode the recording."}
        print(json.dumps(output), flush=True)
