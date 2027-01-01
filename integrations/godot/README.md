# reuben for Godot

Plays a reuben instrument as a Godot audio stream. Linux x86-64 and Godot 4.7 for now.

## Try it

You need:

- **Linux on x86-64.** Nothing else builds yet.
- **[Godot 4.7.2](https://godotengine.org/download/archive/4.7.2-stable/)**, on the path as `godot`.
- **Rust** via [rustup](https://rustup.rs).
- **A C++17 compiler and SCons**, the build tool Godot's C++ library uses. On Ubuntu or Debian:

  ```sh
  sudo apt-get install g++ pipx
  pipx install scons==4.11.1
  pipx ensurepath    # then open a new terminal
  ```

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

## Test it

`integrations/godot/test.sh` runs the headless tests. Set `GODOT` if `godot` is not on the path.
