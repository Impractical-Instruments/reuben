//! The control half: build an instrument, send to it, and report what happened to it.
//!
//! No lock spans a reload and a send. A reload holds the Coordinator's, which a send never takes;
//! a send and a parameter share [`Outbox`]'s, which a reload takes only once it is done.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use reuben_api::authoring::{describe_boundary, Boundary, DescribeBoundary, Diag, DocumentHistory};
use reuben_api::engine::ingress::{ring_pair, ControlProducer, Inbound, CONTROL_RING_BATCHES};
use reuben_api::engine::{
    dispatch_request, install_initial, ChannelState, ControlArg, ControlMessage, DiagnosticsReport,
    EngineHost, Event as ChannelEvent, IngressClosed, LoadMeter, LoadWarning, PreparedMessage,
    Request, Response, SwapInFlight, SILENCE,
};
use reuben_api::render::AudioConfig;
use reuben_api::resources::Resources;
use reuben_api::staged::Staged;

use crate::files::{instrument_key, Files, Folders};
use crate::render::{Render, CHANNELS};
use crate::watch::Watch;

/// Batches outstanding past which a parameter waits here, where a newer value replaces it, rather
/// than joining the queue.
const PARAMETER_BATCHES: usize = 8;

/// The same for a parameter never sent before, which takes one place each: what a game sets before
/// the first fill is in the first block, up to this many of them.
const FIRST_PARAMETER_BATCHES: usize = CONTROL_RING_BATCHES / 2;

/// Events kept for a host that does not poll; later ones are dropped.
const MAX_EVENTS: usize = 256;

pub struct Config {
    pub folders: Folders,
    pub sample_rate: f32,
    pub block_size: usize,
    pub watch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Reloaded,
    Failed,
    Warning,
    Stopped,
}

pub struct Event {
    pub kind: EventKind,
    pub message: String,
}

/// What both halves reach.
#[derive(Default)]
pub struct Shared {
    /// The audio thread never touches these.
    events: Mutex<VecDeque<Event>>,
    pub load: LoadMeter,
    pub dropped: AtomicU64,
    /// Those of `dropped` that [`Outbox::stale`] does not name, until a poll reports them.
    pub unplayed: AtomicU64,
    pub fills: AtomicU64,
    /// What a panic in a fill said. The instrument is silent from then on.
    pub panicked: OnceLock<String>,
}

impl Shared {
    fn report(&self, kind: EventKind, message: String) {
        let mut events = lock(&self.events);
        // Nothing follows a stop, so it is kept however many wait.
        if events.len() < MAX_EVENTS || kind == EventKind::Stopped {
            events.push_back(Event { kind, message });
        }
    }

    /// What a panic left: nothing that is played again.
    fn stopped(&self) -> Option<String> {
        let why = self.panicked.get()?;
        Some(format!("the instrument stopped: reuben panicked: {why}"))
    }

    fn warn_of_inputs(&self, source: &str, input_channels: usize) {
        if input_channels > 0 {
            self.report(
                EventKind::Warning,
                format!("{source}: it takes audio input, which is not supported here, so its audio inputs play at their defaults"),
            );
        }
    }
}

/// A panic under one of this crate's own locks leaves nothing half-written in it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn panic_message(panic: &(dyn Any + Send)) -> String {
    let text = (panic.downcast_ref::<&str>().copied())
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    text.unwrap_or("with no message").to_string()
}

/// The seam [`ChannelState`] serves through.
struct Host {
    source: String,
    /// The store's key for `source`.
    key: String,
    producer: Mutex<ControlProducer>,
    shared: Arc<Shared>,
    /// What the last load warned of.
    warned: Mutex<Vec<String>>,
    /// Batches ever handed to the render side.
    pushed: AtomicU64,
    /// How many of those it had taken when the last reload was committed. The rest, and every later
    /// one, it takes only once it plays the new version.
    taken_at_commit: AtomicU64,
}

impl Host {
    /// Batches the render side has not handed back.
    fn outstanding(&self, stale: &mut Vec<String>) -> usize {
        let mut producer = lock(&self.producer);
        stale.extend(producer.take_dropped());
        producer.outstanding()
    }

    /// Report those of a load's `warnings` that the one before did not have.
    fn warn_of_load(&self, warnings: &[LoadWarning]) {
        let warnings: Vec<_> = warnings.iter().map(LoadWarning::to_string).collect();
        let before = std::mem::replace(&mut *lock(&self.warned), warnings.clone());
        for warning in warnings.iter().filter(|warning| !before.contains(warning)) {
            self.shared
                .report(EventKind::Warning, format!("{}: {warning}", self.source));
        }
    }
}

impl EngineHost for Host {
    fn document_origin(&self, path: &str) -> String {
        match path == self.source {
            true => self.key.clone(),
            false => path.to_string(),
        }
    }

    fn accepts(&self, channels: usize, _input_channels: usize) -> Result<(), String> {
        match channels == CHANNELS {
            true => Ok(()),
            false => Err(format!(
                "it has {channels} output channels, and at most {CHANNELS} can play here"
            )),
        }
    }

    fn deliver_control(&self, messages: Vec<PreparedMessage>) -> Result<(), IngressClosed> {
        let mut producer = lock(&self.producer);
        if producer.is_closed() {
            return Err(IngressClosed);
        }
        let mut batch = producer.batch();
        batch.extend(messages.into_iter().map(|m| Inbound {
            against: m.against,
            ..Inbound::new(m.address, m.args)
        }));
        // Room was checked under the `Outbox` lock, which every caller holds.
        let _ = producer.push(batch);
        self.pushed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn diagnostics(&self) -> DiagnosticsReport {
        DiagnosticsReport::default()
    }

    fn publish_render_config(&self, _logical: usize, input_channels: usize) -> Vec<Diag> {
        self.shared.warn_of_inputs(&self.source, input_channels);
        Vec::new()
    }

    fn reload_warned(&self, warnings: &[LoadWarning]) {
        {
            let mut producer = lock(&self.producer);
            producer.reclaim();
            let taken = self.pushed.load(Ordering::Relaxed) - producer.outstanding() as u64;
            self.taken_at_commit.store(taken, Ordering::Relaxed);
        }
        self.warn_of_load(warnings);
    }

    /// Gives up at once where nothing has been played yet, and soon after the host stops asking for
    /// audio, as a paused one does: the next reload takes the retired Engine home.
    fn retire_poll(&self) -> Box<dyn FnMut() -> bool + Send + '_> {
        const POLL: Duration = Duration::from_millis(2);
        const STOPPED: Duration = Duration::from_millis(100);
        const MOST: Duration = Duration::from_millis(500);
        let start = Instant::now();
        let mut last = (self.shared.fills.load(Ordering::Relaxed), start);
        if last.0 == 0 {
            return Box::new(|| true);
        }
        Box::new(move || {
            std::thread::sleep(POLL);
            let (fills, now) = (self.shared.fills.load(Ordering::Relaxed), Instant::now());
            if fills != last.0 {
                last = (fills, now);
            }
            now - start > MOST || now - last.1 > STOPPED
        })
    }
}

/// The newest value the host set for one interface input.
struct Parameter {
    value: ControlArg,
    /// `Some` while it has yet to be sent: when it began to wait, so those waiting longest go
    /// first and none is starved by the others being set again.
    waiting: Option<u64>,
    sent: bool,
}

#[derive(Default)]
struct Outbox {
    parameters: BTreeMap<String, Parameter>,
    /// The next [`Parameter::waiting`].
    next: u64,
    /// Nothing plays, because the instrument does not load. Parameters wait for it to.
    silent: bool,
    /// Addresses of messages the render side dropped, as their text was compiled for an Engine a
    /// swap had since replaced.
    stale: Vec<String>,
    /// Inputs whose value the last reloads put back to a default, and that got none since.
    reset: BTreeSet<String>,
    /// How many batches had been [pushed](Host::pushed) with the newest value of each input.
    given: BTreeMap<String, u64>,
}

fn parameter_address(name: &str) -> String {
    format!("/{name}/in")
}

/// The parameter [`parameter_address`] answers `address` for.
fn parameter_name(address: &str) -> Option<&str> {
    address.strip_prefix('/')?.strip_suffix("/in")
}

pub struct Control {
    state: ChannelState,
    host: Arc<Host>,
    shared: Arc<Shared>,
    outbox: Mutex<Outbox>,
    told_stopped: AtomicBool,
    /// `None` for an instance that does not follow its files. Held while they are read.
    watch: Option<Mutex<Watch>>,
}

/// Build the instrument at `source`, a path relative to the instruments folder.
///
/// One that does not load, or that this host cannot play, is no error: nothing plays, the reason is
/// an event, and a [`reload`](Control::reload) after it is mended starts it.
pub fn create(config: Config, source: &str) -> Result<(Control, Render), String> {
    let audio = AudioConfig::new(config.sample_rate, config.block_size).without_outbound();
    let key = instrument_key(source);
    let folders = Arc::new(config.folders);
    let watch = (config.watch).then(|| Watch::new(Files::new(Arc::clone(&folders), &key)));
    let files: Box<dyn Resources + Send + Sync> = Box::new(Files::new(folders, &key));
    let staged = Staged::new(files);
    let store = Arc::new(DocumentHistory::new(staged.clone()));

    // Installed directly where it can be, rather than swapped in over silence, so a value sent
    // before the first fill is in the first block.
    let log = staged.record_reads();
    let built = (staged.read_text(&key).ok())
        .and_then(|text| install_initial(&text, staged.clone(), audio).ok())
        .filter(|(_, side, _)| side.engine.channels() == CHANNELS);
    let reads = log.finish();

    let shared = Arc::new(Shared::default());
    let (producer, ring) = ring_pair(Arc::default());
    let host = Arc::new(Host {
        source: source.to_string(),
        key,
        producer: Mutex::new(producer),
        shared: Arc::clone(&shared),
        warned: Mutex::default(),
        pushed: AtomicU64::new(0),
        taken_at_commit: AtomicU64::new(0),
    });
    let seam = Arc::clone(&host) as Arc<dyn EngineHost>;
    let silent = built.is_none();
    let (state, side) = match built {
        Some((coordinator, side, warnings)) => {
            host.warn_of_load(&warnings);
            shared.warn_of_inputs(source, side.engine.input_channels());
            let state = ChannelState::new(coordinator, seam, store)
                .with_installed_source(Some(source.to_string()))
                .with_installed_reads(reads);
            (state, side)
        }
        None => {
            let (coordinator, side, _) =
                install_initial(SILENCE, staged, audio).map_err(|e| e.to_string())?;
            let state = ChannelState::new(coordinator, seam, store)
                .with_nothing_open()
                .with_installed_source(Some(source.to_string()));
            (state, side)
        }
    };
    let control = Control {
        state,
        host,
        shared: Arc::clone(&shared),
        outbox: Mutex::new(Outbox {
            silent,
            ..Outbox::default()
        }),
        told_stopped: AtomicBool::new(false),
        watch: watch.map(Mutex::new),
    };
    if silent {
        // Says why, and remembers that it did.
        let _ = control.reload();
    }
    Ok((control, Render::new(side, ring, shared)))
}

/// The interface of the instrument at `source`, built without playing it.
pub fn describe(config: Config, source: &str) -> Result<Boundary, String> {
    let key = instrument_key(source);
    let files = Files::new(Arc::new(config.folders), &key).check_only();
    describe_boundary(&DescribeBoundary { source: key }, &files)
        .map(|answer| answer.output)
        .map_err(|refusal| format!("{source}: {}", refusal.message))
}

impl Control {
    /// Send one message to `address`, in order with every other send.
    pub fn send(&self, address: &str, args: Vec<ControlArg>) -> Result<(), String> {
        let mut outbox = lock(&self.outbox);
        self.ready()?;
        if outbox.silent {
            return Err(format!(
                "{} does not load, so nothing takes messages",
                self.host.source
            ));
        }
        self.flush_warning(&mut outbox);
        if self.host.outstanding(&mut outbox.stale) >= CONTROL_RING_BATCHES {
            return Err("the instrument is not taking messages".to_string());
        }
        self.deliver(address.to_string(), args)?;
        // Newer than the parameter of that name, which must not be sent after it.
        if let Some(name) = parameter_name(address) {
            outbox.parameters.remove(name);
            outbox.reset.remove(name);
            let pushed = self.host.pushed.load(Ordering::Relaxed);
            outbox.given.insert(name.to_string(), pushed);
        }
        Ok(())
    }

    /// Set the interface input `name`, keeping only the newest value while the render side is
    /// behind. A value that waits is checked when it is sent, and refused then as a warning.
    pub fn set_parameter(&self, name: &str, value: ControlArg) -> Result<(), String> {
        let mut outbox = lock(&self.outbox);
        self.ready()?;
        let next = outbox.next;
        outbox.next += 1;
        let parameter = (outbox.parameters.entry(name.to_string())).or_insert(Parameter {
            value: ControlArg::I32(0),
            waiting: None,
            sent: false,
        });
        parameter.value = value;
        parameter.waiting.get_or_insert(next);
        let mut refused = self.flush(&mut outbox);
        let this = refused.remove(name);
        self.warn(refused);
        match this {
            Some(refused) => Err(refused),
            None => {
                outbox.reset.remove(name);
                Ok(())
            }
        }
    }

    /// Whether a reload put the interface input `name` back to its default, and nothing has set it
    /// since.
    pub fn was_reset(&self, name: &str) -> bool {
        lock(&self.outbox).reset.contains(name)
    }

    /// What has happened since the last poll, oldest first. Also sends the parameters that waited
    /// and, once every event is taken, loads the instrument again if its files changed.
    pub fn poll(&self, now: Instant) -> Option<Event> {
        if let Some(event) = self.next_event() {
            return Some(event);
        }
        self.follow(now);
        self.next_event()
    }

    fn follow(&self, now: Instant) {
        let Some(watch) = &self.watch else {
            return;
        };
        if self.shared.stopped().is_some() {
            return;
        }
        let mut watch = lock(watch);
        if !watch.look(self.state.watched(), now) {
            return;
        }
        // One in flight waits for the render side: the next poll asks again.
        match catch_unwind(AssertUnwindSafe(|| self.reload())) {
            Ok(Err(SwapInFlight)) => {}
            Ok(Ok(())) => watch.loaded(now),
            Err(panic) => {
                watch.loaded(now);
                let (source, why) = (&self.host.source, panic_message(&*panic));
                let message = format!(
                    "{source} plays on, but follows no more saves until it is played again: \
                     reuben panicked: {why}"
                );
                self.shared.report(EventKind::Failed, message);
            }
        }
    }

    fn next_event(&self) -> Option<Event> {
        {
            let mut outbox = lock(&self.outbox);
            self.host.outstanding(&mut outbox.stale);
            self.retry_stale(&mut outbox);
            self.flush_warning(&mut outbox);
        }
        let unplayed = self.shared.unplayed.swap(0, Ordering::Relaxed);
        if unplayed > 0 {
            self.shared.report(
                EventKind::Warning,
                format!(
                    "{}: {unplayed} accepted messages were not played, because a reload removed or \
                     changed the input they were for, or too many came at once",
                    self.host.source
                ),
            );
        }
        if let Some(stopped) = self.shared.stopped() {
            if !self.told_stopped.swap(true, Ordering::SeqCst) {
                self.shared.report(EventKind::Stopped, stopped);
            }
        }
        lock(&self.shared.events).pop_front()
    }

    /// Load the instrument again from its files and play it if it changed. Nothing is read while an
    /// earlier swap waits for the render side to take it: ask again shortly.
    pub fn reload(&self) -> Result<(), SwapInFlight> {
        let source = &self.host.source;
        match self.state.try_reload()? {
            Some(ChannelEvent::Changed { reset, .. }) => {
                let mut outbox = lock(&self.outbox);
                // Of one that did not load until now, every input is new, and those set wait.
                if !std::mem::take(&mut outbox.silent) {
                    let taken = self.host.taken_at_commit.load(Ordering::Relaxed);
                    for address in reset.unwrap_or_default() {
                        let Some(name) = parameter_name(&address) else {
                            continue;
                        };
                        // One the old version never took is played by this one.
                        let waits = (outbox.parameters.get(name))
                            .is_some_and(|parameter| parameter.waiting.is_some())
                            || outbox.given.get(name).is_some_and(|given| *given > taken);
                        if !waits {
                            outbox.reset.insert(name.to_string());
                        }
                    }
                }
                self.shared
                    .report(EventKind::Reloaded, format!("{source} reloaded"));
                self.flush_warning(&mut outbox);
            }
            Some(ChannelEvent::Invalid { errors }) => {
                let errors: Vec<_> = errors.iter().map(worded).collect();
                let why = errors.join("; ");
                let message = match why.starts_with(source.as_str()) {
                    true => why,
                    false => format!("{source}: {why}"),
                };
                self.shared.report(EventKind::Failed, message);
            }
            _ => {}
        }
        Ok(())
    }

    /// The load's average and its held peak, and how many messages were dropped.
    pub fn stats(&self) -> (f32, f32, u64) {
        let load = self.shared.load.read(0);
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        (load.load, load.peak_load, dropped)
    }

    fn ready(&self) -> Result<(), String> {
        if let Some(stopped) = self.shared.stopped() {
            return Err(stopped);
        }
        match lock(&self.host.producer).is_closed() {
            true => Err("the render handle was freed".to_string()),
            false => Ok(()),
        }
    }

    /// Hand one message to the render side as a batch of its own.
    fn deliver(&self, address: String, args: Vec<ControlArg>) -> Result<(), String> {
        let messages = vec![ControlMessage { address, args }];
        match dispatch_request(&self.state, Request::Send { messages }) {
            Response::Sent => Ok(()),
            Response::SendRefused(refusal) if refusal.text.is_empty() => {
                Err(match refusal.error.contains(&refusal.address) {
                    true => refusal.error,
                    false => format!("{}: {}", refusal.address, refusal.error),
                })
            }
            Response::SendRefused(refusal) => Err(format!(
                "{}: {}, at byte {} of \"{}\"",
                refusal.address, refusal.error, refusal.start, refusal.text
            )),
            Response::Error { message } => Err(message),
            other => Err(format!("unexpected answer to a send: {other:?}")),
        }
    }

    /// Send the parameters that wait, longest first, while the render side keeps up. Answers the
    /// ones refused, which are forgotten, and why.
    fn flush(&self, outbox: &mut Outbox) -> BTreeMap<String, String> {
        let mut refused = BTreeMap::new();
        if outbox.silent || self.ready().is_err() {
            return refused;
        }
        let mut waiting: Vec<_> = (outbox.parameters.iter())
            .filter_map(|(name, parameter)| Some((parameter.waiting?, name.clone())))
            .collect();
        waiting.sort_unstable();
        for (_, name) in waiting {
            let outstanding = self.host.outstanding(&mut outbox.stale);
            let Some(parameter) = outbox.parameters.get_mut(&name) else {
                continue;
            };
            let most = match parameter.sent {
                true => PARAMETER_BATCHES,
                false => FIRST_PARAMETER_BATCHES,
            };
            if outstanding >= most {
                continue;
            }
            match self.deliver(parameter_address(&name), vec![parameter.value.clone()]) {
                Ok(()) => {
                    parameter.waiting = None;
                    parameter.sent = true;
                    let pushed = self.host.pushed.load(Ordering::Relaxed);
                    outbox.given.insert(name, pushed);
                }
                Err(why) => {
                    outbox.parameters.remove(&name);
                    refused.insert(name, why);
                }
            }
        }
        refused
    }

    /// [`flush`](Self::flush), with what it refuses reported: the call that set it has returned.
    fn flush_warning(&self, outbox: &mut Outbox) {
        let refused = self.flush(outbox);
        self.warn(refused);
    }

    fn warn(&self, refused: BTreeMap<String, String>) {
        for why in refused.values() {
            self.shared
                .report(EventKind::Warning, format!("{}: {why}", self.host.source));
        }
    }

    /// A parameter dropped across a swap is sent again; a send is reported.
    fn retry_stale(&self, outbox: &mut Outbox) {
        for address in std::mem::take(&mut outbox.stale) {
            let next = outbox.next;
            match parameter_name(&address).and_then(|name| outbox.parameters.get_mut(name)) {
                Some(parameter) => {
                    parameter.waiting.get_or_insert(next);
                    outbox.next += 1;
                }
                None => self.shared.report(
                    EventKind::Warning,
                    format!(
                        "{}: a message to {address} was dropped, because the instrument reloaded \
                         before it was played",
                        self.host.source
                    ),
                ),
            }
        }
    }
}

/// `diag` with the node it is about, where its message does not name it.
fn worded(diag: &Diag) -> String {
    match &diag.node {
        Some(node) if !diag.message.contains(node.as_str()) => {
            format!("{node}: {}", diag.message)
        }
        _ => diag.message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{c_char, c_void};
    use std::ptr::null_mut;

    use super::*;
    use crate::abi::ReubenEmit;
    use crate::files::Callbacks;

    const HELD: &str = r#"{"format_version":3,"instrument":"held",
        "interface":{"inputs":{"level":{"type":"f32_buffer","default":1,"min":0,"max":9}},
                     "outputs":{"out":{"from":"/out.audio"}}},
        "nodes":[{"type":"output","address":"/out","inputs":{"audio":{"from":"/level"}}}]}"#;

    unsafe extern "C" fn read(
        _: *mut c_void,
        _: *const c_char,
        emit: ReubenEmit,
        sink: *mut c_void,
    ) -> bool {
        unsafe { emit(sink, HELD.as_ptr(), HELD.len()) };
        true
    }
    unsafe extern "C" fn exists(_: *mut c_void, _: *const c_char) -> bool {
        true
    }
    unsafe extern "C" fn stamp(_: *mut c_void, _: *const c_char) -> u64 {
        0
    }

    /// The render side drops what was compiled for an Engine it has since replaced, which takes a
    /// swap landing between a send's two halves, so the dropped addresses are put in by hand.
    #[test]
    fn a_parameter_dropped_across_a_swap_is_sent_again_and_a_send_is_reported() {
        let config = Config {
            folders: Folders {
                callbacks: Callbacks {
                    ctx: null_mut(),
                    read,
                    exists,
                    stamp,
                },
                instruments: "a".to_string(),
                library: "b".to_string(),
            },
            sample_rate: 48_000.0,
            block_size: 64,
            watch: false,
        };
        let (control, mut render) = create(config, "held.json").unwrap();
        let mut out = [0.0; 128];
        control
            .set_parameter("level", ControlArg::F32(5.0))
            .unwrap();
        render.fill(&mut out);
        assert_eq!(control.host.outstanding(&mut Vec::new()), 0);

        lock(&control.outbox).stale = vec!["/level/in".to_string(), "/melody/in".to_string()];
        let event = control.poll(Instant::now()).unwrap();
        assert_eq!(event.kind, EventKind::Warning);
        assert!(event.message.contains("/melody/in"), "{}", event.message);
        assert!(control.poll(Instant::now()).is_none());
        assert_eq!(control.host.outstanding(&mut Vec::new()), 1);
        render.fill(&mut out);
        assert_eq!(out, [5.0; 128]);
    }
}
