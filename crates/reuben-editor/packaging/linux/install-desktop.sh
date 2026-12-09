#!/bin/sh
# Install the editor's desktop entry and icon for the current user, so the dock and file manager
# show the reuben icon. Run it from the extracted folder; it points `Exec=` at the `reuben-editor`
# beside it, so run it again after moving the folder.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
bin="$here/reuben-editor"
for f in "$bin" "$here/reuben-editor.desktop" "$here/reuben-editor.png"; do
    if [ ! -f "$f" ]; then
        echo "missing $f: run this from the extracted reuben-editor folder" >&2
        exit 1
    fi
done

data=${XDG_DATA_HOME:-$HOME/.local/share}
apps=$data/applications
icons=$data/icons/hicolor/256x256/apps
mkdir -p "$apps" "$icons"

# `Exec=` takes a double-quoted path, and `\`, `"`, `$` and backtick inside it are escaped with a
# backslash, which the file format itself escapes again: two layers. A literal `%` is `%%`, or it
# reads as a field code.
quoted=$(printf '%s' "$bin" | sed -e 's/%/%%/g' -e 's/[\\"$`]/\\&/g' -e 's/\\/\\\\/g')
{
    while IFS= read -r line || [ -n "$line" ]; do
        case $line in
            Exec=*) printf 'Exec="%s"\n' "$quoted" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done <"$here/reuben-editor.desktop"
} >"$apps/reuben-editor.desktop.tmp"
mv "$apps/reuben-editor.desktop.tmp" "$apps/reuben-editor.desktop"
cp "$here/reuben-editor.png" "$icons/reuben-editor.png"

# Best effort: a desktop that lacks these tools finds the files on its next scan.
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$apps" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "$data/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "installed $apps/reuben-editor.desktop (Exec=$bin)"
echo "installed $icons/reuben-editor.png"
