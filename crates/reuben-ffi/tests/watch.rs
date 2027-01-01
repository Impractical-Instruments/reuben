//! Following saves, with a clock the test drives.

mod common;

use std::ffi::CString;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use reuben_ffi::*;

/// Plays `level`, held: `default` until it is set.
fn held(default: f32) -> String {
    inputs(&format!(
        r#""level":{{"type":"f32_buffer","default":{default},"min":0,"max":100}}"#
    ))
}

/// Plays its input `level`, declared among `inputs`.
fn inputs(inputs: &str) -> String {
    format!(
        r#"{{"format_version":3,"instrument":"held",
            "interface":{{"inputs":{{{inputs}}},"outputs":{{"out":{{"from":"/out.audio"}}}}}},
            "nodes":[{{"type":"output","address":"/out","inputs":{{"audio":{{"from":"/level"}}}}}}]}}"#
    )
}

const NESTS: &str = r#"{"format_version":3,"instrument":"nests","resources":{"v":"v.json"},
    "interface":{"outputs":{"out":{"from":"/v.out"}}},
    "nodes":[{"type":"subpatch","address":"/v","patch":"v"}]}"#;

/// Loops one sample, its gate held.
const SAMPLER: &str = r#"{"format_version":3,"instrument":"sampler",
    "resources":{"hit":"hit.WAV"},
    "interface":{"outputs":{"out":{"from":"/play.audio"}}},
    "nodes":[{"type":"sample","address":"/play","sample":"hit","inputs":{"gate":1,"loop":1}}]}"#;

/// A mono WAV of 4800 frames, every one `level`.
fn wav(level: f32) -> Vec<u8> {
    let data: Vec<u8> = (0..4800).flat_map(|_| level.to_le_bytes()).collect();
    let (rate, size) = (RATE as u32, data.len() as u32);
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + size).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x03\0\x01\0");
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 4).to_le_bytes());
    wav.extend(b"\x04\0\x20\0data");
    wav.extend(size.to_le_bytes());
    wav.extend(data);
    wav
}

/// An instance that follows saves, polled ten times a second on a clock of its own.
struct Followed {
    instance: Instance,
    now: Instant,
    /// Whether the host asks for audio, as a paused one does not.
    playing: bool,
    /// The quietest block that was played since this was last set.
    least: f32,
}

impl Followed {
    /// With what there is to see of its files at the start seen.
    fn new(project: &Arc<Project>, source: &str) -> Self {
        let mut followed = Self::unsettled(project, source);
        followed.poll(2.0);
        followed
    }

    fn unsettled(project: &Arc<Project>, source: &str) -> Self {
        let instance = Instance::try_create(project, source, |c| c.watch = true).unwrap();
        Self {
            instance,
            now: Instant::now(),
            playing: true,
            least: f32::INFINITY,
        }
    }

    /// What happens over the next `seconds`.
    fn poll(&mut self, seconds: f32) -> Vec<(u8, String)> {
        let mut events = Vec::new();
        for _ in 0..(seconds * 10.0).round() as usize {
            unsafe { (*self.instance.control).set_clock(self.now) };
            // Each look that reloads waits for the audio to take the old version home.
            std::thread::scope(|scope| {
                let control = self.instance.shared();
                let polled = scope.spawn(move || control.events());
                while self.playing && !polled.is_finished() {
                    self.play();
                }
                events.extend(polled.join().unwrap());
            });
            self.now += Duration::from_millis(100);
            if self.playing {
                (0..4).for_each(|_| self.play());
            }
        }
        events
    }

    fn play(&mut self) {
        let block = self.instance.fill(256);
        let peak = block.iter().fold(0.0, |peak: f32, s| peak.max(s.abs()));
        self.least = self.least.min(peak);
    }

    fn was_reset(&self, name: &str) -> bool {
        let name = CString::new(name).unwrap();
        unsafe { reuben_was_reset(self.instance.control, name.as_ptr()) }
    }

    fn peak(&self) -> f32 {
        // Past any fade, and more than one pass of the sample.
        self.instance.fill(4_096);
        (self.instance.fill(9_600).iter()).fold(0.0, |peak: f32, s| peak.max(s.abs()))
    }
}

fn kinds(events: &[(u8, String)]) -> Vec<u8> {
    events.iter().map(|(kind, _)| *kind).collect()
}

fn near(a: f32, b: f32) -> bool {
    (a / b - 1.0).abs() < 0.02
}

#[test]
fn a_saved_edit_changes_the_sound() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    assert_eq!(followed.instance.level(), 1.0);
    project.save("held.json", &held(2.0));
    let events = followed.poll(0.5);
    assert_eq!(
        events,
        [(REUBEN_EVENT_RELOADED, "held.json reloaded".to_string())]
    );
    assert_eq!(followed.instance.level(), 2.0);
    assert_eq!(followed.poll(3.0), []);
}

#[test]
fn an_edit_to_a_nested_document_changes_the_sound() {
    let project = Project::new(&[("top.json", NESTS), ("v.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "top.json");
    project.save("v.json", &held(2.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 2.0);
}

#[test]
fn nothing_is_followed_unless_asked() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    followed.instance = Instance::create(&project, "held.json");
    project.asked.lock().unwrap().clear();
    project.save("held.json", &held(2.0));
    assert_eq!(followed.poll(3.0), []);
    assert_eq!(followed.instance.level(), 1.0);
    assert!(project.asked.lock().unwrap().is_empty());
}

/// A save between the load and the first look, which nothing seen before tells of.
#[test]
fn a_save_while_it_was_built_is_followed() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::unsettled(&project, "held.json");
    project.save("held.json", &held(2.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 2.0);
}

#[test]
fn saves_close_together_are_one_reload() {
    let project = Project::new(&[("top.json", NESTS), ("v.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "top.json");
    for i in 2..8 {
        project.save("v.json", &held(i as f32));
        assert_eq!(followed.poll(0.1), []);
    }
    assert_eq!(kinds(&followed.poll(1.0)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 7.0);
}

#[test]
fn two_saves_with_one_stamp_end_on_the_second() {
    let project = Project::new(&[("held.json", &held(1.0)), ("sampler.json", SAMPLER)]);
    project.put(&format!("{USER}/hit.WAV"), &wav(0.25));
    *project.one_stamp.lock().unwrap() = Some(1);
    let mut document = Followed::new(&project, "held.json");
    let mut sample = Followed::new(&project, "sampler.json");
    let before = sample.peak();

    *project.one_stamp.lock().unwrap() = Some(2);
    for level in [2.0, 3.0] {
        project.save("held.json", &held(level));
        project.put(&format!("{USER}/hit.WAV"), &wav(0.25 * level));
        assert_eq!(kinds(&document.poll(0.4)), [REUBEN_EVENT_RELOADED]);
        sample.poll(0.4);
    }
    assert_eq!(document.instance.level(), 3.0);
    assert_eq!(kinds(&sample.poll(1.0)), [REUBEN_EVENT_RELOADED]);
    assert!(near(sample.peak(), 3.0 * before));
}

#[test]
fn half_a_document_then_the_rest_never_goes_silent() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    let whole = held(2.0);
    followed.least = f32::INFINITY;

    // Written within the quiet period, nothing is said of it.
    for half in ["", &whole[..whole.len() / 2]] {
        project.save("held.json", half);
        assert_eq!(followed.poll(0.1), []);
    }
    project.save("held.json", &whole);
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);

    // Slower than that, it is reported once, and plays on.
    project.save("held.json", &whole[..whole.len() / 2]);
    let events = followed.poll(3.0);
    assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED], "{events:?}");
    assert!(events[0].1.starts_with("held.json"), "{events:?}");
    assert_eq!(followed.instance.level(), 2.0);
    project.save("held.json", &held(3.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 3.0);
    assert!(followed.least > 0.0);
}

/// Mended by saving what already plays, which swaps nothing.
#[test]
fn undoing_a_broken_save_is_told() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    project.save("held.json", "{");
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_FAILED]);
    project.save("held.json", &held(1.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
}

#[test]
fn a_value_the_game_set_survives() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    let instance = &followed.instance;
    instance.set("level", Value::Float(5.0)).unwrap();
    assert_eq!(instance.level(), 5.0);
    let other = r#","other":{"type":"f32_buffer","default":0,"min":0,"max":1}"#;
    let level = r#""level":{"type":"f32_buffer","default":1,"min":0,"max":100}"#;
    project.save("held.json", &inputs(&format!("{level}{other}")));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 5.0);
    assert!(!followed.was_reset("level"));
    followed.instance.set("other", Value::Float(1.0)).unwrap();
}

#[test]
fn not_when_the_edit_changed_its_default() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    for by_send in [true, false] {
        for default in [2.0, 1.0] {
            let set = match by_send {
                true => followed.instance.send("/level/in", &[Value::Float(5.0)]),
                false => followed.instance.set("level", Value::Float(5.0)),
            };
            set.unwrap();
            assert_eq!(followed.instance.level(), 5.0);
            assert!(!followed.was_reset("level"), "set again since");
            project.save("held.json", &held(default));
            followed.poll(0.5);
            assert_eq!(followed.instance.level(), default);
            assert!(followed.was_reset("level"));
        }
    }
}

#[test]
fn a_changed_sample_reloads() {
    let project = Project::new(&[("sampler.json", SAMPLER)]);
    project.put(&format!("{USER}/hit.WAV"), &wav(0.25));
    let mut followed = Followed::new(&project, "sampler.json");
    let before = followed.peak();
    project.put(&format!("{USER}/hit.WAV"), &wav(0.5));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert!(near(followed.peak(), 2.0 * before));
    assert_eq!(followed.poll(3.0), []);
}

/// Reading every sample ten times a second would be slow.
#[test]
fn a_sample_is_read_only_when_it_may_have_changed() {
    let project = Project::new(&[("sampler.json", SAMPLER)]);
    project.put(&format!("{USER}/hit.WAV"), &wav(0.25));
    let mut followed = Followed::new(&project, "sampler.json");
    *project.on_read.lock().unwrap() = Some(Arc::new(Box::new(|path| {
        assert!(!path.ends_with(".WAV"), "{path}");
    })));
    assert_eq!(followed.poll(3.0), []);
}

#[test]
fn a_missing_sample_is_a_warning_and_is_waited_for() {
    let project = Project::new(&[("top.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "top.json");
    project.save("top.json", SAMPLER);
    let events = followed.poll(0.5);
    let expected = [REUBEN_EVENT_WARNING, REUBEN_EVENT_RELOADED];
    assert_eq!(kinds(&events), expected, "{events:?}");
    assert!(events[0].1.contains("hit.WAV"), "{events:?}");
    assert_eq!(followed.poll(3.0), []);
    project.put(&format!("{USER}/hit.WAV"), &wav(0.5));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert!(followed.peak() > 0.1);
}

#[test]
fn a_broken_document_starts_once_fixed() {
    for broken in [Some("{"), None] {
        let project = Project::new(&[]);
        if let Some(broken) = broken {
            project.save("held.json", broken);
        }
        let mut followed = Followed::unsettled(&project, "held.json");
        let events = followed.poll(3.0);
        assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED], "{events:?}");
        followed.instance.set("level", Value::Float(5.0)).unwrap();
        project.save("held.json", &held(2.0));
        assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
        assert_eq!(followed.instance.level(), 5.0);
        assert!(!followed.was_reset("level"));
    }
}

#[test]
fn a_broken_nested_document_leaves_what_plays() {
    let project = Project::new(&[("top.json", NESTS), ("v.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "top.json");
    followed.least = f32::INFINITY;
    project.save("v.json", "{");
    let events = followed.poll(3.0);
    assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED], "{events:?}");
    assert!(followed.least > 0.0);
    project.save("v.json", &held(2.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 2.0);
}

/// As at a load: the rest plays without it.
#[test]
fn a_nested_document_that_is_removed_is_a_warning_and_is_waited_for() {
    let project = Project::new(&[("top.json", NESTS), ("v.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "top.json");
    project.remove("v.json");
    let events = followed.poll(3.0);
    assert!(events[0].1.contains("v.json"), "{events:?}");
    assert_eq!(events[0].0, REUBEN_EVENT_WARNING);
    assert_eq!(kinds(&events).last(), Some(&REUBEN_EVENT_RELOADED));
    project.save("v.json", &held(2.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 2.0);
}

#[test]
fn a_document_that_is_removed_plays_on_until_it_is_back() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    project.remove("held.json");
    assert_eq!(kinds(&followed.poll(3.0)), [REUBEN_EVENT_FAILED]);
    assert_eq!(followed.instance.level(), 1.0);
    project.save("held.json", &held(2.0));
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 2.0);
}

#[test]
fn a_reload_while_paused_lands_on_resume() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    followed.playing = false;
    // The first is taken at once; the others wait for the render side to take it.
    for (level, said) in [(2.0, 1), (3.0, 0), (4.0, 0)] {
        project.save("held.json", &held(level));
        assert_eq!(followed.poll(0.5).len(), said);
    }
    followed.playing = true;
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
    assert_eq!(followed.instance.level(), 4.0);
}

/// It reached neither version's render side before the edit, so the new one plays it.
#[test]
fn a_value_set_while_paused_is_not_reset() {
    let other = r#","other":{"type":"f32_buffer","default":0,"min":0,"max":1}"#;
    let level = |default| format!(r#""level":{{"type":"f32_buffer","default":{default}}}"#);
    let held = |default| inputs(&(level(default) + other));
    for before in [0, 200] {
        let project = Project::new(&[("held.json", &held(1))]);
        let mut followed = Followed::new(&project, "held.json");
        followed.playing = false;
        // Enough of them, and it is not yet handed to the render side.
        for _ in 0..before {
            followed
                .instance
                .send("/other/in", &[Value::Int(0)])
                .unwrap();
        }
        followed.instance.set("level", Value::Float(5.0)).unwrap();
        project.save("held.json", &held(2));
        assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_RELOADED]);
        assert!(!followed.was_reset("level"));
        followed.playing = true;
        followed.poll(0.5);
        assert_eq!(followed.instance.level(), 5.0);
    }
}

/// The old version takes it, and loses it to the edit.
#[test]
fn a_value_set_while_the_new_version_is_built_is_reset() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let followed = Followed::new(&project, "held.json");
    project.save("held.json", &held(2.0));
    let (reading, is_reading) = std::sync::mpsc::channel();
    let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
    let (reading, may_go_on) = (Mutex::new(reading), Mutex::new(may_go_on));
    *project.on_read.lock().unwrap() = Some(Arc::new(Box::new(move |_| {
        let _ = reading.lock().unwrap().send(());
        let _ = may_go_on.lock().unwrap().recv();
    })));
    let control = followed.instance.shared();
    std::thread::scope(|scope| {
        let reload = scope.spawn(move || {
            let control = control;
            unsafe { (*control.0).reload() }
        });
        let started = is_reading.recv_timeout(Duration::from_secs(10));
        let set = followed.instance.set("level", Value::Float(5.0));
        let before = followed.instance.level();
        drop(go_on);
        while !reload.is_finished() {
            followed.instance.fill(256);
        }
        assert_eq!((started, set, before), (Ok(()), Ok(()), 5.0));
    });
    assert_eq!(followed.instance.level(), 2.0);
    assert!(followed.was_reset("level"));
}

#[test]
fn a_missing_sample_replaced_by_one_that_does_not_read_is_a_warning() {
    let project = Project::new(&[("sampler.json", SAMPLER)]);
    let mut followed = Followed::unsettled(&project, "sampler.json");
    assert_eq!(kinds(&followed.poll(3.0)), [REUBEN_EVENT_WARNING]);
    project.put(&format!("{USER}/hit.WAV"), b"no audio");
    let events = followed.poll(3.0);
    assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
}

#[test]
fn nothing_is_followed_after_a_panic() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut followed = Followed::new(&project, "held.json");
    unsafe { (*followed.instance.render).panic_on_next_fill() };
    assert_eq!(kinds(&followed.poll(0.5)), [REUBEN_EVENT_STOPPED]);
    project.save("held.json", &held(2.0));
    assert_eq!(followed.poll(3.0), []);
}
