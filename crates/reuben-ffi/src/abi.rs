use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use reuben_api::engine::ControlArg;

use crate::control::{self, panic_message, Config, Control, EventKind};
use crate::files::{Callbacks, Folders};
use crate::render::{Render, CHANNELS};

/// Compare with `reuben_abi_version()` before calling anything else.
pub const REUBEN_ABI_VERSION: u32 = 1;

/// `ReubenArg.kind`: the value is `i`.
pub const REUBEN_ARG_INT: u8 = 0;
/// `ReubenArg.kind`: the value is `f`, which must be finite.
pub const REUBEN_ARG_FLOAT: u8 = 1;
/// `ReubenArg.kind`: the value is `s`, NUL-terminated UTF-8, read only during the call.
pub const REUBEN_ARG_STRING: u8 = 2;

/// `ReubenEvent.kind`: a change to the instrument's files now plays.
pub const REUBEN_EVENT_RELOADED: u8 = 0;
/// `ReubenEvent.kind`: the instrument does not load, or cannot play here. What played before plays
/// on; silence, if nothing did.
pub const REUBEN_EVENT_FAILED: u8 = 1;
/// `ReubenEvent.kind`: it plays, but not all of it as written or as asked.
pub const REUBEN_EVENT_WARNING: u8 = 2;
/// `ReubenEvent.kind`: reuben panicked while rendering. The instance is silent for good.
pub const REUBEN_EVENT_STOPPED: u8 = 3;

/// Builds an instrument and controls it. Any thread but the audio thread may use it, several at
/// once.
pub struct ReubenControl {
    control: Control,
    /// A test's time, in place of the real one.
    clock: Mutex<Option<Instant>>,
}

/// Renders the same instrument. One thread at a time may use it.
pub struct ReubenRender(Render);

// A raw handle carries neither promise to the host, so they are held here.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    const fn moved<T: Send>() {}
    shared::<ReubenControl>();
    moved::<Render>();
};

/// Takes the next `len` bytes of the file being read. Call it only during `read`, on its thread.
pub type ReubenEmit = unsafe extern "C" fn(sink: *mut c_void, bytes: *const u8, len: usize);

pub(crate) type ReadFile = unsafe extern "C" fn(
    ctx: *mut c_void,
    path: *const c_char,
    emit: ReubenEmit,
    sink: *mut c_void,
) -> bool;
pub(crate) type FileExists = unsafe extern "C" fn(ctx: *mut c_void, path: *const c_char) -> bool;
pub(crate) type FileStamp = unsafe extern "C" fn(ctx: *mut c_void, path: *const c_char) -> u64;

/// How the host's files are read. Called from any thread that calls in with a `ReubenConfig` or a
/// `ReubenControl`, several at once, never the audio thread. `path` is a configured folder, `/`,
/// and a path within it. None may be NULL, throw, or call back into reuben. `ctx` must outlive
/// every `ReubenControl` created with it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReubenFiles {
    pub ctx: *mut c_void,
    /// Hand the whole file to `emit`, in any number of pieces, with the given `sink`; false if it
    /// cannot be read.
    pub read: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            path: *const c_char,
            emit: ReubenEmit,
            sink: *mut c_void,
        ) -> bool,
    >,
    /// Whether there is a file at `path`.
    pub exists: Option<unsafe extern "C" fn(ctx: *mut c_void, path: *const c_char) -> bool>,
    /// A value that changes when the file does, such as its modification time and size; 0 if unknown.
    pub stamp: Option<unsafe extern "C" fn(ctx: *mut c_void, path: *const c_char) -> u64>,
}

/// Read only during the call it is passed to, except for `files`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReubenConfig {
    pub files: ReubenFiles,
    /// The folder a `source` is relative to, such as `res://reuben`.
    pub instruments_dir: *const c_char,
    /// The built-in library, searched for what is not in `instruments_dir`.
    pub library_dir: *const c_char,
    /// The rate `reuben_fill` is played at, in Hz.
    pub sample_rate: f32,
    /// Frames rendered at a time, whatever `reuben_fill` is asked for. At most 10 ms of them, which
    /// is 480 at 48 kHz. 0 for 256, or the most if that is less.
    pub block_size: u32,
    /// Play changes to the instrument's files as they are saved. `reuben_poll` looks for them: it
    /// reads every document the instrument reaches each time, and `stamp` of every sample.
    pub watch: bool,
}

/// One value of a message, as `kind` says: a `REUBEN_ARG_*`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReubenArg {
    pub kind: u8,
    pub i: i32,
    pub f: f32,
    pub s: *const c_char,
}

/// Something to log: `kind` is a `REUBEN_EVENT_*`, and `message` is for `reuben_string_free`.
#[repr(C)]
pub struct ReubenEvent {
    pub kind: u8,
    pub message: *mut c_char,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReubenStats {
    /// The share of its time `reuben_fill` uses, averaged over about 0.3 s: 1 is all of it.
    pub load_avg: f32,
    /// The highest share of one call, falling back over about 2 s.
    pub load_peak: f32,
    /// Messages that did not reach the instrument after being accepted, since the instance was
    /// created. Each is also in a warning event, unless it is a parameter that was sent again.
    pub dropped_messages: u64,
}

const DEFAULT_BLOCK: u32 = 256;
/// A reload fades the old Engine out over a hundredth of a second and then lets it go. A longer
/// block could still be playing by then, taking what was sent meanwhile with it unplayed.
const BLOCKS_PER_SECOND: f32 = 100.0;

impl ReubenControl {
    /// Load the instrument again from its files, as following them will.
    #[doc(hidden)]
    pub fn reload(&self) {
        let _ = self.control.reload();
    }

    /// What `reuben_poll` takes the time to be from now on.
    #[doc(hidden)]
    pub fn set_clock(&self, now: Instant) {
        *self.clock.lock().unwrap() = Some(now);
    }

    fn now(&self) -> Instant {
        let clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
        clock.unwrap_or_else(Instant::now)
    }
}

impl ReubenRender {
    #[doc(hidden)]
    pub fn panic_on_next_fill(&mut self) {
        self.0.panic_on_next_fill();
    }
}

/// `text` for C, to be freed by `reuben_string_free`.
fn owned(text: String) -> *mut c_char {
    let text = CString::new(text.replace('\0', "\u{fffd}"));
    text.map_or(null_mut(), CString::into_raw)
}

/// Run `f`, storing why it failed in `error`. A panic is a failure.
///
/// # Safety
/// `error` is NULL or writable.
unsafe fn report(error: *mut *mut c_char, f: impl FnOnce() -> Result<(), String>) -> bool {
    let result = catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|panic| Err(format!("reuben panicked: {}", panic_message(&*panic))));
    let (ok, why) = match result {
        Ok(()) => (true, null_mut()),
        Err(_) if error.is_null() => (false, null_mut()),
        Err(why) => (false, owned(why)),
    };
    if !error.is_null() {
        // SAFETY: not NULL, and the caller's promise.
        unsafe { *error = why };
    }
    ok
}

/// # Safety
/// `text` is NULL or NUL-terminated, and stays so for `'a`.
unsafe fn text<'a>(text: *const c_char, what: &str) -> Result<&'a str, String> {
    if text.is_null() {
        return Err(format!("{what} is NULL"));
    }
    // SAFETY: not NULL, and the caller's promise.
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .map_err(|_| format!("{what} is not UTF-8"))
}

/// # Safety
/// As [`text`].
unsafe fn named<'a>(source: *const c_char) -> Result<&'a str, String> {
    // SAFETY: the caller's promise.
    match unsafe { text(source, "the source") }? {
        "" => Err("no instrument is named".to_string()),
        source => Ok(source),
    }
}

/// # Safety
/// `config` is NULL or points at a `ReubenConfig` whose strings are NUL-terminated.
unsafe fn checked(config: *const ReubenConfig) -> Result<Config, String> {
    // SAFETY: the caller's promise, here and for the strings below.
    let config = unsafe { config.as_ref() }.ok_or("the config is NULL")?;
    let files = config.files;
    let (Some(read), Some(exists), Some(stamp)) = (files.read, files.exists, files.stamp) else {
        return Err("a file callback is NULL".to_string());
    };
    let rate = config.sample_rate;
    if !(1_000.0..=1_000_000.0).contains(&rate) {
        return Err(format!("the sample rate is {rate} Hz"));
    }
    let longest = (rate / BLOCKS_PER_SECOND) as u32;
    let block_size = match config.block_size {
        0 => DEFAULT_BLOCK.min(longest),
        size if size <= longest => size,
        size => {
            return Err(format!(
                "the block size is {size}, and at {rate} Hz it can be at most {longest}"
            ))
        }
    };
    Ok(Config {
        folders: Folders {
            callbacks: Callbacks {
                ctx: files.ctx,
                read,
                exists,
                stamp,
            },
            instruments: unsafe { text(config.instruments_dir, "instruments_dir") }?.to_string(),
            library: unsafe { text(config.library_dir, "library_dir") }?.to_string(),
        },
        sample_rate: rate,
        block_size: block_size as usize,
        watch: config.watch,
    })
}

/// # Safety
/// A string's `s` is NULL or NUL-terminated.
unsafe fn value(arg: &ReubenArg) -> Result<ControlArg, String> {
    match arg.kind {
        REUBEN_ARG_INT => Ok(ControlArg::I32(arg.i)),
        REUBEN_ARG_FLOAT if arg.f.is_finite() => Ok(ControlArg::F32(arg.f)),
        REUBEN_ARG_FLOAT => Err(format!("{} is not a finite number", arg.f)),
        // SAFETY: the caller's promise.
        REUBEN_ARG_STRING => Ok(ControlArg::Str(
            unsafe { text(arg.s, "a string value") }?.to_string(),
        )),
        kind => Err(format!("{kind} is not a kind of value")),
    }
}

/// The version this library was built with: compare it with `REUBEN_ABI_VERSION`.
#[no_mangle]
pub extern "C" fn reuben_abi_version() -> u32 {
    REUBEN_ABI_VERSION
}

/// Build the instrument at `source`, a path within `instruments_dir`. It reads files and takes a
/// while, so call it away from the main thread.
///
/// An instrument that does not load is not a failure: both handles are made, it is silent, and the
/// first event says why. False means a bad argument: no handle is made, and `*error` says why, for
/// `reuben_string_free`. `error` may be NULL, here and everywhere.
///
/// # Safety
/// Every pointer is valid, and every string NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn reuben_create(
    config: *const ReubenConfig,
    source: *const c_char,
    control: *mut *mut ReubenControl,
    render: *mut *mut ReubenRender,
    error: *mut *mut c_char,
) -> bool {
    // SAFETY: the function's contract, throughout.
    unsafe {
        report(error, || {
            if control.is_null() || render.is_null() {
                return Err("nowhere to put the handles".to_string());
            }
            *control = null_mut();
            *render = null_mut();
            let (c, r) = control::create(checked(config)?, named(source)?)?;
            *control = Box::into_raw(Box::new(ReubenControl {
                control: c,
                clock: Mutex::new(None),
            }));
            *render = Box::into_raw(Box::new(ReubenRender(r)));
            Ok(())
        })
    }
}

/// Queue a message of `count` values for the input at `address`, such as `/melody/in`. Messages
/// are played in the order they are sent. It never waits for a reload.
///
/// False if it will not be played: the instrument does not load or has no such input, the values do not fit it, or
/// 256 messages already wait, as they do while nothing calls `reuben_fill`.
///
/// # Safety
/// `control` is NULL or live; `args` points at `count` values; every string is NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn reuben_send(
    control: *mut ReubenControl,
    address: *const c_char,
    args: *const ReubenArg,
    count: usize,
    error: *mut *mut c_char,
) -> bool {
    // SAFETY: the function's contract, throughout.
    unsafe {
        report(error, || {
            let control = control.as_ref().ok_or("the control handle is NULL")?;
            let args = match count {
                0 => &[],
                _ if args.is_null() => return Err("the values are NULL".to_string()),
                _ => std::slice::from_raw_parts(args, count),
            };
            let address = text(address, "the address")?;
            let args = (args.iter().map(|arg| value(arg)))
                .collect::<Result<_, _>>()
                .map_err(|why| format!("{address}: {why}"))?;
            control.control.send(address, args)
        })
    }
}

/// Set the interface input `name`. While the instrument is behind, as when nothing calls
/// `reuben_fill`, only the newest value of each is kept, and sent by a later call to this,
/// `reuben_send` or `reuben_poll`. One refused that late is a warning event instead of false.
/// It is the same input as `/<name>/in`: whichever was set or sent last is the value.
///
/// # Safety
/// As `reuben_send`.
#[no_mangle]
pub unsafe extern "C" fn reuben_set_parameter(
    control: *mut ReubenControl,
    name: *const c_char,
    value: ReubenArg,
    error: *mut *mut c_char,
) -> bool {
    // SAFETY: the function's contract, throughout.
    unsafe {
        report(error, || {
            let control = control.as_ref().ok_or("the control handle is NULL")?;
            let name = text(name, "the name")?;
            let value = self::value(&value).map_err(|why| format!("{name}: {why}"))?;
            control.control.set_parameter(name, value)
        })
    }
}

/// Take the oldest event not yet taken; false when there is none. Call it about ten times a
/// second, until it is false: it also sends the parameters that waited. Once 256 wait, later ones
/// are dropped, except for `REUBEN_EVENT_STOPPED`.
///
/// With `ReubenConfig.watch` it also follows the instrument's files, so it reads them, and takes as
/// long as `reuben_create` when they changed: call it away from the main thread. A change is played
/// once the files have been left alone for 0.15 s. What the host set or sent stays, except to an
/// input whose type or default was changed: see `reuben_was_reset`. A value that still waits then,
/// as one set while nothing calls `reuben_fill` does, is played by the new version.
///
/// # Safety
/// `control` is NULL or live; `out` is writable.
#[no_mangle]
pub unsafe extern "C" fn reuben_poll(control: *mut ReubenControl, out: *mut ReubenEvent) -> bool {
    // SAFETY: the function's contract, throughout.
    unsafe {
        let (Some(control), false) = (control.as_ref(), out.is_null()) else {
            return false;
        };
        let Ok(Some(event)) =
            catch_unwind(AssertUnwindSafe(|| control.control.poll(control.now())))
        else {
            return false;
        };
        *out = ReubenEvent {
            kind: match event.kind {
                EventKind::Reloaded => REUBEN_EVENT_RELOADED,
                EventKind::Failed => REUBEN_EVENT_FAILED,
                EventKind::Warning => REUBEN_EVENT_WARNING,
                EventKind::Stopped => REUBEN_EVENT_STOPPED,
            },
            message: owned(event.message),
        };
        true
    }
}

/// Whether a reload put the interface input `name` back to its default, and it has been neither set
/// nor sent to since. A host that keeps what it set, to set it on another instance, forgets it then.
///
/// # Safety
/// `control` is NULL or live; `name` is NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn reuben_was_reset(
    control: *mut ReubenControl,
    name: *const c_char,
) -> bool {
    // SAFETY: the function's contract.
    let (control, name) = unsafe { (control.as_ref(), text(name, "the name")) };
    match (control, name) {
        (Some(control), Ok(name)) => control.control.was_reset(name),
        _ => false,
    }
}

/// # Safety
/// `control` is NULL or live; `out` is writable.
#[no_mangle]
pub unsafe extern "C" fn reuben_stats(control: *mut ReubenControl, out: *mut ReubenStats) {
    // SAFETY: the function's contract.
    unsafe {
        if let (Some(control), false) = (control.as_ref(), out.is_null()) {
            let (load_avg, load_peak, dropped_messages) = control.control.stats();
            *out = ReubenStats {
                load_avg,
                load_peak,
                dropped_messages,
            };
        }
    }
}

/// The interface of the instrument at `source`, as a JSON object whose `inputs` each have a `name`,
/// a `kind` and, where they apply, a `default`, `min`, `max` and `variants`. `*json` is for
/// `reuben_string_free`. False if it does not load.
///
/// # Safety
/// As `reuben_create`.
#[no_mangle]
pub unsafe extern "C" fn reuben_describe(
    config: *const ReubenConfig,
    source: *const c_char,
    json: *mut *mut c_char,
    error: *mut *mut c_char,
) -> bool {
    // SAFETY: the function's contract, throughout.
    unsafe {
        report(error, || {
            if json.is_null() {
                return Err("nowhere to put the JSON".to_string());
            }
            *json = null_mut();
            let boundary = control::describe(checked(config)?, named(source)?)?;
            *json = owned(serde_json::to_string(&boundary).map_err(|e| e.to_string())?);
            Ok(())
        })
    }
}

/// Render the next `frames` frames into `interleaved_stereo`, left then right. For the audio
/// thread: it allocates, frees and locks nothing, but for the one call that panics.
///
/// # Safety
/// `render` is NULL or live, and used by no other thread; `interleaved_stereo` holds `frames * 2`
/// floats.
#[no_mangle]
pub unsafe extern "C" fn reuben_fill(
    render: *mut ReubenRender,
    interleaved_stereo: *mut f32,
    frames: usize,
) {
    if interleaved_stereo.is_null() || frames == 0 {
        return;
    }
    // SAFETY: the function's contract, throughout.
    unsafe {
        let out = std::slice::from_raw_parts_mut(interleaved_stereo, frames * CHANNELS);
        match render.as_mut() {
            Some(render) => render.0.fill(out),
            None => out.fill(0.0),
        }
    }
}

/// Free the control handle, before or after the render handle. NULL is let by.
///
/// # Safety
/// `control` is NULL or live, no other call on it is running, and it is not used again.
#[no_mangle]
pub unsafe extern "C" fn reuben_control_free(control: *mut ReubenControl) {
    if !control.is_null() {
        // SAFETY: the function's contract.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(control) })));
    }
}

/// Free the render handle once nothing plays it, and not on the audio thread. NULL is let by.
///
/// # Safety
/// `render` is NULL or live, no other call on it is running, and it is not used again.
#[no_mangle]
pub unsafe extern "C" fn reuben_render_free(render: *mut ReubenRender) {
    if !render.is_null() {
        // SAFETY: the function's contract.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(render) })));
    }
}

/// Free a string this library handed out. NULL is let by.
///
/// # Safety
/// `string` is NULL or came from this library, and is not used again.
#[no_mangle]
pub unsafe extern "C" fn reuben_string_free(string: *mut c_char) {
    if !string.is_null() {
        // SAFETY: the function's contract.
        drop(unsafe { CString::from_raw(string) });
    }
}
