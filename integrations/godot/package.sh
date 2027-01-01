#!/usr/bin/env bash
# Writes `dist/reuben-godot-<version>.zip` and its `.sha256`: the addon as a project holds it, under
# `addons/reuben/`. `package.sh <version> <THIRD-PARTY-NOTICES.txt> <README.md>`, after `build.sh`
# has made every library `reuben.gdextension` names.
set -euo pipefail
notices=$(realpath "$2") readme=$(realpath "$3")
version=${1#v}
cd "$(dirname "$0")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
addon=$stage/addons/reuben
mkdir -p "$addon/bin"
cp addons/reuben/*.{cfg,gd,uid,gdextension} ../../LICENSE "$addon/"
# As an export does, so nothing a build leaves beside them is shipped.
grep -o 'bin/[^"]*' addons/reuben/reuben.gdextension | while read -r library; do
  cp "addons/reuben/$library" "$addon/bin/"
done
cp -r ../../instruments "$addon/library"
touch "$addon/library/.gdignore"
cp "$readme" "$addon/README.md"
{
  cat "$notices"
  printf '\n%s\ngodot-cpp (MIT)\n\n' "$(printf '=%.0s' {1..80})"
  cat addons/reuben/bin/godot-cpp-LICENSE.md
} >"$addon/THIRD-PARTY-NOTICES.txt"
sed -i "s/^version=.*/version=\"$version\"/" "$addon/plugin.cfg"

name=reuben-godot-$version.zip
mkdir -p dist
rm -f "dist/$name"
(cd "$stage" && zip -qr - addons) >"dist/$name"
(cd dist && sha256sum "$name" >"$name.sha256")
echo "dist/$name"
