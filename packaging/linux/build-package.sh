#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
output=${1:-"$root/dist"}
mkdir -p -- "$output"
output=$(cd -- "$output" && pwd)
cd -- "$root"

if [ -d .git ] || [ -f .git ]; then
    export CROSSOVER_COMMIT
    CROSSOVER_COMMIT=$(git rev-parse --short=8 HEAD)
fi

cargo build --locked --release -p crossover -p crossover-ui
cargo test --locked --release -p crossover-ui
cargo deb --no-build --locked --deb-revision 1 --output "$output/"
