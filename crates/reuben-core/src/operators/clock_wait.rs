//! Waiting for a clock, for an Operator that plays notes from a `phase` and `beat` position.
//!
//! With neither input fed by a [source](Feed::Source) the position rests where it is, so a note
//! starting exactly there would never be released. Such an Operator waits: it holds no notes and
//! plays none until a message moves the position off [where it rests](Feed::Rest). From then on it
//! reads the position as it would a stopped clock's.
//!
//! Each Swap sets anew where the position rests, so an edit to the document's `beat` moves nothing,
//! and neither does a message that repeats the value held.

use crate::operator::Feed;

/// The largest f32 below `1.0`, the ceiling on a `phase` read: a Clock never emits more, and a
/// phase of `1.0` from another source would otherwise equal the next beat's start.
const PHASE_CEIL: f32 = 1.0 - f32::EPSILON / 2.0;

/// A `phase` sample as a position within its beat, in [0, 1).
#[inline]
pub(crate) fn beat_phase(sample: f32) -> f32 {
    // NaN fails `>=` and reads as 0, where `clamp` would pass it through.
    if sample >= 0.0 {
        sample.min(PHASE_CEIL)
    } else {
        0.0
    }
}

/// Whether the Operator follows its position or waits. Starts out waiting.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum ClockWait {
    /// An input has a source.
    Clocked,
    /// Neither has, and the position is where it rests.
    #[default]
    Waiting,
    /// Neither has, and a message has moved the position.
    Moved,
}

impl ClockWait {
    /// Take what feeds the inputs this call. `true` when a clock has come or gone: the Operator then
    /// releases every held note and forgets its position, so that it locates at the next frame it
    /// plays.
    pub fn rewired(&mut self, phase: Feed, beat: Feed) -> bool {
        let clocked = phase == Feed::Source || beat == Feed::Source;
        if clocked == (*self == Self::Clocked) {
            return false;
        }
        *self = if clocked {
            Self::Clocked
        } else {
            Self::Waiting
        };
        true
    }

    /// The first frame of this call the Operator plays from: 0 unless it waits, and all of them
    /// while the position stays where it rests. Each input comes with its feed.
    pub fn plays_from(&mut self, phase: (Feed, &[f32]), beat: (Feed, i32), frames: usize) -> usize {
        if *self != Self::Waiting {
            return 0;
        }
        let first = match (phase.0, beat.0) {
            (Feed::Rest(p), Feed::Rest(b)) if f64::from(beat.1) == b => {
                let rest = beat_phase(p as f32);
                (phase.1.iter().take(frames)).position(|p| beat_phase(*p) != rest)
            }
            _ => Some(0),
        };
        if first.is_some() {
            *self = Self::Moved;
        }
        first.unwrap_or(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::super::midi_player::test_file::midi;
    use super::super::pipe::Pipe;
    use super::super::{clock, midi_part, midi_player, pattern, MidiPart, MidiPlayer, OscOut};
    use crate::config::AudioConfig;
    use crate::graph::Graph;
    use crate::message::{Arg, Message};
    use crate::operator::Operator;
    use crate::plan::{Plan, PortKind};
    use crate::render::Renderer;
    use crate::resources::{ResolvedRefs, ResourceStore};
    use crate::vocab::pitch::{Note, Pitch};
    use crate::vocab::PatternMode;
    use alloc::boxed::Box;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    const SR: f32 = 48_000.0;
    /// Frames in a beat at [`TEMPO`], exactly.
    const BEAT: usize = 16_384;
    const TEMPO: f32 = 2_880_000.0 / 16_384.0;
    const BLOCK: usize = 128;

    /// The Operators the rule covers, each made to play key `n` for the whole of beat `n`, for four
    /// beats.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Player {
        Pattern,
        MidiPart,
    }
    const PLAYERS: [Player; 2] = [Player::Pattern, Player::MidiPart];

    /// What feeds the player's `phase` and `beat`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Feed {
        None,
        Clock,
        Phase,
        Beat,
        /// Nothing, a Clock running beside it.
        Unwired,
        /// A `midi_player` with no file, which holds position 0.
        Stopped,
        /// Both through interface inputs of a nested patch, a Clock feeding those.
        NestedClock,
        /// Both through interface inputs of a nested patch, nothing feeding those.
        Nested,
        /// As `NestedClock` and `Nested`, a second reader keeping the pipes as rendered nodes.
        NestedSharedClock,
        NestedShared,
        /// Both through interface inputs of the patch itself.
        Interface,
    }

    /// `player` under `feed`, `beat` the document's value for whatever a message to `beat` reaches.
    fn graph(player: Player, feed: Feed, beat: i32) -> Graph {
        use Feed::*;
        let mut g = Graph::new();
        let node = match player {
            Player::Pattern => {
                let p = g.add("/play", super::super::Pattern::new());
                g.set_value(p, "pat", &Arg::Str("0 1 2 3".into()));
                g.set_value(p, "mode", &PatternMode::Midi.into());
                p
            }
            Player::MidiPart => {
                let bytes: Vec<(u32, [u8; 3])> = (0..4u8)
                    .flat_map(|n| {
                        let at = u32::from(n) * 96;
                        [(at, [0x90, n, 127]), (at + 96, [0x80, n, 0])]
                    })
                    .collect();
                let events: Vec<(u32, &[u8])> = bytes.iter().map(|(t, b)| (*t, &b[..])).collect();
                let mut store = ResourceStore::new();
                let id = store.insert_midi(midi(96, &events, 384));
                let mut refs = ResolvedRefs::new();
                refs.set_midi("midi", id);
                let p = g.add("/play", MidiPart::new());
                g.nodes[p].op.bind_resources(&Arc::new(store), &refs);
                p
            }
        };
        let (phase, beat_in, notes) = match player {
            Player::Pattern => (
                pattern::IN_PHASE.index(),
                pattern::IN_BEAT.index(),
                pattern::OUT_NOTES.index(),
            ),
            Player::MidiPart => (
                midi_part::IN_PHASE.index(),
                midi_part::IN_BEAT.index(),
                midi_part::OUT_NOTES.index(),
            ),
        };
        g.set_value(node, "beat", &Arg::I32(beat));
        let sink = g.add("/notes", OscOut::new());
        g.connect(node, notes, sink, 0usize);

        let clk = matches!(
            feed,
            Clock | Unwired | Phase | Beat | Stopped | NestedClock | NestedSharedClock
        )
        .then(|| {
            if feed == Stopped {
                return (
                    g.add("/still", MidiPlayer::new()),
                    midi_player::OUT_PHASE.index(),
                    midi_player::OUT_BEAT.index(),
                );
            }
            let clk = g.add("/clk", super::super::Clock::new());
            g.set_value(clk, "tempo", &Arg::F32(TEMPO));
            (clk, clock::OUT_PHASE.index(), clock::OUT_BEAT.index())
        });
        if matches!(
            feed,
            NestedClock | Nested | NestedSharedClock | NestedShared | Interface
        ) {
            let mut add = |name: &str, input: usize, kind: PortKind| {
                let mut desc = Pipe::descriptor();
                if kind == PortKind::Value {
                    desc.inputs[0].ty = g.nodes[node].descriptor.inputs[input].ty.clone();
                    desc.outputs[0].ty = desc.inputs[0].ty.clone();
                }
                let pipe = g.add_boxed(name, Box::new(Pipe::new(kind)), Arc::new(desc));
                if kind == PortKind::Value {
                    g.set_value(pipe, "in", &Arg::I32(beat));
                }
                g.connect(pipe, 0usize, node, input);
                if matches!(feed, NestedShared | NestedSharedClock) {
                    let other = g.add(
                        &alloc::format!("/other{input}"),
                        super::super::Pattern::new(),
                    );
                    let reads = match kind {
                        PortKind::Signal => pattern::IN_PHASE.index(),
                        _ => pattern::IN_BEAT.index(),
                    };
                    g.connect(pipe, 0usize, other, reads);
                }
                if feed == Interface {
                    g.interface.inputs.insert(name[1..].into(), (pipe, 0));
                }
                pipe
            };
            let (p, b) = (
                add("/phase", phase, PortKind::Signal),
                add("/beat", beat_in, PortKind::Value),
            );
            if let Some((clk, out_phase, out_beat)) = clk {
                g.connect(clk, out_phase, p, 0usize);
                g.connect(clk, out_beat, b, 0usize);
            }
        } else if let Some((clk, out_phase, out_beat)) = clk {
            if !matches!(feed, Beat | Unwired) {
                g.connect(clk, out_phase, node, phase);
            }
            if !matches!(feed, Phase | Unwired) {
                g.connect(clk, out_beat, node, beat_in);
            }
        }
        g
    }

    /// `(frame, key, on)`.
    type Ev = (usize, i32, bool);

    struct Rig {
        player: Player,
        plan: Plan,
        renderer: Renderer,
        block: usize,
        at: usize,
    }

    impl Rig {
        fn new(player: Player, feed: Feed) -> Self {
            Self::of(player, graph(player, feed, 0), BLOCK)
        }

        fn of(player: Player, g: Graph, block: usize) -> Self {
            let plan = Plan::instantiate(g, AudioConfig::new(SR, block)).expect("instantiates");
            let renderer = Renderer::new(&plan);
            Self {
                player,
                plan,
                renderer,
                block,
                at: 0,
            }
        }

        /// Swap in the same player under another feed, every node with a namesake surviving.
        fn swap(&mut self, feed: Feed, beat: i32) {
            self.swap_keeping(feed, beat, |_| true);
        }

        /// [`swap`](Self::swap), only the nodes at addresses `keep` admits surviving.
        fn swap_keeping(&mut self, feed: Feed, beat: i32, keep: fn(&str) -> bool) {
            let mut plan = Plan::instantiate(
                graph(self.player, feed, beat),
                AudioConfig::new(SR, self.block),
            )
            .expect("instantiates");
            let pairs: Vec<(usize, usize)> = (plan.nodes.iter().enumerate())
                .filter(|(_, n)| keep(&n.address))
                .filter_map(|(new, n)| {
                    let old = self
                        .plan
                        .nodes
                        .iter()
                        .position(|o| o.address == n.address)?;
                    Some((old, new))
                })
                .collect();
            plan.transplant_survivors(&mut self.plan, &pairs);
            self.renderer = Renderer::new(&plan);
            self.plan = plan;
        }

        /// The note events of every block up to frame `end`, `sends` delivered at their frames.
        fn run_to(&mut self, end: usize, sends: &[(usize, &str, Arg)]) -> Vec<Ev> {
            let mut out = Vec::new();
            let mut master = vec![vec![0.0; self.block]; self.plan.config.channels];
            while self.at < end {
                let start = self.at;
                let msgs: Vec<Message> = (sends.iter())
                    .filter(|(f, ..)| (start..start + self.block).contains(f))
                    .map(|(f, a, arg)| Message::new(*a, arg.clone(), f - start))
                    .collect();
                let mut outbound = Vec::new();
                self.renderer.render_block_multi(
                    &mut self.plan,
                    &msgs,
                    &[],
                    &mut master,
                    &mut outbound,
                );
                out.extend(outbound.into_iter().map(|m| match m.arg {
                    Arg::Note(
                        n @ Note {
                            pitch: Pitch::Absolute(key),
                            ..
                        },
                    ) => (start + m.frame, key as i32, !n.is_off()),
                    other => panic!("{other:?}"),
                }));
                self.at += self.block;
            }
            out
        }
    }

    fn beat(n: i32) -> Arg {
        Arg::I32(n)
    }

    #[test]
    fn with_no_clock_nothing_plays() {
        for player in PLAYERS {
            for feed in [Feed::None, Feed::Nested, Feed::NestedShared] {
                for at in [0, 2] {
                    let mut r = Rig::of(player, graph(player, feed, at), BLOCK);
                    assert_eq!(r.run_to(2 * BEAT, &[]), [], "{player:?} {feed:?} at {at}");
                }
            }
        }
    }

    #[test]
    fn a_wire_or_an_interface_input_of_the_patch_itself_is_a_clock() {
        for player in PLAYERS {
            for feed in [Feed::Stopped, Feed::Interface] {
                let mut r = Rig::new(player, feed);
                let got = r.run_to(2 * BEAT, &[]);
                assert_eq!(got, [(0, 0, true)], "{player:?} {feed:?}: starts and holds");
            }
            let steps = [
                (0, 0, true),
                (BEAT, 0, false),
                (BEAT, 1, true),
                (2 * BEAT, 1, false),
                (2 * BEAT, 2, true),
            ];
            for feed in [
                Feed::Clock,
                Feed::Beat,
                Feed::NestedClock,
                Feed::NestedSharedClock,
            ] {
                let got = Rig::new(player, feed).run_to(2 * BEAT + 1, &[]);
                assert_eq!(got, steps, "{player:?} {feed:?}");
            }
            // The phase alone goes back to the start every beat.
            let got = Rig::new(player, Feed::Phase).run_to(BEAT + 1, &[]);
            assert_eq!(
                got,
                [(0, 0, true), (BEAT, 0, false), (BEAT, 0, true)],
                "{player:?}"
            );
        }
    }

    #[test]
    fn a_message_that_moves_the_position_starts_it_and_one_that_does_not_changes_nothing() {
        for player in PLAYERS {
            for block in [1, 64, 128, 1000] {
                let mut r = Rig::of(player, graph(player, Feed::None, 0), block);
                let sends = [
                    (100, "/play/beat", beat(0)),
                    (300, "/play/beat", beat(2)),
                    (700, "/play/beat", beat(2)),
                    (901, "/play/beat", beat(3)),
                    (1100, "/play/beat", beat(0)),
                ];
                assert_eq!(
                    r.run_to(4000, &sends),
                    [
                        (300, 2, true),
                        (901, 2, false),
                        (901, 3, true),
                        (1100, 3, false),
                        // Moved, it is a stopped clock, whose start plays.
                        (1100, 0, true),
                    ],
                    "{player:?} in blocks of {block}"
                );
            }
        }
    }

    #[test]
    fn losing_its_clock_releases_the_note_and_getting_it_back_resumes_in_time() {
        for player in PLAYERS {
            for (clocked, unclocked) in [
                (Feed::Clock, Feed::None),
                (Feed::Phase, Feed::None),
                (Feed::NestedClock, Feed::Nested),
                (Feed::NestedSharedClock, Feed::NestedShared),
            ] {
                let case = alloc::format!("{player:?} {clocked:?} {unclocked:?}");
                let mut r = Rig::new(player, clocked);
                assert_eq!(r.run_to(BEAT / 2, &[]), [(0, 0, true)], "{case}");
                r.swap(unclocked, 0);
                let lost = r.at;
                assert_eq!(r.run_to(lost + BEAT, &[]), [(lost, 0, false)], "{case}");
                // A new Clock, at its start, where a note lies.
                r.swap(clocked, 0);
                let back = r.at;
                assert_eq!(r.run_to(back + BEAT / 2, &[]), [(back, 0, true)], "{case}");
            }
        }
    }

    #[test]
    fn a_clock_wired_in_is_followed_from_where_it_is() {
        for player in PLAYERS {
            // On beat 2 exactly, and half way through it.
            for (from, first) in [
                (2 * BEAT, vec![(0, 2, true), (BEAT, 2, false)]),
                (2 * BEAT + BEAT / 2, vec![]),
            ] {
                let mut r = Rig::new(player, Feed::Clock);
                r.run_to(from, &[]);
                // Only the Clock survives, so the player is new in the Swap that wires it.
                let clock = |p: &Plan| p.nodes.iter().position(|n| &*n.address == "/clk").unwrap();
                let mut plan =
                    Plan::instantiate(graph(player, Feed::Clock, 0), AudioConfig::new(SR, BLOCK))
                        .unwrap();
                let pair = (clock(&r.plan), clock(&plan));
                plan.transplant_survivors(&mut r.plan, &[pair]);
                r.renderer = Renderer::new(&plan);
                r.plan = plan;
                let got = r.run_to(3 * BEAT + 1, &[]);
                let mut want: Vec<Ev> = first.iter().map(|&(f, k, on)| (from + f, k, on)).collect();
                want.push((3 * BEAT, 3, true));
                assert_eq!(got, want, "{player:?} added at {from}");
            }
        }
    }

    #[test]
    fn a_clock_takes_over_from_a_position_a_message_set() {
        for player in PLAYERS {
            let mut r = Rig::new(player, Feed::None);
            r.run_to(1024, &[(300, "/play/beat", beat(1))]);
            r.swap(Feed::Stopped, 0);
            let at = r.at;
            assert_eq!(
                r.run_to(at + 1024, &[]),
                [(at, 1, false), (at, 0, true)],
                "{player:?}: from beat 1 back to the clock's"
            );
        }
    }

    #[test]
    fn an_edit_to_the_position_it_rests_on_is_not_a_move() {
        for player in PLAYERS {
            for (feed, to) in [
                (Feed::None, "/play/beat"),
                (Feed::Nested, "/beat/in"),
                (Feed::NestedShared, "/beat/in"),
            ] {
                // The player new behind a surviving pipe is not told the pipe's value again.
                for keep in [|_: &str| true, |a: &str| a != "/play"] {
                    let mut r = Rig::new(player, feed);
                    r.run_to(1024, &[]);
                    r.swap_keeping(feed, 2, keep);
                    r.run_to(1024 + BLOCK, &[]);
                    r.swap_keeping(feed, 2, keep);
                    let at = r.at;
                    let sends = [(at + 500, to, beat(1))];
                    assert_eq!(
                        r.run_to(at + 1024, &sends),
                        [(at + 500, 1, true)],
                        "{player:?} {feed:?}: silent as when opened, until a message"
                    );
                }
            }
        }
    }

    #[test]
    fn a_message_in_the_first_block_moves_it() {
        for player in PLAYERS {
            for (feed, to) in [
                (Feed::None, "/play/beat"),
                (Feed::Nested, "/beat/in"),
                (Feed::NestedShared, "/beat/in"),
            ] {
                for block in [1, 64, 128, 1000] {
                    for f in [0, block / 2] {
                        let case = alloc::format!("{player:?} {feed:?} frame {f} of {block}");
                        // From 1, so a pipe's own first announcement is a change of its own.
                        let mut r = Rig::of(player, graph(player, feed, 1), block);
                        let got = r.run_to(2000, &[(f, to, beat(2))]);
                        assert_eq!(got, [(f, 2, true)], "loaded: {case}");

                        let mut r = Rig::of(player, graph(player, feed, 1), block);
                        r.run_to(2000, &[]);
                        r.swap(feed, 1);
                        let at = r.at + f;
                        let got = r.run_to(at + 2000, &[(at, to, beat(2))]);
                        assert_eq!(got, [(at, 2, true)], "swapped: {case}");

                        let mut r = Rig::of(player, graph(player, Feed::Clock, 0), block);
                        r.run_to(2000, &[]);
                        r.swap(feed, 1);
                        let (cut, at) = (r.at, r.at + f);
                        let got = r.run_to(at + 2000, &[(at, to, beat(2))]);
                        assert_eq!(got, [(cut, 0, false), (at, 2, true)], "unclocked: {case}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_clock_that_ran_on_meanwhile_is_rejoined_where_it_is() {
        for player in PLAYERS {
            for block in [1, 64, 128, 1000, 4096] {
                // Back on beat 2 exactly where a block starts there, else a little after.
                let (cut, back) = (BEAT / 2, 2 * BEAT);
                let mut r = Rig::of(player, graph(player, Feed::Clock, 0), block);
                assert_eq!(r.run_to(cut, &[]), [(0, 0, true)]);
                r.swap(Feed::Unwired, 0);
                let cut = r.at;
                assert_eq!(r.run_to(back, &[]), [(cut, 0, false)], "{player:?} {block}");
                r.swap(Feed::Clock, 0);
                let mut want = vec![(3 * BEAT, 3, true)];
                if r.at == back {
                    want.splice(0..0, [(back, 2, true), (3 * BEAT, 2, false)]);
                }
                let mut got = r.run_to(3 * BEAT + 1, &[]);
                got.retain(|e| e.0 <= 3 * BEAT);
                assert_eq!(got, want, "{player:?} in blocks of {block}");
            }
        }
    }
}
