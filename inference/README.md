# Local brain (optional): Strata

Duet's `local` brain is an OpenAI-compatible endpoint with tool calling and vision on
`127.0.0.1:8084`. It is served by [Strata](https://github.com/Niko1221/Strata) through
`strata_engine.py`, which sets Strata up for the machine it runs on:

- **Installs Strata** on first start if it is missing (no root: `~/.local/share/strata`, `~/.local/bin/strata`).
  Strata fetches the right engine for your card (NVIDIA CUDA, AMD ROCm, Intel) by itself.
- **Probes the hardware**: graphics cards and their memory (discrete vs integrated), RAM, CPU cores.
- **Picks per-model settings** from it: context size, KV-cache format (smaller on cards under 16 GB),
  picture reader on the card (24 GB+) or the CPU, draft layer off on small or shared-memory machines,
  Inkling `--turbo` when the model is larger than the card, the card make when there are several.
- **Tunes once per machine**: the first start of each model runs Strata's tuner (`--tune quick`) and Strata
  keeps the result. When the hardware changes (new card, more RAM) the next start measures again.
- **Loads on demand**: a request for a model starts it (stopping the other one), and Strata stops after
  5 idle minutes so the GPU is free again.

## Setup

1. Put the GGUF files in `~/.local/share/llama-hermes/models` (or set `DUET_MODEL_DIR`):
   - Inkling-2-Mini-Uncensored: `Inkling-2-Mini-Uncensored-AD-IQ3_S.gguf` and `mmproj-Inkling-2-Mini-Uncensored-F16.gguf`
   - Qwen4-35B-A3B (optional): both `UD-IQ3_XXS` shards from
     [unsloth/Qwen4-35B-A3B-GGUF](https://huggingface.co/unsloth/Qwen4-35B-A3B-GGUF) and `mmproj-F16.gguf`
     saved as `mmproj-Qwen4-35B-A3B-F16.gguf`.
2. `./install.sh --brains local,freebuff` installs Strata and the `inkling-dots-strata` service. By hand:
   `python3 inference/strata_engine.py serve`.
3. In `duet.env`: `DUET_BRAINS=local,...`, and to offer both models, `DUET_MODEL=Inkling-2-Mini-Uncensored,Qwen4-35B-A3B`.

Useful commands:

    python3 inference/strata_engine.py plan    # what was detected and how each model would start (changes nothing)
    python3 inference/strata_engine.py tune    # tune every model now instead of on its first request

Settings (in `duet.env`): `STRATA_TUNE=quick|thorough|skip`, `STRATA_CONTEXT=128k`, `STRATA_PARALLEL`,
`STRATA_TURBO=auto|on|off`, `STRATA_IDLE` (seconds, 0 = keep loaded), `STRATA_EXTRA_ARGS` (any other
`strata launch` flags). Other models: add them to `~/.config/inkling-dots/strata-models.json` in the same
shape as `DEFAULT_MODELS` in `strata_engine.py`.

Notes:
- Each model gets its own folder of symlinks under `~/.local/share/strata/own`, because Strata takes any
  `mmproj` beside the weights.
- Dots sends `enable_thinking=false`; Qwen4 starts with `--effort off` to match.
- On AMD, your user needs the `render` group for ROCm. On a gaming PC add `strata*` to any GPU
  scheduler's ignore list.
- Inside WSL a GPU needs the WSL GPU driver; without one, use the Freebuff brain.

Measured on LaMakina (RX 6700 XT 12 GB, Strata 0.2.28): Qwen4-35B-A3B 803 tok/s prompt and 52 tok/s
decode, against 442 / 27 on llama.cpp Vulkan. Inkling-2-Mini untuned measured 163 / 19 against
llama.cpp's 394 / 34; tuning and `--turbo` (it does not fit on a 12 GB card) are meant to close that gap.
