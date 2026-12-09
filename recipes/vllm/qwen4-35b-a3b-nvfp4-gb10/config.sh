# config.sh: settings shared by run.sh and stop.sh. Sourced, never run.
# Every value can be overridden from the environment, e.g. PORT=9000 ./run.sh
#
# One Dell Pro Max with GB10 (128 GB unified memory), DGX OS, Docker with the NVIDIA runtime.
# Qwen4-35B-A3B in RadixArk's NVFP4 checkpoint (NVFP4 experts, FP8 n-gram table) on SGLang's Qwen4 build, with
# RadixArk's DFlash2 draft model drafting 8 tokens per step.

RECIPE=qwen4-35b-a3b-nvfp4-gb10
# SGLang's Qwen4 build (tag qwen4, 2026-12-04), one digest for arm64 and amd64
IMAGE="${IMAGE:-lmsysorg/sglang@sha256:a574b8c4d271459718a64f9dacd5ba373fcd4e75ee99770abeab4203557eccbd}"   # must match "image" in recipes/catalog.json

# Weights: RadixArk/Qwen4-35B-A3B-NVFP4, pinned by commit (44 GB, with Qwen's updated MTP head of 2026-12-07)
REPO=RadixArk/Qwen4-35B-A3B-NVFP4
REVISION=b5e5f103d0413640b83981af5b9cb932fd0e6d53
# Draft model: RadixArk/Qwen4-35B-A3B-Dflash2, pinned by commit (its own repo; the app downloads both)
DRAFT_REPO=RadixArk/Qwen4-35B-A3B-Dflash2
DRAFT_REVISION=162f0a55c9d0649a91eaf7d4514df15f6c5c95c8

HUB="${HF_HUB_CACHE:-${HF_HOME:-$HOME/.cache/huggingface}/hub}"
WORK="${WORK:-$HOME/.cache/ambassador-local/vllm/$RECIPE}"
CACHE="${CACHE:-$WORK/cache}"           # kernels compiled on the first start (triton, sglang, flashinfer) and model code
LOGS="${LOGS:-$WORK/logs}"
NAME=al_qwen4_35b                       # container name

HOST="${HOST:-127.0.0.1}"               # 0.0.0.0 = reachable from your network (set API_KEY_FILE then)
PORT="${PORT:-8000}"
API_KEY_FILE="${API_KEY_FILE:-}"        # file with the key clients must send; empty = no key
SERVED_NAME="${SERVED_NAME:-qwen4-35b-a3b}"

# One request at a time with the model's full 1M context. Measured on a GB10 (thinking on, temperature 1.0):
# DFlash2 drafting 8 tokens 54 tok/s (90 on code), Qwen's own MTP head 40-44. The draft model keeps its cache in
# BF16, so SGLang gets 73% of the memory: 44 GB of weights and a cache for 1.1M tokens.
CONTEXT="${CONTEXT:-1048576}"
PARALLEL="${PARALLEL:-1}"
MEM_FRACTION="${MEM_FRACTION:-0.73}"
DRAFT_TOKENS="${DRAFT_TOKENS:-8}"
MIN_FREE_GB="${MIN_FREE_GB:-95}"        # memory that must be free before starting

log() { printf '[%s] %s\n' "$(date +%T)" "$*"; }
die() { log "ERROR: $*" >&2; exit 1; }

SNAPSHOT="$HUB/models--${REPO//\//--}/snapshots/$REVISION"
DRAFT_SNAPSHOT="$HUB/models--${DRAFT_REPO//\//--}/snapshots/$DRAFT_REVISION"
