// The C ABI of reuben: build, control and render an instrument.
//
// Generated from crates/reuben-ffi/src/abi.rs; do not edit. To regenerate:
//     cargo run -p reuben-ffi --example gen_header

#ifndef REUBEN_H
#define REUBEN_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// Compare with `reuben_abi_version()` before calling anything else.
#define REUBEN_ABI_VERSION 1

// `ReubenArg.kind`: the value is `i`.
#define REUBEN_ARG_INT 0

// `ReubenArg.kind`: the value is `f`, which must be finite.
#define REUBEN_ARG_FLOAT 1

// `ReubenArg.kind`: the value is `s`, NUL-terminated UTF-8, read only during the call.
#define REUBEN_ARG_STRING 2

// `ReubenEvent.kind`: a change to the instrument's files now plays.
#define REUBEN_EVENT_RELOADED 0

// `ReubenEvent.kind`: the instrument does not load, or cannot play here. What played before plays
// on; silence, if nothing did.
#define REUBEN_EVENT_FAILED 1

// `ReubenEvent.kind`: it plays, but not all of it as written or as asked.
#define REUBEN_EVENT_WARNING 2

// `ReubenEvent.kind`: reuben panicked while rendering. The instance is silent for good.
#define REUBEN_EVENT_STOPPED 3

// Builds an instrument and controls it. Any thread but the audio thread may use it, several at
// once.
typedef struct ReubenControl ReubenControl;

// Renders the same instrument. One thread at a time may use it.
typedef struct ReubenRender ReubenRender;

// Takes the next `len` bytes of the file being read. Call it only during `read`, on its thread.
typedef void (*ReubenEmit)(void *sink, const uint8_t *bytes, size_t len);

// How the host's files are read. Called from any thread that calls in with a `ReubenConfig` or a
// `ReubenControl`, several at once, never the audio thread. `path` is a configured folder, `/`,
// and a path within it. None may be NULL, throw, or call back into reuben. `ctx` must outlive
// every `ReubenControl` created with it.
typedef struct ReubenFiles {
  void *ctx;
  // Hand the whole file to `emit`, in any number of pieces, with the given `sink`; false if it
  // cannot be read.
  bool (*read)(void *ctx, const char *path, ReubenEmit emit, void *sink);
  // Whether there is a file at `path`.
  bool (*exists)(void *ctx, const char *path);
  // A value that changes when the file does, such as its modification time and size; 0 if unknown.
  uint64_t (*stamp)(void *ctx, const char *path);
} ReubenFiles;

// Read only during the call it is passed to, except for `files`.
typedef struct ReubenConfig {
  struct ReubenFiles files;
  // The folder a `source` is relative to, such as `res://reuben`.
  const char *instruments_dir;
  // The built-in library, searched for what is not in `instruments_dir`.
  const char *library_dir;
  // The rate `reuben_fill` is played at, in Hz.
  float sample_rate;
  // Frames rendered at a time, whatever `reuben_fill` is asked for. At most 10 ms of them, which
  // is 480 at 48 kHz. 0 for 256, or the most if that is less.
  uint32_t block_size;
  // Play changes to the instrument's files as they are saved. `reuben_poll` looks for them: it
  // reads every document the instrument reaches each time, and `stamp` of every sample.
  bool watch;
} ReubenConfig;

// One value of a message, as `kind` says: a `REUBEN_ARG_*`.
typedef struct ReubenArg {
  uint8_t kind;
  int32_t i;
  float f;
  const char *s;
} ReubenArg;

// Something to log: `kind` is a `REUBEN_EVENT_*`, and `message` is for `reuben_string_free`.
typedef struct ReubenEvent {
  uint8_t kind;
  char *message;
} ReubenEvent;

typedef struct ReubenStats {
  // The share of its time `reuben_fill` uses, averaged over about 0.3 s: 1 is all of it.
  float load_avg;
  // The highest share of one call, falling back over about 2 s.
  float load_peak;
  // Messages that did not reach the instrument after being accepted, since the instance was
  // created. Each is also in a warning event, unless it is a parameter that was sent again.
  uint64_t dropped_messages;
} ReubenStats;

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

// The version this library was built with: compare it with `REUBEN_ABI_VERSION`.
uint32_t reuben_abi_version(void);

// Build the instrument at `source`, a path within `instruments_dir`. It reads files and takes a
// while, so call it away from the main thread.
//
// An instrument that does not load is not a failure: both handles are made, it is silent, and the
// first event says why. False means a bad argument: no handle is made, and `*error` says why, for
// `reuben_string_free`. `error` may be NULL, here and everywhere.
//
// # Safety
// Every pointer is valid, and every string NUL-terminated.
bool reuben_create(const struct ReubenConfig *config,
                   const char *source,
                   struct ReubenControl **control,
                   struct ReubenRender **render,
                   char **error);

// Queue a message of `count` values for the input at `address`, such as `/melody/in`. Messages
// are played in the order they are sent. It never waits for a reload.
//
// False if it will not be played: the instrument does not load or has no such input, the values do not fit it, or
// 256 messages already wait, as they do while nothing calls `reuben_fill`.
//
// # Safety
// `control` is NULL or live; `args` points at `count` values; every string is NUL-terminated.
bool reuben_send(struct ReubenControl *control,
                 const char *address,
                 const struct ReubenArg *args,
                 size_t count,
                 char **error);

// Set the interface input `name`. While the instrument is behind, as when nothing calls
// `reuben_fill`, only the newest value of each is kept, and sent by a later call to this,
// `reuben_send` or `reuben_poll`. One refused that late is a warning event instead of false.
// It is the same input as `/<name>/in`: whichever was set or sent last is the value.
//
// # Safety
// As `reuben_send`.
bool reuben_set_parameter(struct ReubenControl *control,
                          const char *name,
                          struct ReubenArg value,
                          char **error);

// Take the oldest event not yet taken; false when there is none. Call it about ten times a
// second, until it is false: it also sends the parameters that waited. Once 256 wait, later ones
// are dropped, except for `REUBEN_EVENT_STOPPED`.
//
// With `ReubenConfig.watch` it also follows the instrument's files, so it reads them, and takes as
// long as `reuben_create` when they changed: call it away from the main thread. A change is played
// once the files have been left alone for 0.15 s. What the host set or sent stays, except to an
// input whose type or default was changed: see `reuben_was_reset`. A value that still waits then,
// as one set while nothing calls `reuben_fill` does, is played by the new version.
//
// # Safety
// `control` is NULL or live; `out` is writable.
bool reuben_poll(struct ReubenControl *control, struct ReubenEvent *out);

// Whether a reload put the interface input `name` back to its default, and it has been neither set
// nor sent to since. A host that keeps what it set, to set it on another instance, forgets it then.
//
// # Safety
// `control` is NULL or live; `name` is NULL or NUL-terminated.
bool reuben_was_reset(struct ReubenControl *control, const char *name);

// # Safety
// `control` is NULL or live; `out` is writable.
void reuben_stats(struct ReubenControl *control, struct ReubenStats *out);

// The interface of the instrument at `source`, as a JSON object whose `inputs` each have a `name`,
// a `kind` and, where they apply, a `default`, `min`, `max` and `variants`. `*json` is for
// `reuben_string_free`. False if it does not load.
//
// # Safety
// As `reuben_create`.
bool reuben_describe(const struct ReubenConfig *config,
                     const char *source,
                     char **json,
                     char **error);

// Render the next `frames` frames into `interleaved_stereo`, left then right. For the audio
// thread: it allocates, frees and locks nothing, but for the one call that panics.
//
// # Safety
// `render` is NULL or live, and used by no other thread; `interleaved_stereo` holds `frames * 2`
// floats.
void reuben_fill(struct ReubenRender *render, float *interleaved_stereo, size_t frames);

// Free the control handle, before or after the render handle. NULL is let by.
//
// # Safety
// `control` is NULL or live, no other call on it is running, and it is not used again.
void reuben_control_free(struct ReubenControl *control);

// Free the render handle once nothing plays it, and not on the audio thread. NULL is let by.
//
// # Safety
// `render` is NULL or live, no other call on it is running, and it is not used again.
void reuben_render_free(struct ReubenRender *render);

// Free a string this library handed out. NULL is let by.
//
// # Safety
// `string` is NULL or came from this library, and is not used again.
void reuben_string_free(char *string);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* REUBEN_H */
