#!/usr/bin/env bash
# Run inside a disposable, non-root Linux build container. The input
# snapshot is read-only, and only the verified archive goes to the output.
set -euo pipefail
source_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:?usage: verify_linux.sh /absolute/output/directory}"
[[ "$out" == /* && -d "$out" && -w "$out" ]]
if [[ "$(id -u)" == 0 ]]; then
    echo "Run Linux verification as a non-root user" >&2
    exit 1
fi
workspace="$(mktemp -d)"
cp "$source_dir"/{Cargo.toml,Cargo.lock,build.rs,LICENSE,README.md} "$workspace/"
cp -R "$source_dir"/{src,tests,examples,tools,packaging} "$workspace/"
cd "$workspace"
export CARGO_TARGET_DIR="$workspace/target"
rustc -vV
# The default cargo test also optimizes and links every benchmark example.
# Release verification needs the runnable unit/integration and doctest suites;
# benchmark examples are built separately by CodSpeed.
cargo test --release --locked --tests -j "${PLUS_BUILD_JOBS:-4}" -- --quiet
cargo test --release --locked --doc -j "${PLUS_BUILD_JOBS:-4}" -- --quiet
cargo build --release --locked -j "${PLUS_BUILD_JOBS:-4}"
python3 -B packaging/bench_mcp_workload.py
python3 -B packaging/smoke_context_archive.py
python3 -B packaging/smoke_transcript_history.py
python3 -B packaging/smoke_codex_backfill.py
python3 -B packaging/package_release.py --out "$out"
cd "$out"
sha256sum -c ./*.sha256
