# Qwen4 35B-A3B on one GB10 (SGLang)

| | |
|---|---|
| Model | Qwen4-35B-A3B, 35B with 3B active per token (reads text and images) |
| Weights | [`RadixArk/Qwen4-35B-A3B-NVFP4`](https://huggingface.co/RadixArk/Qwen4-35B-A3B-NVFP4) @ `b5e5f10`, 47 GB (NVFP4 experts, FP8 n-gram table) |
| Draft model | [`RadixArk/Qwen4-35B-A3B-Dflash2`](https://huggingface.co/RadixArk/Qwen4-35B-A3B-Dflash2) @ `162f0a5`, 0.8 GB |
| Engine | SGLang's Qwen4 build, `lmsysorg/sglang` pinned by digest |
| Speed | measured on one GB10: see `tokens_per_sec` in recipes/catalog.json |
| Context | 1M tokens, one request at a time |

Qwen4 mixes linear attention with sparse attention, so its cache stays small and the whole 1M-token context fits on
one GB10. This recipe runs RadixArk's 4-bit checkpoint with their DFlash2 draft model, which drafts 8 tokens per step.

Measured on one GB10, one request at a time, thinking on, `temperature` 1.0, `top_p` 0.95, `top_k` 20:

| Engine | Decode | Reads a long prompt |
|---|---|---|
| SGLang, DFlash2 8 (this recipe) | 54.5 tok/s (90 on code) | ~2,550 tok/s (510K tokens) |
| SGLang, Qwen's MTP head (Dec 7 update), 2 to 4 tokens | 39 to 44 tok/s | |
| llama.cpp b13099, Unsloth UD-Q8_K_XL with its MTP file, 2 tokens (the T2 recipe) | 48 to 50 tok/s | ~1,480 tok/s (112K tokens) |
| llama.cpp b13099, Unsloth UD-Q8_K_XL, built-in MTP head / DFlash2 / no draft | 47.3 / 40.1 / 36.7 tok/s | |

A 510K-token prompt was read in under 3.5 minutes and its buried fact was recalled correctly; free memory never went
below 22 GB.

## What you need

- A Dell Pro Max with GB10 with DGX OS and Docker.
- The engine image, the model and its draft model:

  ```bash
  docker pull lmsysorg/sglang@sha256:a574b8c4d271459718a64f9dacd5ba373fcd4e75ee99770abeab4203557eccbd
  hf download RadixArk/Qwen4-35B-A3B-NVFP4 --revision b5e5f103d0413640b83981af5b9cb932fd0e6d53
  hf download RadixArk/Qwen4-35B-A3B-Dflash2 --revision 162f0a55c9d0649a91eaf7d4514df15f6c5c95c8
  ```

  Ambassador Local does this by itself when you press Run; these commands are for running the recipe by hand.

- 95 GB of free memory: stop any other model first.

## Start it

```bash
./run.sh            # Ctrl+C stops it
./stop.sh           # from another terminal, if you need to
```

It answers at `http://127.0.0.1:8000/v1`, model `qwen4-35b-a3b`. To use it from another computer:
`HOST=0.0.0.0 API_KEY_FILE=~/key.txt ./run.sh`. The key goes to SGLang in a private config file, never on the
command line.

The first start compiles kernels for the GB10 and keeps them in `~/.cache/ambassador-local/vllm/qwen4-35b-a3b-nvfp4-gb10/cache`
(about 6 minutes); later starts reuse them.

Thinking is on by default. Send `"reasoning_effort"` (`xhigh`, `high`, `low` or `off`) to change how much it thinks;
`off` answers right away. Qwen recommends `temperature` 1.0, `top_p` 0.95 and `top_k` 20 with thinking, and
`temperature` 0.7, `top_p` 0.8 and `presence_penalty` 1.5 without it.

## License

Qwen4-35B-A3B is released by the Qwen team under Apache 2.0, and so are RadixArk's NVFP4 checkpoint and DFlash2 draft
model. SGLang is Apache 2.0.
