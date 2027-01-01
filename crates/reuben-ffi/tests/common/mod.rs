//! A host in memory: a [`Project`] of files behind the C callbacks, and an [`Instance`] that calls
//! the C functions.
#![allow(dead_code)] // not every test binary calls every helper.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use reuben_api::render::AudioSample;
use reuben_ffi::*;

pub const RATE: f32 = 48_000.0;
pub const USER: &str = "res://reuben";
pub const LIBRARY: &str = "res://addons/reuben/library";

/// Called with each path read, before it is answered.
type OnRead = Box<dyn Fn(&str) + Send + Sync>;

/// Files by the path the host is asked for.
#[derive(Default)]
pub struct Project {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    pub asked: Mutex<Vec<String>>,
    pub on_read: Mutex<Option<Arc<OnRead>>>,
    /// The stamp every file has, in place of one that changes with it.
    pub one_stamp: Mutex<Option<u64>>,
}

impl Project {
    pub fn new(files: &[(&str, &str)]) -> Arc<Self> {
        let project = Arc::new(Self::default());
        for (path, text) in files {
            project.put(&format!("{USER}/{path}"), text.as_bytes());
        }
        project
    }

    /// The instruments this repository ships, as the addon's library.
    pub fn with_library(self: Arc<Self>) -> Arc<Self> {
        let root = repo_instruments();
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let parts: Vec<_> = (path.strip_prefix(&root).unwrap().iter())
                    .map(|part| part.to_str().unwrap())
                    .collect();
                let bytes = std::fs::read(&path).unwrap();
                self.put(&format!("{LIBRARY}/{}", parts.join("/")), &bytes);
            }
        }
        self
    }

    pub fn put(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), bytes.to_vec());
    }

    pub fn save(&self, path: &str, text: &str) {
        self.put(&format!("{USER}/{path}"), text.as_bytes());
    }

    pub fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(&format!("{USER}/{path}"));
    }

    fn get(&self, path: &str) -> Option<Vec<u8>> {
        self.asked.lock().unwrap().push(path.to_string());
        self.files.lock().unwrap().get(path).cloned()
    }
}

pub fn repo_instruments() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments")
}

unsafe fn project<'a>(ctx: *mut c_void, path: *const c_char) -> (&'a Project, &'a str) {
    (
        &*ctx.cast::<Project>(),
        CStr::from_ptr(path).to_str().unwrap(),
    )
}

unsafe extern "C" fn read(
    ctx: *mut c_void,
    path: *const c_char,
    emit: ReubenEmit,
    sink: *mut c_void,
) -> bool {
    let (project, path) = project(ctx, path);
    let hook = project.on_read.lock().unwrap().clone();
    if let Some(hook) = hook {
        hook(path);
    }
    let Some(bytes) = project.get(path) else {
        return false;
    };
    // In pieces, as a host that reads through a buffer hands them over.
    for piece in bytes.chunks(1000) {
        emit(sink, piece.as_ptr(), piece.len());
    }
    true
}

unsafe extern "C" fn exists(ctx: *mut c_void, path: *const c_char) -> bool {
    let (project, path) = project(ctx, path);
    project.get(path).is_some()
}

unsafe extern "C" fn stamp(ctx: *mut c_void, path: *const c_char) -> u64 {
    let (project, path) = project(ctx, path);
    let bytes = project.get(path).unwrap_or_default();
    if let Some(stamp) = *project.one_stamp.lock().unwrap() {
        return stamp;
    }
    (bytes.iter()).fold(bytes.len() as u64, |h, b| {
        h.wrapping_mul(31).wrapping_add(u64::from(*b))
    })
}

/// `f` with a config over `project`.
pub fn with_config<T>(project: &Project, f: impl FnOnce(&mut ReubenConfig) -> T) -> T {
    let (user, library) = (CString::new(USER).unwrap(), CString::new(LIBRARY).unwrap());
    let mut config = ReubenConfig {
        files: ReubenFiles {
            ctx: std::ptr::from_ref(project).cast_mut().cast(),
            read: Some(read),
            exists: Some(exists),
            stamp: Some(stamp),
        },
        instruments_dir: user.as_ptr(),
        library_dir: library.as_ptr(),
        sample_rate: RATE,
        block_size: 0,
        watch: false,
    };
    f(&mut config)
}

/// The text at `message`, which is freed.
pub fn take(message: *mut c_char) -> String {
    assert!(!message.is_null());
    unsafe {
        let text = CStr::from_ptr(message).to_str().unwrap().to_string();
        reuben_string_free(message);
        text
    }
}

fn answer(ok: bool, error: *mut c_char) -> Result<(), String> {
    match ok {
        true => {
            assert!(error.is_null());
            Ok(())
        }
        false => Err(take(error)),
    }
}

#[derive(Clone, Copy)]
pub enum Value<'a> {
    Int(i32),
    Float(f32),
    Text(&'a str),
}

impl Value<'_> {
    /// `f` with this as the C argument.
    fn with<T>(self, f: impl FnOnce(ReubenArg) -> T) -> T {
        let text = match self {
            Value::Text(text) => CString::new(text).unwrap(),
            _ => CString::default(),
        };
        let (kind, i, v) = match self {
            Value::Int(i) => (REUBEN_ARG_INT, i, 0.0),
            Value::Float(v) => (REUBEN_ARG_FLOAT, 0, v),
            Value::Text(_) => (REUBEN_ARG_STRING, 0, 0.0),
        };
        f(ReubenArg {
            kind,
            i,
            f: v,
            s: text.as_ptr(),
        })
    }
}

/// Both handles over one project, freed together.
pub struct Instance {
    pub control: *mut ReubenControl,
    pub render: *mut ReubenRender,
    /// Outlives the handles, whose callbacks reach it.
    pub project: Arc<Project>,
}

/// The control handle alone, which any thread may use.
#[derive(Clone, Copy)]
pub struct Shared(pub *mut ReubenControl);
// SAFETY: the C contract: `ReubenControl` is safe to share.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    pub fn send(self, address: &str, values: &[Value]) -> Result<(), String> {
        fn collect(values: &[Value], args: &mut Vec<ReubenArg>, f: &mut dyn FnMut(&[ReubenArg])) {
            match values {
                [] => f(args),
                [first, rest @ ..] => first.with(|arg| {
                    args.push(arg);
                    collect(rest, args, f);
                }),
            }
        }
        let address = CString::new(address).unwrap();
        let mut result = Ok(());
        collect(values, &mut Vec::new(), &mut |args| {
            let mut error = null_mut();
            let ok = unsafe {
                reuben_send(
                    self.0,
                    address.as_ptr(),
                    args.as_ptr(),
                    args.len(),
                    &mut error,
                )
            };
            result = answer(ok, error);
        });
        result
    }

    /// Every event waiting, as its kind and message.
    pub fn events(self) -> Vec<(u8, String)> {
        let mut events = Vec::new();
        let mut event = ReubenEvent {
            kind: 0,
            message: null_mut(),
        };
        while unsafe { reuben_poll(self.0, &mut event) } {
            events.push((event.kind, take(event.message)));
        }
        events
    }
}

impl Instance {
    pub fn create(project: &Arc<Project>, source: &str) -> Self {
        Self::try_create(project, source, |_| ()).unwrap()
    }

    pub fn try_create(
        project: &Arc<Project>,
        source: &str,
        change: impl FnOnce(&mut ReubenConfig),
    ) -> Result<Self, String> {
        let source = CString::new(source).unwrap();
        let (mut control, mut render, mut error) = (null_mut(), null_mut(), null_mut());
        let ok = with_config(project, |config| {
            change(config);
            unsafe {
                reuben_create(
                    config,
                    source.as_ptr(),
                    &mut control,
                    &mut render,
                    &mut error,
                )
            }
        });
        assert_eq!(ok, !control.is_null() && !render.is_null());
        answer(ok, error)?;
        Ok(Self {
            control,
            render,
            project: Arc::clone(project),
        })
    }

    pub fn shared(&self) -> Shared {
        Shared(self.control)
    }

    pub fn send(&self, address: &str, values: &[Value]) -> Result<(), String> {
        self.shared().send(address, values)
    }

    pub fn set(&self, name: &str, value: Value) -> Result<(), String> {
        let name = CString::new(name).unwrap();
        value.with(|value| {
            let mut error = null_mut();
            let ok =
                unsafe { reuben_set_parameter(self.control, name.as_ptr(), value, &mut error) };
            answer(ok, error)
        })
    }

    /// Every event waiting, as its kind and message.
    pub fn events(&self) -> Vec<(u8, String)> {
        self.shared().events()
    }

    pub fn stats(&self) -> ReubenStats {
        let mut stats = ReubenStats::default();
        unsafe { reuben_stats(self.control, &mut stats) };
        stats
    }

    pub fn fill(&self, frames: usize) -> Vec<AudioSample> {
        let mut out = vec![f32::NAN; frames * 2];
        self.fill_into(&mut out);
        out
    }

    pub fn fill_into(&self, out: &mut [AudioSample]) {
        unsafe { reuben_fill(self.render, out.as_mut_ptr(), out.len() / 2) };
    }

    /// What the left channel settles at.
    pub fn level(&self) -> f32 {
        self.fill(4_096);
        self.fill(256)[510]
    }

    pub fn reload(&self) {
        unsafe { (*self.control).reload() };
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            reuben_render_free(self.render);
            reuben_control_free(self.control);
        }
    }
}

pub fn describe(project: &Project, source: &str) -> Result<String, String> {
    let source = CString::new(source).unwrap();
    let (mut json, mut error) = (null_mut(), null_mut());
    let ok = with_config(project, |config| unsafe {
        reuben_describe(config, source.as_ptr(), &mut json, &mut error)
    });
    answer(ok, error)?;
    Ok(take(json))
}

pub const NO_TEXT: *const c_char = null();
