# reuben

A configurable musical instrument built from composable **Operators**: small DSP units that
each do one simple thing and are patched together into playable Instruments. Rube Goldberg
machines, for music — hence "reuben." OSC is the lingua franca, in and out.

## Install from a release

Download an archive from the [Releases page](https://github.com/Impractical-Instruments/reuben/releases)
and check it with `sha256sum -c <archive>.sha256` (`shasum -a 256 -c` on macOS).

| Archive | Contents |
| --- | --- |
| `reuben-<version>-x86_64-unknown-linux-gnu.tar.gz` | CLI, Linux x86-64 |
| `reuben-<version>-x86_64-pc-windows-msvc.zip` | CLI, Windows x86-64 |
| `reuben-editor-<version>-x86_64-unknown-linux-gnu.tar.gz` | editor, Linux x86-64 |
| `reuben-editor-<version>-x86_64-pc-windows-msvc.zip` | editor, Windows x86-64 |
| `reuben-editor-<version>-aarch64-apple-darwin.tar.gz` | editor, macOS on Apple Silicon |
| `reuben-godot-<version>.zip` | [Godot addon](integrations/godot/README.md), for Linux, Windows and Android |

Extract the editor anywhere and start `reuben-editor` from that folder; it ships with the
instrument library (`instruments/`) and its control surfaces (`surfaces/`). Run the CLI from a
terminal as `./reuben play` (`reuben.exe play` on Windows).

x86-64 builds need AVX2 and FMA (Intel Haswell / AMD Excavator or newer).

- **Linux** — Ubuntu 24.04+ or glibc 2.39+, in an X11 or Wayland session. Ubuntu Desktop has
  everything; a minimal install needs:
  ```sh
  sudo apt-get install libasound2t64 libegl1 libgl1 libegl-mesa0 libgl1-mesa-dri libglx-mesa0 \
    libwayland-client0 libwayland-egl1 libx11-6 libx11-xcb1 libxcb1 libxcursor1 libxi6 \
    libxrender1 libxkbcommon0 libxkbcommon-x11-0 libdbus-1-3 xdg-desktop-portal \
    xdg-desktop-portal-gtk
  ```
  The CLI needs only `libasound2t64`.
  For the editor's icon in the dock and app grid, run `./install-desktop.sh` from the
  extracted folder; it installs a desktop entry and icon under `~/.local/share`, pointing at the
  `reuben-editor` beside it, so run it again if you move the folder.
- **Windows** — Windows 10/11 64-bit with an OpenGL 2.1+ driver. The editor is unsigned: at the
  SmartScreen prompt choose **More info → Run anyway**. It opens no console; to keep its log,
  run `reuben-editor.exe > reuben-editor.log 2>&1`.
- **macOS** — macOS 11+ on Apple Silicon. The editor is unsigned, so clear the quarantine flag
  in the extracted folder (`xattr -dr com.apple.quarantine .`), or try to open it once and
  allow it under **System Settings → Privacy & Security → Open Anyway**. Microphone access is
  asked for on behalf of the terminal that starts it.

## The editor

![The reuben editor playing acid-techno](docs/images/editor.png)

- **Canvas** — the instrument as boxes and wires: add nodes from the operator palette, drag
  from an output to wire it, rename, delete, and double-click into a voice or subpatch.
- **Inspector** — a node's description, inputs and constants, set with sliders or typed values.
- **Controls** — knobs and an on-screen keyboard for the instrument's interface inputs, laid out
  from its control surface and arranged in place with **Edit**.
- **Pattern** — a live mini-notation editor: send a line with Ctrl+Enter, the file with Ctrl+S.
- **MIDI map** — map a controller to the instrument, with MIDI learn from the map or the
  Controls panel.
- **Meters** — output levels, render load and xruns.
- **Live files** — a change to the instrument or anything it references, from any tool, is
  swapped in as it is saved; a change that does not load is shown while the last good one plays.
- **Undo/redo**, audio device / sample rate / buffer selection, and light and dark themes.
- **OSC in** on UDP port 9000, and [attaching to a running engine](docs/attach.md), local or
  remote.

Without a path the editor opens with an empty window; the File menu plays an instrument from the
library, creates a new instrument or mixer, or reopens a recent file.

## Build from source

- **Rust** via [rustup](https://rustup.rs); `rust-toolchain.toml` pins the version.
- **Linux:** `sudo apt-get install libasound2-dev`
- **macOS:** `xcode-select --install`
- **Windows:** nothing extra.
- **The Godot addon** also needs Godot, a C++17 compiler and SCons: see
  [its README](integrations/godot/README.md#build-it).

Clone the repo, then:

```sh
cargo reuben-play instruments/groovebox.json            # the CLI: play an instrument
cargo run -p reuben-editor -- instruments/groovebox.json # the editor
```

`reuben play` opens the default audio device and listens for OSC on UDP port 9000. With no path
it plays the default synth: send `/notes/in [69.0, 1.0]` for note-on A4, `[69.0, 0.0]` for
note-off. `cargo reuben-play` aliases `cargo run -p reuben-native --bin reuben -- play`; the
`reuben` binary also has `describe`, `validate`, `new-instrument`, `codegen` and
`scaffold-operator` (add `--help`).

## More

- **[instruments/index.md](instruments/index.md)** — the instrument library, one line each.
- **[integrations/godot/README.md](integrations/godot/README.md)** — playing and steering an
  instrument in a Godot game, and the addon each release carries.
- **[docs/attach.md](docs/attach.md)** — attaching the editor to a running engine, by flag or
  from its Engine menu, locally or from another machine.
- **[docs/agents/authoring.md](docs/agents/authoring.md)** — the instrument format and how to
  build or change an instrument.
- **[docs/agents/operator-dev.md](docs/agents/operator-dev.md)** — writing a new Operator in Rust.
- **[docs/device-profile.md](docs/device-profile.md)** — choosing an audio device and mapping
  its channels with `play --io-map`.
- **[.claude/skills/](.claude/skills/)** — agent skills for [Claude Code](https://claude.com/claude-code)
  that build instruments (`patcher`), make control surfaces for a phone or tablet
  (`control-surface`), and scaffold Operators (`create-operator`).
- **[CLAUDE.md](CLAUDE.md)** — the crate map and the commands used when working on the code.
- **[CONTRIBUTING.md](CONTRIBUTING.md)** — setup, toolchain, and the branch model.

## License

BSD 3-Clause. See [LICENSE](LICENSE). Each release archive carries `THIRD-PARTY-NOTICES.txt`
for the crates built into it; the editor's also carries `font-licences/`.
