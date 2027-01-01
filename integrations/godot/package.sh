#!/usr/bin/env bash
# Writes `dist/reuben-godot-<version>.zip` and its `.sha256`: the addon as a project holds it, under
# `addons/reuben/`. `package.sh <version> <THIRD-PARTY-NOTICES.txt> <README.md>`, after `build.sh`
# has made every library `reuben.gdextension` names. Needs the toolchain they were built with.
set -euo pipefail
notices=$(realpath "$2") readme=$(realpath "$3")
version=$1
cd "$(dirname "$0")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
addon=$stage/addons/reuben
mkdir -p "$addon/bin"
cp addons/reuben/*.{cfg,gd,uid,gdextension} ../../LICENSE "$addon/"
# As an export does, so nothing a build leaves beside them is shipped.
grep -o 'bin/[^"]*' addons/reuben/reuben.gdextension | while read -r library; do
  cp "addons/reuben/$library" "$addon/bin/"
  # An ELF or a Windows library: an empty or cut-off one still has the name.
  case $(head -c 4 "$addon/$library" | od -An -tx1 | tr -d ' ') in
    7f454c46 | 4d5a*) ;;
    *) echo "$library is no library" >&2; exit 1 ;;
  esac
done
cp -r ../../instruments "$addon/library"
touch "$addon/library/.gdignore"
cp "$readme" "$addon/README.md"
{
  cat "$notices"
  printf '\n%s\ngodot-cpp (MIT)\n\n' "$(printf '=%.0s' {1..80})"
  cat addons/reuben/bin/godot-cpp-LICENSE.md
} >"$addon/THIRD-PARTY-NOTICES.txt"
# What cargo-about cannot see: the standard library, and the crates within it.
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$addon/RUST-STD-NOTICES.html"
sed -i "s/^version=.*/version=\"${version#v}\"/" "$addon/plugin.cfg"

name=reuben-godot-$version.zip
mkdir -p dist
rm -f "dist/$name"
(cd "$stage" && zip -qr - addons) >"dist/$name"
(cd dist && sha256sum "$name" >"$name.sha256")
echo "dist/$name"
