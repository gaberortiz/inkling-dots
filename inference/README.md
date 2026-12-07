# Local brain (optional)

Duet's `local` brain is any OpenAI-compatible endpoint that does tool calling and vision. The
reference setup is Inkling-2-Mini-Uncensored (IQ3_S, 12.4 GB, plus its 610 MB `mmproj`) on
llama.cpp built with `GGML_VULKAN=ON` (or CUDA/ROCm), about 23 tok/s on a 12 GB Radeon.

1. Build llama.cpp from master (it has the Inkling parser and looped-MoE support).
2. Put the two GGUF files where `preset.ini` points, or edit the paths.
3. `llama-server --models-preset preset.ini --models-max 1 --host 127.0.0.1 --port 8084 --jinja`
4. In `~/.config/inkling-dots/duet.env`: `DUET_BRAINS=local,freebuff` and restart `inkling-dots`.

Inside WSL, a GPU build needs the WSL GPU driver; without one, use the Freebuff brain.

**Qwen4-35B-A3B** (35B MoE, 3B active, vision) is the second local option in `preset.ini`. It needs a
llama.cpp build with `qwen4_moe` support (ggml-org/llama.cpp#33626). From
[unsloth/Qwen4-35B-A3B-GGUF](https://huggingface.co/unsloth/Qwen4-35B-A3B-GGUF) take both
`UD-IQ3_XXS` shards (28.7 GB) and `mmproj-F16.gguf` (saved as `mmproj-Qwen4-35B-A3B-F16.gguf`). To offer
both models in the Brain menu, list them: `DUET_MODEL=Inkling-2-Mini-Uncensored,Qwen4-35B-A3B`.
Keep its preset's thinking off (`reasoning = off`, `reasoning-effort = off`): Dots sends
`enable_thinking=false`, and Qwen4's template rejects any request where the two settings disagree.

Lessons learned on LaMakina:
- A global `--reasoning off` made Inkling loop on an empty thinking block whenever tools were present;
  the per-model `reasoning = auto` above fixes it.
- Bigger batches (1024/512) took prompt evaluation from 51 to 81 tok/s.

**Strata for Qwen4 (LaMakina, Dec 2026).** On the RX 6700 XT, Strata 0.2.28 (ROCm) runs the same Qwen4 (now at 256K context; a 242K-token prompt found its needle at 837 tok/s)
UD-IQ3_XXS file at 803 tok/s prompt and 52 tok/s decode, against 442 and 27 on llama.cpp Vulkan.
Inkling-2-Mini is slower on Strata (163 / 19 against 394 / 34), so it stays on llama.cpp.
`deploy/lamakina/strata_router.py` keeps one endpoint on :8084: requests for `Qwen4-35B-A3B` start
Strata on :8090 (llama.cpp unloads first), everything else goes to llama.cpp on :8086, and Strata
stops after 5 idle minutes. Give each model its own folder of symlinks so Strata picks the right
`mmproj`, and add `strata*` to the GPU scheduler's GPU_IGNORE so it is not taken for a game.
