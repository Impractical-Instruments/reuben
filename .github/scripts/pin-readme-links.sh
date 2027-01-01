#!/usr/bin/env bash
# Write a copy of a Markdown file whose relative links point at the repo on GitHub, pinned to one
# ref, for a release archive that ships the README without the files it links to.
#
#   pin-readme-links.sh <owner/repo> <ref> <in.md> <out.md>
#
# An image becomes a raw.githubusercontent.com URL, so a local Markdown viewer can draw it; any
# other relative link becomes a github.com `blob/` URL, which GitHub redirects to `tree/` for a
# directory. A target with a `:` (any URL) or starting with `#` (an anchor in the same file) is
# left alone. `<in.md>` is a path within the repo, from its root: links are relative to its folder.
# Fails if a relative link survives, so a link form the patterns miss cannot ship.
#
# Runs on every release runner, so it sticks to the `sed -E` that GNU, BSD and Git Bash share.
set -euo pipefail

if [ "$#" -ne 4 ]; then
    echo "usage: $0 <owner/repo> <ref> <in.md> <out.md>" >&2
    exit 2
fi
repo=$1
ref=$2
in=$3
out=$4

folder=$(dirname "$in")/
folder=${folder#./}
mkdir -p "$(dirname "$out")"
# Images first: their rewritten target holds a `:`, so the link pattern then passes over them.
sed -E \
    -e "s#(!\[[^]]*\]\()([^):#][^):]*)\)#\1https://raw.githubusercontent.com/$repo/$ref/$folder\2)#g" \
    -e "s#(\]\()([^):#][^):]*)\)#\1https://github.com/$repo/blob/$ref/$folder\2)#g" \
    -e ':up' -e 's#(\]\(https://[^)]*)/[^/.):][^/):]*/\.\./#\1/#' -e 't up' \
    "$in" >"$out"

if grep -nE '\]\([^):#][^):]*\)|\]\([^)]*/\.\./' "$out"; then
    echo "$out: relative links left above" >&2
    exit 1
fi
