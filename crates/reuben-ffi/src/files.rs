//! The resource seam over the host's file callbacks.
//!
//! A source is keyed `/user/…` in the instruments folder and `/builtin/…` in the library, with `/`
//! between parts on every platform. The callbacks are only ever asked for a path in one of the two
//! folders: a key outside both is [`NotFound`](ResolveError::NotFound).

use std::ffi::{c_void, CString};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use reuben_api::resources::{ResolveError, Resources, SampleBuffer};
use reuben_api::sources::resolve;
use reuben_api::wav::decode_wav_bytes;

/// The host's callbacks, each checked to be there.
pub struct Callbacks {
    pub ctx: *mut c_void,
    pub read: crate::abi::ReadFile,
    pub exists: crate::abi::FileExists,
    pub stamp: crate::abi::FileStamp,
}

// SAFETY: the header requires the callbacks, and `ctx` with them, to be callable from any thread,
// several at once.
unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

/// Where the two folders are, in the host's own paths, and how to read them.
pub struct Folders {
    pub callbacks: Callbacks,
    pub instruments: String,
    pub library: String,
}

const INSTRUMENTS: &str = "/user";
const LIBRARY: &str = "/builtin";

/// The files one instrument reaches.
pub struct Files {
    folders: Arc<Folders>,
    /// The directory of the instrument, where its own references resolve first.
    base: PathBuf,
    /// Whether to answer a sample with its presence rather than its audio, for a read that reports
    /// the interface.
    check_only: bool,
}

/// `source` with `/` between its parts. A host may take `\` for a separator where this platform's
/// paths do not, and a `..` hidden behind one would climb out of the folders.
fn slashed(source: &str) -> String {
    source.replace('\\', "/")
}

/// The key of `source`, a path relative to the instruments folder.
pub fn instrument_key(source: &str) -> String {
    key(&resolve(
        &slashed(source),
        Path::new(INSTRUMENTS),
        &[],
        &|_| false,
    ))
}

/// `path` spelled with `/` on every platform.
fn key(path: &Path) -> String {
    let mut key = String::new();
    for part in path.components() {
        match part {
            Component::RootDir => {}
            other => {
                key.push('/');
                key.push_str(&other.as_os_str().to_string_lossy());
            }
        }
    }
    key
}

unsafe extern "C" fn append(sink: *mut c_void, bytes: *const u8, len: usize) {
    if sink.is_null() || bytes.is_null() || len == 0 {
        return;
    }
    // SAFETY: `sink` is the `Vec` that `Files::bytes` lends for the length of one read, and the
    // header requires `bytes` to point at `len` bytes.
    unsafe { (*sink.cast::<Vec<u8>>()).extend_from_slice(std::slice::from_raw_parts(bytes, len)) };
}

impl Files {
    /// The files of the instrument at `instrument`, a [key](instrument_key).
    pub fn new(folders: Arc<Folders>, instrument: &str) -> Self {
        let base = Path::new(instrument).parent();
        Self {
            folders,
            base: base.unwrap_or(Path::new(INSTRUMENTS)).to_path_buf(),
            check_only: false,
        }
    }

    pub fn check_only(mut self) -> Self {
        self.check_only = true;
        self
    }

    /// The host's path for the file at `key`, which must be in one of the folders.
    fn locate(&self, key: &str) -> Option<String> {
        let within = |root: &str| key.strip_prefix(root)?.strip_prefix('/');
        let (folder, rest) = within(INSTRUMENTS)
            .map(|rest| (&self.folders.instruments, rest))
            .or_else(|| within(LIBRARY).map(|rest| (&self.folders.library, rest)))?;
        let between = if folder.ends_with('/') { "" } else { "/" };
        Some(format!("{folder}{between}{rest}"))
    }

    fn located(&self, source: &str) -> Result<(String, CString), ResolveError> {
        let source = self.canonical(source, None);
        let path = self.locate(&source).ok_or_else(|| {
            ResolveError::NotFound(format!(
                "{source} is outside the instruments folder and the library"
            ))
        })?;
        match CString::new(path.as_str()) {
            Ok(c_path) => Ok((path, c_path)),
            Err(_) => Err(ResolveError::NotFound(format!("{path:?}"))),
        }
    }

    fn exists(&self, path: &Path) -> bool {
        let Some(path) = self.locate(&key(path)) else {
            return false;
        };
        let callbacks = &self.folders.callbacks;
        // SAFETY: the header's contract for `exists`; the path is NUL-terminated.
        CString::new(path)
            .is_ok_and(|path| unsafe { (callbacks.exists)(callbacks.ctx, path.as_ptr()) })
    }

    /// The bytes of `source`, and the host's path for it.
    fn bytes(&self, source: &str) -> Result<(String, Vec<u8>), ResolveError> {
        let (path, c_path) = self.located(source)?;
        let callbacks = &self.folders.callbacks;
        let mut bytes = Vec::<u8>::new();
        // SAFETY: the header's contract for `read`: `emit` is called only during it, on this
        // thread, with the sink it was handed.
        let read = unsafe {
            (callbacks.read)(
                callbacks.ctx,
                c_path.as_ptr(),
                append,
                (&raw mut bytes).cast(),
            )
        };
        match read {
            true => Ok((path, bytes)),
            false => Err(ResolveError::NotFound(path)),
        }
    }

    /// Whether [`state`](Self::state) answers the host's stamp for the file at `key`. Every other
    /// file is small enough to read each time.
    pub fn is_stamped(key: &str) -> bool {
        (key.rsplit_once('.')).is_some_and(|(_, kind)| kind.eq_ignore_ascii_case("wav"))
    }

    /// A value that changes when the file at `key` does, or `None` if it cannot be read.
    pub fn state(&self, key: &str) -> Option<u64> {
        if Self::is_stamped(key) {
            self.check_samples(key).ok()?;
            return Some(self.sample_stamp(key));
        }
        let (_, bytes) = self.bytes(key).ok()?;
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(hasher.finish())
    }
}

impl Resources for Files {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        if self.check_only {
            return self.check_samples(source).map(|()| SampleBuffer::empty());
        }
        let (path, bytes) = self.bytes(source)?;
        decode_wav_bytes(&bytes).map_err(|e| match e {
            ResolveError::Decode(why) => ResolveError::Decode(format!("{path}: {why}")),
            other => other,
        })
    }

    fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
        let (path, c_path) = self.located(source)?;
        let callbacks = &self.folders.callbacks;
        // SAFETY: as in `exists`.
        match unsafe { (callbacks.exists)(callbacks.ctx, c_path.as_ptr()) } {
            true => Ok(()),
            false => Err(ResolveError::NotFound(path)),
        }
    }

    fn sample_stamp(&self, source: &str) -> u64 {
        let Ok((_, path)) = self.located(source) else {
            return 0;
        };
        let callbacks = &self.folders.callbacks;
        // SAFETY: as in `exists`.
        unsafe { (callbacks.stamp)(callbacks.ctx, path.as_ptr()) }
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        let (path, bytes) = self.bytes(source)?;
        String::from_utf8(bytes)
            .map_err(|_| ResolveError::Decode(format!("{path}: it is not UTF-8 text")))
    }

    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.bytes(source).map(|(_, bytes)| bytes)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        let base = referrer
            .and_then(|referrer| Path::new(referrer).parent())
            .unwrap_or(&self.base);
        let roots = [INSTRUMENTS, LIBRARY].map(PathBuf::from);
        key(&resolve(&slashed(source), base, &roots, &|path| {
            self.exists(path)
        }))
    }
}
