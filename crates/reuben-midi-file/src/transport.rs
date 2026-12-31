//! The clock that walks a file's tempo map.

use crate::{phase, MidiFile, Position};

/// The highest frame rate counted exactly. With 24 bits of tempo and 15 of division, it keeps
/// every product below under 2^60.
const MAX_RATE: u64 = 1 << 20;

/// A playhead through a [`MidiFile`]: where each frame falls, following the file's tempos.
///
/// # Exactness
///
/// It counts in integers, so it cannot drift. At `rate` frames a second and `micros` microseconds a
/// beat, and with `division` ticks a beat, the playhead's place in its beat is `num / den` with
/// `den = rate · micros · division`, and one frame adds `1_000_000 · division` to `num`. That step
/// does not depend on the tempo: `num` is time, in units of `1 / (rate · division)` microseconds.
/// So where a frame lands past a tempo change, or past the loop point, what is left over is carried
/// into the next stretch as it is, and the frame's place there is exact too.
///
/// Every method is allocation-free. All of them take the file, which must be the same one from call
/// to call; a different one needs a [`restart`](Self::restart).
#[derive(Clone, Debug, Default)]
pub struct Transport {
    rate: u64,
    beat: i32,
    num: u64,
    den: u64,
    /// What a frame adds to `num`; 0 while stopped.
    step: u64,
    /// The `num` at which something happens: the beat ends, or before that the tempo or the file.
    limit: u64,
    /// The tempo playing, as an index into the file's.
    tempo: usize,
    stopped: bool,
}

impl Transport {
    /// Go to the start of `file` and play from there at `rate` frames a second. A file with no
    /// length is stopped at its start.
    pub fn restart(&mut self, file: &MidiFile, rate: f32) {
        self.rate = frames_per_second(rate);
        self.stopped = file.end == 0;
        self.enter(file, 0, 0, 0);
        self.set_limit(file);
    }

    /// Whether this has been [restarted](Self::restart) at `rate`.
    pub fn runs_at(&self, rate: f32) -> bool {
        self.rate == frames_per_second(rate)
    }

    /// Whether the playhead has reached the end of the file and stays there.
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The next frame's position.
    pub fn position(&self) -> Position {
        Position {
            beat: self.beat,
            phase: if self.den == 0 {
                0.0
            } else {
                phase(self.num, self.den)
            },
        }
    }

    /// Write the phase of each frame from the next one on into `phases`, up to the frame before the
    /// beat changes, and return how many that is: at least one, unless `phases` is empty. Every
    /// frame written is in the beat [`position`](Self::position) gave before the call. At the end
    /// of the file the playhead goes back to the start when `looping` a file that
    /// [can loop](MidiFile::can_loop), and otherwise stops on the end.
    pub fn fill(&mut self, file: &MidiFile, looping: bool, phases: &mut [f32]) -> usize {
        if self.stopped || self.den == 0 {
            phases.fill(self.position().phase);
            return phases.len();
        }
        let mut written = 0;
        for out in phases {
            *out = phase(self.num, self.den);
            written += 1;
            self.num += self.step;
            if self.num >= self.limit {
                let beat = self.beat;
                self.pass_limit(file, looping);
                if self.beat != beat || self.stopped {
                    break;
                }
            }
        }
        written
    }

    /// Put the playhead `time` past `tick`, where tempo number `tempo` starts. Leaves `num` past the
    /// end of the beat where `time` reaches there.
    fn enter(&mut self, file: &MidiFile, tempo: usize, tick: u64, time: u64) {
        let division = u64::from(file.division);
        let per_tick = self.rate * u64::from(file.tempos[tempo].micros);
        self.tempo = tempo;
        self.den = per_tick * division;
        self.step = 1_000_000 * division;
        self.beat = (tick / division) as i32;
        self.num = tick % division * per_tick + time;
    }

    /// Where the tempo playing ends: the tick, and the beat and `num` it is at under that tempo.
    fn boundary(&self, file: &MidiFile) -> (u64, i32, u64) {
        let division = u64::from(file.division);
        let per_tick = self.rate * u64::from(file.tempos[self.tempo].micros);
        let tick = file
            .tempos
            .get(self.tempo + 1)
            .map_or(file.end, |t| t.start);
        (tick, (tick / division) as i32, tick % division * per_tick)
    }

    fn set_limit(&mut self, file: &MidiFile) {
        let (_, beat, num) = self.boundary(file);
        self.limit = if beat == self.beat { num } else { self.den };
    }

    /// Settle a `num` that reached `limit`: into the beat, tempo or pass of the file it falls in.
    fn pass_limit(&mut self, file: &MidiFile, looping: bool) {
        loop {
            let beat = i64::from(self.beat) + (self.num / self.den) as i64;
            let num = self.num % self.den;
            let (tick, end_beat, end_num) = self.boundary(file);
            let end_beat = i64::from(end_beat);
            if (beat, num) < (end_beat, end_num) {
                self.beat = beat as i32;
                self.num = num;
                self.set_limit(file);
                return;
            }
            let over = (beat - end_beat) as u64 * self.den + num - end_num;
            if self.tempo + 1 < file.tempos.len() {
                self.enter(file, self.tempo + 1, tick, over);
            } else if looping && file.can_loop() {
                // At a frame rate under 100 a file can be passed over whole times in a frame.
                let pass = file.duration * u128::from(self.rate);
                let over = u64::try_from(u128::from(over) % pass).unwrap_or(0);
                self.enter(file, 0, 0, over);
            } else {
                // Stated in ticks, the ratio the end's own position is made from.
                self.stopped = true;
                self.beat = end_beat as i32;
                self.num = tick % u64::from(file.division);
                self.den = u64::from(file.division);
                return;
            }
        }
    }
}

fn frames_per_second(rate: f32) -> u64 {
    // Rounded by hand: `f32::round` needs `std`. A NaN or negative rate casts to 0.
    ((rate + 0.5) as u64).clamp(1, MAX_RATE)
}
