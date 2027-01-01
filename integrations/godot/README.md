# reuben for Godot

Plays a reuben instrument as a Godot audio stream. For Godot 4.7, on Linux and Windows (x86-64,
with AVX2) and Android (arm64).

## Try it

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

From the repository:

```sh
integrations/godot/build.sh                        # a few minutes the first time
godot --editor --path integrations/godot/demo
```

Press F5 to run the demo, and listen:

1. **Play** starts each instrument, and turning it off stops it.
2. **The sliders** change the sound while it plays.
3. **Pause** silences it, and turning it off carries on from the same place.
4. **Melody's pattern** changes when you edit it and press Enter: try `0 [4 2] 7 ~`.
5. **The low-pass filter** dulls everything that plays. It is an ordinary effect on the Master bus.

Then stop it, open `demo.tscn`, and select the `Groovebox` node:

6. **Playing** in the inspector starts it within the editor.
7. **Parameters** lists the instrument's inputs. Moving `drive` changes the sound.

Last, edit an instrument while the demo runs. Press F5 and play `Groovebox`, then open
`demo/reuben/groovebox.json` in a text editor:

8. **Save a change**, such as another `default` for `tempo` under `interface`. The groove follows
   within half a second and does not start over, and Godot's output says `groovebox.json reloaded`.
9. **Save a mistake**, such as a missing bracket. The music plays on, and the output says what is
   wrong. Mend it and save.

`build.sh` puts the demo's instruments back as they were.

## Hot reload

A game that runs from the editor follows saves to the instruments it plays, their samples and the
instruments within them. An exported game does not. The project setting `reuben/hot_reload` turns
it off.

- A value the game set stays, unless the edit changed that input's default or type. Even then the
  player keeps it, and sends it again at the next `play()`.
- An input a player already shows keeps the default it had there. What plays is the new one.
- Each playback emits `reloaded(ok, message)`. An input the edit added can be set from then on.
- A save that does not load changes nothing that is heard.

## Export

Enable the plugin under Project Settings > Plugins, and export as usual. It packs every `.json`,
`.wav` and `.mid` in the instruments folder, and the built-in library, so a game can play any of
them, named in a scene or not. No export filter is needed.

An exported game loads the library of its own platform, and a release export the release one.
Build what the preset needs first:

```sh
integrations/godot/build.sh linux template_release
integrations/godot/build.sh android template_release    # template_debug for a debug export
```

- **Windows** libraries build on Windows, with `build.sh windows template_release`.
- **Android** libraries build on Linux. They need `rustup target add aarch64-linux-android`, and
  NDK 29.0.14206865 in the SDK that `ANDROID_HOME` names (by default `~/Android/Sdk`).

The demo has a preset for each. To hear it on a phone, set up
[Godot's Android export](https://docs.godotengine.org/en/4.7/tutorials/export/exporting_for_android.html),
build `android template_debug`, and press the editor's remote deploy button.

To hear it on Windows without building, download `reuben-demo-windows` from a CI run of the last
week, unpack it and run `reuben-demo.exe`.

## Test it

`integrations/godot/test.sh` runs the headless tests, and plays instruments from an exported pack. Set `GODOT` if `godot` is not on the path.
