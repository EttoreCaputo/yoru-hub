# Licenses

Yoru Hub (desktop app, CLI) is MIT-licensed, see [LICENSE](../LICENSE). This page lists what comes with it, or what it fetches, and under which terms. Everything in it runs on your computer or on the board; nothing is sent anywhere else.

## Shipped with the desktop app

| Component | Version | License | How |
|-----------|---------|---------|-----|
| [whisper.cpp](https://github.com/ggml-org/whisper.cpp) `whisper-server` | v1.9.4 | MIT | Built by `tools/build_sidecars.sh`, bundled next to the app; speech-to-text |
| [llama.cpp](https://github.com/ggml-org/llama.cpp) `llama-server` | b11146 | MIT | Same; the local language model, and EmbeddingGemma's embeddings |
| [Tauri](https://tauri.app) and the Rust crates in `Cargo.lock` | | MIT or Apache-2.0 (a few: BSD, ISC, Zlib, Unicode-3.0) | Linked into the app |
| [Svelte](https://svelte.dev) | | MIT | The app's interface |
| [FluidAudio](https://github.com/FluidInference/FluidAudio) | 0.17.7 | Apache-2.0 | Linked into `yoru-audio`, the meetings' and the notch's helper (`audio/`): Parakeet on the Neural Engine |
| Service marks from [Simple Icons](https://simpleicons.org) | 16.35.0 (Slack: 13.21.0) | CC0-1.0 (the brands are their owners' trademarks) | `app/src/lib/icons/services.ts`, to tell the connectors apart |

The license texts of whisper.cpp and llama.cpp are in the app's resources (`licenses/`). The two servers run as separate processes on `127.0.0.1`.

## Fetched on first use

| Component | License | When |
|-----------|---------|------|
| Python from [python-build-standalone](https://github.com/astral-sh/python-build-standalone) | PSF-2.0 | The first time the app flashes the board or installs Piper, into Yoru's data folder |
| [esptool](https://github.com/espressif/esptool) | GPL-2.0-or-later | With it, to flash the board; run as a separate process |
| [Piper](https://github.com/OHF-Voice/piper1-gpl) (`piper-tts` 1.8.0) with onnxruntime (MIT) and espeak-ng (GPL-3.0) | GPL-3.0 | Only when you press *Install Piper* in Settings, Voice (or run `yoru piper install`), into a virtualenv; run as a separate process, never linked into Yoru |

## Models, downloaded when you pick them

Each file is pinned by size and SHA-256 in `core/src/models.rs`.

| Model | Use | License |
|-------|-----|---------|
| Whisper `base`, `small`, `large-v3-turbo-q5_0` ([ggerganov/whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp)) | Speech-to-text | MIT (OpenAI's weights) |
| Qwen3.5 2B and 4B (GGUF by [Unsloth](https://huggingface.co/unsloth)) | Language model | Apache-2.0 |
| EmbeddingGemma 300M Q8_0 ([ggml-org](https://huggingface.co/ggml-org/embeddinggemma-300M-GGUF)) | Telling a goodbye from a request, after an answer | [Gemma terms of use](https://ai.google.dev/gemma/terms) |
| Smart Turn v3.2 ([pipecat-ai](https://huggingface.co/pipecat-ai/smart-turn-v3)) | Hearing when a sentence is finished | BSD-2-Clause |
| Parakeet Ultra ([FluidInference/parakeet-ultra-coreml](https://huggingface.co/FluidInference/parakeet-ultra-coreml), from [moondream/parakeet-ultra](https://huggingface.co/moondream/parakeet-ultra), a post-training of NVIDIA's parakeet-tdt-0.6b-v3) | Transcribing meetings, and the voice when chosen | CC-BY-4.0. Downloaded by FluidAudio from Hugging Face, not pinned by hash in `models.rs` |
| Nemotron 3 Diarization ([FluidInference/nemotron-3-diarization-coreml](https://huggingface.co/FluidInference/nemotron-3-diarization-coreml), from [nvidia/Nemotron-3-Diarization](https://huggingface.co/nvidia/Nemotron-3-Diarization)) | Telling the speakers of a meeting apart | [OpenMDW-1.1](https://openmdw.ai/license/1-1/). Downloaded by FluidAudio the first time a transcript tells the speakers apart |
| Piper voice `it_IT-paola-medium` | Italian voice | Dataset CC0 1.0 (paolapersico1/Voice-Dataset-Italian); fine-tuned from lessac |
| Piper voice `it_IT-riccardo-x_low` | Italian voice | Dataset M-AILABS (BSD-style) |
| Piper voice `en_GB-alba-medium` | English voice | Dataset CC BY 4.0 (Edinburgh DataShare 10283/3270); fine-tuned from lessac |
| Piper voice `en_US-ljspeech-medium` | English voice | Dataset public domain (LJ Speech) |

The app shows each model's license next to it in Settings, Voice.

## In the firmware

The app carries Yoru's firmware image. Its components and licenses are listed in [Yoru's repository](https://github.com/EttoreCaputo/Yoru).
