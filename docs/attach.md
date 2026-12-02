# Attaching the editor to a running engine

The editor can play an engine it did not start, such as a `reuben play` started by a launcher
script for a show. It reaches that engine on its engine channel, which `reuben play` opens on
`127.0.0.1:9124`:

```sh
reuben play instruments/groovebox.json      # elsewhere, already running
reuben-editor --attach 127.0.0.1:9124
```

From source, use `cargo reuben-play …` and `cargo run -p reuben-editor -- --attach …`.

The editor opens the instrument the engine plays, so its controls play the engine live, and an
edit is swapped in as usual. The audio device and the engine flags (`--io-map`, `--osc-out`) stay
the ones `reuben play` was started with.

The editor checks the engine once a second. If another client has it play a different file, or it
is restarted on one, the editor opens that file rather than swapping its own over it. The engine
names every file it opens by one absolute path, however the client that asked spelled it, so a
file swapped in by a relative path opens too. If the engine stops answering, the editor says so on
its Engine indicator, at the right of the menu bar, and keeps trying. Closing the editor, or losing the link, never stops the engine.

Control values from the editor and from any other OSC sender reach the same inputs, and the
last one written wins. The editor does not hold a swap from another client to ask first, as it
does for an engine it started: whoever writes last wins.

## From the menu

A running editor can attach, or let go, without a restart. Engine › Connect to Engine… opens a
dialog with an address field, which lists the addresses it reached before under Past addresses,
and a token field, masked, that starts as `REUBEN_ENGINE_TOKEN` when that is set. Connect tries
the address in the background, and the editor stops its own engine only once the address answers;
an address that does not answer, or an engine that refuses the token, is said in the dialog and
changes nothing. The editor then opens what that engine plays, as `--attach` does.

Engine › Disconnect, enabled while the editor is attached, lets go of that engine without
stopping it and returns to an engine of the editor's own, with nothing open.

Past addresses are kept in the editor's config directory, in `engines.json`. Tokens are never
written there or anywhere else.

## From another machine

The engine channel listens on loopback unless told otherwise. To attach from another machine,
start the engine on an address that machine can reach, with a token. The engine refuses to
listen beyond loopback without one, and serves a client from another machine only when the
client sends it:

```sh
# on the show machine
export REUBEN_ENGINE_TOKEN=$(openssl rand -hex 16)
reuben play instruments/groovebox.json --engine-addr 100.64.0.5:9124

# on the editing machine, with the same token
REUBEN_ENGINE_TOKEN=… reuben-editor --attach show-machine:9124
```

`--engine-addr` takes a literal IP: the machine's Tailscale or LAN address, or `0.0.0.0` for
every interface. `--token` works too, but anyone on the machine can read a flag in the process
list. `reuben-mcp` and the `reuben` CLI's `describe`, `validate` and `new-instrument` take the
same `REUBEN_ENGINE_TOKEN` (the CLI also takes `--token`), and `REUBEN_ENGINE_ADDR` or
`--engine-addr` to name the engine. A client on the engine's own machine needs no token.

The token travels in clear: the channel has no TLS. Tailscale encrypts the link. A plain LAN
does not, so use it only on a network you trust. An SSH tunnel still works too, and needs no
token, since the engine sees a loopback client:

```sh
ssh -N -L 9124:127.0.0.1:9124 show-machine
reuben-editor --attach 127.0.0.1:9124
```

Every control move waits on a round trip to the other machine, so expect some lag.

The editor reads and edits the instrument's files, controls included, only through the engine,
so a remote engine's files need not be on the editor's machine. The CLI sends a name to a remote
engine as you typed it, for the engine to resolve against what it offers.
