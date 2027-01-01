#!/usr/bin/env bash
# Builds the addon's library for Linux x86-64, for the editor; `build.sh template_release` builds
# the one an exported game loads. GODOT_CPP names a godot-cpp checkout; without it, the pinned
# commit is fetched here. Also gives the demo its copy of the instruments.
set -euo pipefail
cd "$(dirname "$0")"
commit=7d69bf214ce5f4bd2a75ce9047f606bdd536e679
if [ -z "${GODOT_CPP:-}" ]; then
  GODOT_CPP=$PWD/godot-cpp
  if [ "$(git -C "$GODOT_CPP" rev-parse HEAD 2>/dev/null)" != "$commit" ]; then
    git init -q "$GODOT_CPP"
    git -C "$GODOT_CPP" fetch -q --depth 1 https://github.com/godotengine/godot-cpp "$commit"
    git -C "$GODOT_CPP" checkout -q "$commit"
  fi
fi
export GODOT_CPP
CARGO_TARGET_DIR=$PWD/../../target cargo build --release -p reuben-ffi
scons platform=linux arch=x86_64 target="${1:-template_debug}" -j"$(nproc)"

mkdir -p demo/reuben
# Before the samples, or an open editor imports them.
touch demo/reuben/.gdignore
cp -r ../../instruments/. demo/reuben/
