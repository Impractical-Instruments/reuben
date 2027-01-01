#!/usr/bin/env bash
# Builds the addon's library: `build.sh [linux|windows|android] [template_debug|template_release]`,
# by default this machine's own debug one, which the editor loads. An exported game loads the
# release one. Windows builds on Windows, in Git Bash; Android builds on Linux. GODOT_CPP names a
# godot-cpp checkout; without it, the pinned commit is fetched here. Also gives the addon its
# library.
set -euo pipefail
cd "$(dirname "$0")"
commit=7d69bf214ce5f4bd2a75ce9047f606bdd536e679
ndk=29.0.14206865

case $(uname) in MINGW* | MSYS*) own=windows ;; *) own=linux ;; esac
platform=${1:-$own}
target=${2:-template_debug}
case $platform in
  linux) triple=x86_64-unknown-linux-gnu arch=x86_64 options=() ;;
  # Godot's C++ library links the C runtime in, and one library cannot hold both kinds.
  windows) triple=x86_64-pc-windows-msvc arch=x86_64 options=(--config 'target.x86_64-pc-windows-msvc.rustflags=["-Ctarget-feature=+crt-static"]') ;;
  android)
    triple=aarch64-linux-android arch=arm64 options=()
    export ANDROID_HOME=${ANDROID_HOME:-$HOME/Android/Sdk}
    test -d "$ANDROID_HOME/ndk/$ndk" || { echo "no NDK $ndk in $ANDROID_HOME (set ANDROID_HOME)" >&2; exit 1; }
    ;;
  *) echo "no build for $platform" >&2; exit 2 ;;
esac

if [ -z "${GODOT_CPP:-}" ]; then
  GODOT_CPP=$PWD/godot-cpp
  if [ "$(git -C "$GODOT_CPP" rev-parse HEAD 2>/dev/null)" != "$commit" ]; then
    git init -q "$GODOT_CPP"
    git -C "$GODOT_CPP" fetch -q --depth 1 https://github.com/godotengine/godot-cpp "$commit"
    git -C "$GODOT_CPP" checkout -q "$commit"
  fi
fi
export GODOT_CPP
(cd ../.. && CARGO_TARGET_DIR=$PWD/target cargo build --release -p reuben-ffi --target "$triple" "${options[@]}")
scons platform="$platform" arch="$arch" target="$target" ndk_version="$ndk" -j"$(nproc)"
# What `package.sh` puts in the notices.
cp "$GODOT_CPP/LICENSE.md" addons/reuben/bin/godot-cpp-LICENSE.md

# Whole, or an export would still ship what has left `instruments/`.
rm -rf addons/reuben/library
# Before the samples, or an open editor imports them.
mkdir -p addons/reuben/library
touch addons/reuben/library/.gdignore
cp -r ../../instruments/. addons/reuben/library/
