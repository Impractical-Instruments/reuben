#!/usr/bin/env bash
# Runs the headless tests against the extension `build.sh` made. GODOT names the editor binary.
set -euo pipefail
cd "$(dirname "$0")"
godot=${GODOT:-godot}
log=$(mktemp)
fresh=$(mktemp -d)
mkdir "$fresh/project" "$fresh/run"
preset=Linux
case $(uname) in MINGW* | MSYS*) preset=Windows ;; esac
trap 'rm -rf "$log" "$log.quit" "$fresh"' EXIT

# A first open of the project registers the extension and runs the plugin. Not `--import`: Godot
# 4.7.2 crashes as it exits from the first one of a project with any extension that adds a class.
rm -rf demo/.godot
timeout 120 "$godot" --headless --path demo --editor --quit-after 1000

cp -r addons "$fresh/project/"
grep -v main_scene demo/project.godot > "$fresh/project/project.godot"
cp demo/export_presets.cfg "$fresh/project/"
timeout 120 "$godot" --headless --path "$fresh/project" --editor --quit-after 1000
test -e "$fresh/project/reuben/.gdignore" || { echo "the plugin made no instruments folder" >&2; exit 1; }

# Each of these is exported, and plays, with what it needs of the library; one brings its own sample.
mkdir "$fresh/project/reuben/sounds"
cp ../../instruments/samples/testvox.wav "$fresh/project/reuben/sounds/hit.WAV"
cp demo/tests/own.json ../../instruments/{groovebox,granular-cloud,midi-song}.json "$fresh/project/reuben/"
timeout 120 "$godot" --headless --path "$fresh/project" --export-pack "$preset" "$fresh/run/game.pck"
# The library goes beside a pack, not in it.
mkdir -p "$fresh/run/addons/reuben"
cp -r addons/reuben/bin "$fresh/run/addons/reuben/"
cp demo/tests/{play_all,log}.gd "$fresh/run/"
(cd "$fresh/run" && timeout 120 "$godot" --headless --main-pack game.pck -s "$PWD/play_all.gd" -- 4)

# A folder the plugin warns of and leaves alone is not packed either: it would be all there is.
mkdir "$fresh/project/private"
touch "$fresh/project/private/.gdignore"
echo '{}' >"$fresh/project/private/unpacked.json"
printf '\n[reuben]\n\ninstruments_dir="res://"\n' >>"$fresh/project/project.godot"
timeout 120 "$godot" --headless --path "$fresh/project" --export-pack "$preset" "$fresh/run/whole.pck"
grep -q library/groovebox.json "$fresh/run/whole.pck" || { echo "the library was not packed" >&2; exit 1; }
if grep -q unpacked.json "$fresh/run/whole.pck"; then
  echo "the whole project was packed" >&2
  exit 1
fi

timeout 300 "$godot" --headless --path demo -s tests/run.gd -- "$@" 2>&1 | tee "$log"
# Godot frees the playback that late in some runs only.
for i in {1..10}; do
  timeout 60 "$godot" --headless --path demo -s tests/quit_while_playing.gd >"$log.quit" 2>&1 ||
    { echo "quitting while an instrument plays failed: exit $?" >&2; cat "$log.quit" >&2; exit 1; }
done
if grep -qi "leaked\|still in use at exit" "$log"; then
  echo "something was leaked" >&2
  exit 1
fi
