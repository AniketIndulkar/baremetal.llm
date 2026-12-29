#!/bin/bash
# compare.sh MODEL.gguf [LOG]: does a bare-metal run (default: out/screens/model.log) match the same model run by macOS?
set -euo pipefail
P=$(cd "$(dirname "$0")/../.." && pwd -P)
log=${2:-$P/out/screens/model.log}
q="Explain in two or three sentences what an operating system does."
want=$(sed -n 's/^TOKENS //p' "$log")
prompt=$(printf '<|im_start|>user\n%s<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n.' "$q")
context=1024
case $1 in *stories*) prompt='Once upon a time, a little phone woke up without its system..' context=128 ;; esac
got=$("$P/target/release/bmllm" run --model "$1" --prompt "${prompt%.}" -n $(($(tr -cd , <<<"$want" | wc -c) + 1)) --temp 0 -t 4 -c $context --print-token-ids 2>/dev/null)
[ "$got" = "$want" ] && echo "SAME $(tr -cd , <<<"$want" | wc -c | tr -d ' ')+1 tokens" || { echo "DIFFERENT"; echo "phone kernel: $want"; echo "macOS:        $got"; exit 1; }
