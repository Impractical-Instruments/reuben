# reuben for Godot

Plays a reuben instrument as a Godot audio stream: music and sound that a game steers while it
plays. For Godot 4.7, on Linux and Windows (x86-64 with AVX2) and Android (arm64).

## Install

1. Download `reuben-godot-<version>.zip` from the
   [releases](https://github.com/Impractical-Instruments/reuben/releases), and unpack it into your
   project: it holds `addons/reuben/`.
2. Open the project, and enable **reuben** under Project Settings > Plugins. That makes the
   instruments folder, `res://reuben/`.

To build the addon instead, see [Build it](#build-it).

## First sound

1. Copy an instrument from `addons/reuben/library/` into `res://reuben/`, such as
   `groovebox.json`. What it uses from the library can stay there.
2. Add an `AudioStreamPlayer` to a scene, and give it a new `ReubenStream`.
3. Pick the instrument from the stream's `instrument` list, and turn on **Playing**.

`play()` never blocks: the instrument is built on another thread, and is silent until it is ready.
Each `play()` starts a fresh one. An instrument plays until it is stopped.

## Steer it

An instrument's inputs that take a number or a named choice are the player's **parameters**. They
are in the inspector, and a script sets them:

```gdscript
$Score.set("parameters/tension", 0.8)
```

Everything else goes through **`send`**, on what is playing:

```gdscript
var live := $Score.get_stream_playback() as ReubenStreamPlayback
live.send("/pattern/in", "0 2 4 <7 5>")    # a text input
live.send("/notes/in", [69.0, 1.0])        # a note: A4 on, 0.0 for off
```

| | Parameter | `send` |
| --- | --- | --- |
| Takes | One number or choice | Also text, and several values at once |
| Set before `play()` | Yes, and again at every `play()` | No: it goes to what is playing |
| Several in a row | The newest counts | Each arrives, in order |
| Refused | Logged | Logged, and returns `false` once it is ready |

Let a game send what it knows, such as `tension`, and let the instrument decide what that means.
In [the demo](demo), `tension` raises the key, adds notes and kicks, and opens a filter, and all of
that is in [its instrument](demo/reuben/tension.json).

## Hot reload

A game that runs from the editor follows saves to the instruments it plays, their samples and the
instruments within them. An exported game does not. The project setting `reuben/hot_reload` turns
it off.

Edit with a text editor, or with a released [`reuben-editor`](../../README.md#the-editor):

```sh
reuben-editor --instrument-root reuben reuben/score.json    # from the project folder
```

With `--instrument-root`, editing a voice or patch from the library puts the edited copy in
`res://reuben/`, where the game finds it first. The editor plays the instrument too, so mute it in
the system's volume mixer while the game runs. Its own master fader is part of the instrument, and would turn
the game down as well.

- A value the game set stays, unless the edit changed that input's default or type. Even then the
  player keeps it, and sends it again at the next `play()`.
- An input a player already shows keeps the default it had there. What plays is the new one.
- Each playback emits `reloaded(ok, message)`. An input the edit added can be set from then on.
- A save that does not load changes nothing that is heard, and Godot's output says what is wrong.

## Export

Export as usual, with the plugin enabled. It packs every `.json`, `.wav` and `.mid` in the
instruments folder, and the library, so a game can play any of them, named in a scene or not. No
export filter is needed.

For Android, set up
[Godot's Android export](https://docs.godotengine.org/en/4.7/tutorials/export/exporting_for_android.html)
and choose the `arm64-v8a` architecture.

## Limits

- **The released Linux library needs glibc 2.39** (Ubuntu 24.04), and so does a game exported with
  it. Build it on an older system to run there.
- **Two channels.** An instrument with more is refused.
- **Samples are WAV files.**
- **Each player is an instrument of its own.** A few at once are fine. It is not for many short or
  positioned effects, which Godot's own streams do better.
- **Pitch scale and seeking do nothing.** Give the instrument an input for its pitch or tempo.
- **The instruments folder is for instruments**: everything of those three kinds in it is exported.

## What it costs

```gdscript
print(live.get_stats())
```

- `load_avg`: the share of the audio thread's time the instrument uses, averaged over about 0.3 s.
  At 1 there is none left. Every playing instrument, and Godot's own mixing, share that time.
- `load_peak`: the highest share of one mix, falling back over about 2 s. It is the one to watch:
  when the peaks add up to 1, the sound can drop out.
- `dropped_messages`: messages that reached nothing: there was no room for them, they fit no input,
  or a reload lost them.

As a guide, `groovebox` and `granular-cloud` together took 7.6% on average, and 47% at worst, of a
low-end tablet's audio time (Allwinner A537).

## Build it

You need:

- **Linux or Windows, on x86-64.**
- **[Godot 4.7.2](https://godotengine.org/download/archive/4.7.2-stable/)**, on the path as `godot`.
- **Rust** via [rustup](https://rustup.rs).
- **A C++17 compiler and SCons**, the build tool Godot's C++ library uses. On Windows: Visual
  Studio's "Desktop development with C++", [Git](https://git-scm.com), whose Git Bash runs the
  commands below, Python, and `pip install scons==4.11.1`. On Ubuntu or Debian:

  ```sh
  sudo apt-get install g++ pipx
  pipx install scons==4.11.1
  pipx ensurepath    # then open a new terminal
  ```

On Windows, clone with `git clone -c core.symlinks=true`, with Developer Mode on: the demo reaches
the addon through a symbolic link.

```sh
integrations/godot/build.sh                        # a few minutes the first time
godot --editor --path integrations/godot/demo
```

To use it in a project of your own, copy `addons/reuben/` there.

`build.sh` makes the debug library of the system it runs on, which the editor loads. A release
export needs the release one, and each platform its own:

```sh
integrations/godot/build.sh linux template_release
integrations/godot/build.sh android template_release    # template_debug for a debug export
```

- **Windows** libraries build on Windows, with `build.sh windows template_release`.
- **Android** libraries build on Linux. They need `rustup target add aarch64-linux-android`, and
  NDK 29.0.14206865 in the SDK that `ANDROID_HOME` names (by default `~/Android/Sdk`).

## Try the demo

It is in the repository, not in the released zip: [build the addon](#build-it), and open it as
shown there. Press F5, and listen:

1. **Play** starts the music, and turning it off stops it.
2. **Tension** changes it while it plays: at the left it is low, dark and sparse, and at the right
   higher, brighter and busier, with a kick.

Then edit the instrument while it plays. Open `demo/reuben/tension.json` in a text editor:

3. **Save a change**, such as `60` for the `out_max` of `/tension_key`. With Tension at the right,
   the music follows within half a second and does not start over, and Godot's output says
   `tension.json reloaded`.
4. **Save a mistake**, such as a missing bracket. The music plays on, and the output says what is
   wrong. Mend it and save.

To hear it on Windows without building, download `reuben-demo-windows` from a CI run of the last
week, unpack it and run `reuben-demo.exe`.

## Test it

`integrations/godot/test.sh` runs the headless tests, and plays instruments from an exported pack.
Set `GODOT` if `godot` is not on the path.
