#!/usr/bin/env bash
# Unpacks an addon zip into an empty project and plays the demo's instrument there, as it is and
# exported, and loads the library an exported game would. `test_package.sh <zip>`; GODOT names the editor binary.
set -euo pipefail
zip=$(realpath "$1")
cd "$(dirname "$0")"
godot=${GODOT:-godot}
fresh=$(mktemp -d)
trap 'rm -rf "$fresh"' EXIT
mkdir -p "$fresh/project/reuben" "$fresh/run"
unzip -q "$zip" -d "$fresh/project"
# The editor below loads only the debug one. RTLD_NOW: a missing symbol fails here.
python3 -c 'import ctypes, os, sys; ctypes.CDLL(sys.argv[1], os.RTLD_NOW).reuben_init' \
  "$fresh/project/addons/reuben/bin/libreuben.linux.template_release.x86_64.so"
grep -v main_scene demo/project.godot >"$fresh/project/project.godot"
cp demo/export_presets.cfg "$fresh/project/"
cp demo/reuben/tension.json "$fresh/project/reuben/"
cp demo/tests/{play_all,log}.gd "$fresh/run/"
timeout 120 "$godot" --headless --path "$fresh/project" --editor --quit-after 1000
timeout 60 "$godot" --headless --path "$fresh/project" -s "$fresh/run/play_all.gd" -- 1
timeout 120 "$godot" --headless --path "$fresh/project" --export-pack Linux "$fresh/run/game.pck"
mkdir -p "$fresh/run/addons/reuben"
cp -r "$fresh/project/addons/reuben/bin" "$fresh/run/addons/reuben/"
(cd "$fresh/run" && timeout 60 "$godot" --headless --main-pack game.pck -s "$PWD/play_all.gd" -- 1)
