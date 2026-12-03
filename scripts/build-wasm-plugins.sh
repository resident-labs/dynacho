#!/usr/bin/env bash
set -euo pipefail

out_dir="${1:-target/wasm-plugins}"
mkdir -p "$out_dir"

while read -r crate || [ -n "$crate" ]; do
  cargo build --locked -p "$crate" --target wasm32-wasip2 --release
  cp "target/wasm32-wasip2/release/${crate//-/_}.wasm" "$out_dir/"
done < wasm-plugins.txt

ls -l "$out_dir"
