//! A track's tempo as the listener tapped it out, kept in `state.sqlite`
//! under the same scope its mix pairs are kept under. Providers hand over
//! a BPM only sometimes — YouTube Music never does — so a tapped value
//! stands in where the provider gave none, and wins where it gave one the
//! listener disagrees with. The beat phase rides along: where in the
//! track a beat falls, so a join can line the two tracks' beats up
//! rather than only counting bars. The table is this crate's own, made
//! on first use, since the shared schema in sonora-core has no place for
//! a value only this app's listener measured.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use music::Transition;
use rusqlite::{Connection, params};
use storage::Database;

use crate::mix_transitions::MAX_FADE_SECONDS;

/// The slowest and fastest tempo a tap measurement may stand as, in beats
/// per minute. Outside these a tap is a slip or a double-tap, not a tempo.
pub const MIN_BPM: f64 = 40.0;
pub const MAX_BPM: f64 = 240.0;
/// How long a tap may wait for the next before the count starts over, in
/// seconds. Two seconds is slower than the slowest tempo kept, so a gap
/// past it is the listener stopping, not a beat.
const TAP_RESET_SECONDS: f64 = 2.0;
/// The taps a measurement needs before it names a tempo: three intervals,
/// so one slipped tap cannot carry the median on its own.
const MIN_TAPS: usize = 4;
/// How far a join may bend the incoming track's tempo to meet the
/// outgoing one's, as a ratio either way. Past a turntable's usual
/// pitch range the bend is heard as the wrong speed rather than as a
/// match, so a wider gap joins at the incoming track's own tempo.
const MAX_TEMPO_BEND: f64 = 0.06;

/// Where a track's tempo came from, as shown beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BpmSource {
    /// The provider's own metadata.
    Provider,
    /// Tapped out by the listener and saved.
    Tapped,
}

/// One track's tempo: beats per minute, and where a beat falls in the
/// track, in seconds from its start, when that is known. A tapped tempo
/// knows its phase; a provider's does not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackBpm {
    pub bpm: f64,
    pub phase_secs: Option<f64>,
    pub source: BpmSource,
}

impl TrackBpm {
    /// The provider's tempo, with no phase.
    pub fn provider(bpm: f32) -> Option<Self> {
        let bpm = f64::from(bpm);
        sane(bpm).then_some(Self {
            bpm,
            phase_secs: None,
            source: BpmSource::Provider,
        })
    }

    /// One beat's length, in seconds.
    pub fn beat_seconds(&self) -> f64 {
        60.0 / self.bpm
    }

    /// One bar of four beats, in seconds.
    pub fn bar_seconds(&self) -> f64 {
        self.beat_seconds() * 4.0
    }
}

/// Whether `bpm` is a tempo at all, rather than a slip or a stale row.
fn sane(bpm: f64) -> bool {
    bpm.is_finite() && (MIN_BPM..=MAX_BPM).contains(&bpm)
}

/// A tempo being tapped out: the taps so far, each with when it landed
/// and where the track stood then. The estimate is the median interval,
/// so one early or late tap among many moves it barely.
#[derive(Clone, Debug, Default)]
pub struct TapCounter {
    taps: Vec<(f64, f64)>,
}

impl TapCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many taps the count holds.
    pub fn taps(&self) -> usize {
        self.taps.len()
    }

    /// Forgets every tap.
    pub fn clear(&mut self) {
        self.taps.clear();
    }

    /// Records a tap `at` seconds into the count's own clock, with the
    /// track standing at `position` seconds. A tap after a long quiet
    /// starts the count over, as does one landing before the last.
    pub fn tap(&mut self, at: f64, position: f64) {
        if let Some((last, _)) = self.taps.last()
            && (at - last > TAP_RESET_SECONDS || at <= *last)
        {
            self.taps.clear();
        }
        self.taps.push((at, position));
    }

    /// The tempo the taps name, once there are enough of them. The phase
    /// is the last tap's place in the track folded into one beat, so it
    /// says where a beat falls without naming which beat it was.
    pub fn estimate(&self) -> Option<TrackBpm> {
        if self.taps.len() < MIN_TAPS {
            return None;
        }
        let mut intervals: Vec<f64> = self
            .taps
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .collect();
        intervals.sort_by(f64::total_cmp);
        let median = match intervals.len() % 2 {
            1 => intervals[intervals.len() / 2],
            _ => (intervals[intervals.len() / 2 - 1] + intervals[intervals.len() / 2]) / 2.0,
        };
        let bpm = 60.0 / median;
        if !sane(bpm) {
            return None;
        }
        let (_, position) = *self.taps.last()?;
        Some(TrackBpm {
            bpm,
            phase_secs: Some(position.rem_euclid(60.0 / bpm)),
            source: BpmSource::Tapped,
        })
    }
}

/// The same tempo counted twice or half as fast, for the listener who
/// tapped every other beat or every eighth note. The phase folds into
/// the new beat, so the beats it names are still beats. `None` when the
/// result would leave the tempos a measurement may stand as.
pub fn rescale(tempo: TrackBpm, factor: f64) -> Option<TrackBpm> {
    let bpm = tempo.bpm * factor;
    sane(bpm).then(|| TrackBpm {
        bpm,
        phase_secs: tempo.phase_secs.map(|phase| phase.rem_euclid(60.0 / bpm)),
        source: tempo.source,
    })
}

/// The speed the incoming track plays at through a join so its beats
/// land on the outgoing track's: the outgoing tempo over the incoming
/// one. A tempo counted at half or double time is read that way too —
/// a 70 BPM track against a 140 BPM one is already matched — and the
/// reading nearest the incoming track's own tempo wins. A bend wider
/// than a turntable's pitch range is no bend at all: the incoming
/// track keeps its own tempo rather than arriving at the wrong speed.
pub fn tempo_speed(from: TrackBpm, to: TrackBpm) -> f32 {
    let readings = [1.0, 0.5, 2.0].map(|counted| from.bpm / (to.bpm * counted));
    let nearest = readings
        .into_iter()
        .min_by(|a, b| (a - 1.0).abs().total_cmp(&(b - 1.0).abs()))
        .unwrap_or(1.0);
    match (nearest - 1.0).abs() <= MAX_TEMPO_BEND {
        true => nearest as f32,
        false => 1.0,
    }
}

/// A join plan with its fade counted in bars of the outgoing track, the
/// incoming track bent to the outgoing one's tempo through the fade
/// where the two are near enough to meet, and, where both phases are
/// known and the pair was not shaped by hand, the incoming track
/// started a fraction of a beat later so its beats land on the
/// outgoing track's. The fade rounds to whole bars of four beats,
/// never to nothing while it was something, and never past the longest
/// fade a pair may take. A hand-shaped pair keeps its edges exactly
/// where they were put: its fade's length is rounded and its tempo is
/// bent, since neither moves an edge the listener placed. Without a
/// tempo on both sides the plan stands as it was.
pub fn beat_aligned(
    plan: Transition,
    from: Option<TrackBpm>,
    to: Option<TrackBpm>,
    from_duration: Duration,
    to_duration: Duration,
    hand_shaped: bool,
) -> Transition {
    let (Some(from), Some(to)) = (from, to) else {
        return plan;
    };
    let mut plan = plan;
    // the bend holds only while the fade mixes; a join with no fade has
    // no span to bend over and takes the incoming track as it stands
    if !plan.fade.is_zero() {
        plan.to_speed = tempo_speed(from, to);
    }
    let fade = plan.fade.as_secs_f64();
    if fade > 0.0 {
        let bar = from.bar_seconds();
        let bars = (fade / bar).round().max(1.0);
        plan.fade = Duration::from_secs_f64((bars * bar).min(MAX_FADE_SECONDS));
    }
    if hand_shaped {
        return plan;
    }
    let (Some(from_phase), Some(to_phase)) = (from.phase_secs, to.phase_secs) else {
        return plan;
    };
    if from_duration.is_zero() {
        return plan;
    }
    // where the fade starts in the outgoing track, and how far through
    // its beat that stands
    let fade_start =
        from_duration.as_secs_f64() - plan.end_trim.as_secs_f64() - plan.fade.as_secs_f64();
    let through = (fade_start - from_phase).rem_euclid(from.beat_seconds()) / from.beat_seconds();
    // the incoming track starts at its offset when the fade starts, so
    // holding it back by under one of its beats puts the same fraction
    // of its beat at that moment
    let shift = (through * to.beat_seconds() + to_phase - plan.start_offset.as_secs_f64())
        .rem_euclid(to.beat_seconds());
    let start = plan.start_offset.as_secs_f64() + shift;
    if to_duration.is_zero() || start < to_duration.as_secs_f64() {
        plan.start_offset = Duration::from_secs_f64(start);
    }
    plan
}

/// Every tapped tempo one scope holds, by track id.
pub type TrackBpms = HashMap<String, TrackBpm>;

/// The `track_bpm` table in `state.sqlite`.
#[derive(Clone)]
pub struct TrackBpmStore {
    database: Database,
}

impl TrackBpmStore {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    fn open(&self) -> Result<Connection> {
        let connection = self.database.open().context("cannot open track tempos")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS track_bpm (\
                scope TEXT NOT NULL, \
                provider TEXT NOT NULL, \
                track_id TEXT NOT NULL, \
                bpm REAL NOT NULL, \
                phase_secs REAL, \
                source TEXT NOT NULL, \
                updated_at INTEGER NOT NULL, \
                PRIMARY KEY (scope, provider, track_id))",
        )?;
        Ok(connection)
    }

    /// Every tapped tempo one scope holds, for playback to judge joins
    /// against without asking the database at each one.
    pub fn load(&self, scope: &str, provider: &str) -> Result<TrackBpms> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT track_id, bpm, phase_secs FROM track_bpm \
             WHERE scope = ?1 AND provider = ?2",
        )?;
        let rows = statement.query_map(params![scope, provider], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, Option<f64>>(2)?,
            ))
        })?;
        let mut tempos = TrackBpms::new();
        for row in rows {
            let (track_id, bpm, phase_secs) = row?;
            if sane(bpm) {
                tempos.insert(
                    track_id,
                    TrackBpm {
                        bpm,
                        phase_secs: phase_secs.filter(|phase| phase.is_finite() && *phase >= 0.0),
                        source: BpmSource::Tapped,
                    },
                );
            }
        }
        Ok(tempos)
    }

    /// Saves one track's tapped tempo, replacing whatever it had.
    pub fn save(
        &self,
        scope: &str,
        provider: &str,
        track_id: &str,
        tempo: &TrackBpm,
    ) -> Result<()> {
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        self.open()?.execute(
            "INSERT INTO track_bpm \
                (scope, provider, track_id, bpm, phase_secs, source, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'tap', ?6) \
             ON CONFLICT (scope, provider, track_id) DO UPDATE SET \
                bpm = excluded.bpm, phase_secs = excluded.phase_secs, \
                source = excluded.source, updated_at = excluded.updated_at",
            params![
                scope,
                provider,
                track_id,
                tempo.bpm,
                tempo.phase_secs,
                updated_at
            ],
        )?;
        Ok(())
    }

    /// Forgets one track's tapped tempo, so the provider's stands again.
    pub fn delete(&self, scope: &str, provider: &str, track_id: &str) -> Result<()> {
        self.open()?.execute(
            "DELETE FROM track_bpm \
             WHERE scope = ?1 AND provider = ?2 AND track_id = ?3",
            params![scope, provider, track_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use music::TransitionCurve;

    use super::*;

    fn tapped(bpm: f64, phase: f64) -> TrackBpm {
        TrackBpm {
            bpm,
            phase_secs: Some(phase),
            source: BpmSource::Tapped,
        }
    }

    #[test]
    fn steady_taps_name_their_tempo_and_phase() {
        // 120 BPM is a tap every half second; the track stands at 10.25s
        // on the last tap, a quarter second into its beat
        let mut counter = TapCounter::new();
        for tap in 0..8 {
            counter.tap(tap as f64 * 0.5, 6.75 + tap as f64 * 0.5);
        }
        let estimate = counter.estimate().unwrap();
        assert_eq!(estimate.bpm, 120.0);
        assert_eq!(estimate.phase_secs, Some(0.25));
        assert_eq!(estimate.source, BpmSource::Tapped);
    }

    #[test]
    fn one_slipped_tap_barely_moves_the_median() {
        let mut counter = TapCounter::new();
        for at in [0.0, 0.5, 1.0, 1.2, 2.0, 2.5, 3.0, 3.5] {
            counter.tap(at, at);
        }
        let estimate = counter.estimate().unwrap();
        assert_eq!(estimate.bpm, 120.0);
    }

    #[test]
    fn too_few_taps_name_no_tempo() {
        let mut counter = TapCounter::new();
        for tap in 0..3 {
            counter.tap(tap as f64 * 0.5, tap as f64 * 0.5);
        }
        assert_eq!(counter.estimate(), None);
    }

    #[test]
    fn a_long_quiet_starts_the_count_over() {
        let mut counter = TapCounter::new();
        for tap in 0..6 {
            counter.tap(tap as f64 * 0.5, tap as f64 * 0.5);
        }
        counter.tap(10.0, 10.0);
        assert_eq!(counter.taps(), 1);
        assert_eq!(counter.estimate(), None);
    }

    #[test]
    fn taps_after_a_long_quiet_name_the_tempo_again() {
        // the clock keeps running across the quiet, so the resumed count
        // is tapped at ever later times and names its tempo like a fresh
        // count would
        let mut counter = TapCounter::new();
        for tap in 0..6 {
            counter.tap(tap as f64 * 0.5, tap as f64 * 0.5);
        }
        for tap in 0..8 {
            counter.tap(10.0 + tap as f64 * 0.5, 10.25 + tap as f64 * 0.5);
        }
        assert_eq!(counter.taps(), 8);
        let estimate = counter.estimate().unwrap();
        assert_eq!(estimate.bpm, 120.0);
        assert_eq!(estimate.phase_secs, Some(0.25));
    }

    #[test]
    fn rescaling_folds_the_phase_into_the_new_beat() {
        let doubled = rescale(tapped(60.0, 0.75), 2.0).unwrap();
        assert_eq!(doubled.bpm, 120.0);
        assert_eq!(doubled.phase_secs, Some(0.25));
        let halved = rescale(tapped(120.0, 0.25), 0.5).unwrap();
        assert_eq!(halved.bpm, 60.0);
        assert_eq!(halved.phase_secs, Some(0.25));
        // past the fastest tempo a measurement may stand as
        assert_eq!(rescale(tapped(200.0, 0.0), 2.0), None);
    }

    fn plan(fade: f64) -> Transition {
        Transition {
            fade: Duration::from_secs_f64(fade),
            curve: TransitionCurve::EqualPower,
            start_offset: Duration::ZERO,
            end_trim: Duration::ZERO,
            from_gain_db: 0.0,
            to_gain_db: 0.0,
            to_speed: 1.0,
        }
    }

    #[test]
    fn a_fade_rounds_to_whole_bars_of_the_outgoing_track() {
        // 120 BPM: a bar is two seconds, so five seconds rounds to six
        let aligned = beat_aligned(
            plan(5.0),
            Some(tapped(120.0, 0.0)),
            Some(tapped(120.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(6));
        // a fade shorter than a bar still takes one whole bar
        let aligned = beat_aligned(
            plan(0.5),
            Some(tapped(120.0, 0.0)),
            Some(tapped(120.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(2));
        // no fade stays no fade
        let aligned = beat_aligned(
            plan(0.0),
            Some(tapped(120.0, 0.0)),
            Some(tapped(120.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::ZERO);
    }

    #[test]
    fn a_fade_never_rounds_past_the_longest_a_pair_may_take() {
        // 40 BPM: a bar is six seconds, so twelve seconds is two bars
        // and eleven rounds up to them rather than past the cap
        let aligned = beat_aligned(
            plan(11.0),
            Some(tapped(40.0, 0.0)),
            Some(tapped(40.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(12));
    }

    #[test]
    fn the_incoming_track_shifts_under_one_beat_to_land_on_the_grid() {
        // both at 120 BPM, the outgoing track's beats on the half second
        // and the incoming one's a quarter second late; the fade starts
        // six seconds before a three-minute track ends, on a beat, so
        // the incoming track waits a quarter second for its own beat
        let aligned = beat_aligned(
            plan(5.0),
            Some(tapped(120.0, 0.0)),
            Some(tapped(120.0, 0.25)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(6));
        assert_eq!(aligned.start_offset, Duration::from_secs_f64(0.25));
    }

    #[test]
    fn a_hand_shaped_pair_keeps_its_edges_where_they_were_put() {
        let mut shaped = plan(5.0);
        shaped.start_offset = Duration::from_secs(30);
        shaped.end_trim = Duration::from_secs(10);
        let aligned = beat_aligned(
            shaped,
            Some(tapped(120.0, 0.0)),
            Some(tapped(120.0, 0.25)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            true,
        );
        // the fade still counts in bars; neither edge moves
        assert_eq!(aligned.fade, Duration::from_secs(6));
        assert_eq!(aligned.start_offset, Duration::from_secs(30));
        assert_eq!(aligned.end_trim, Duration::from_secs(10));
    }

    #[test]
    fn without_a_tempo_on_both_sides_the_plan_stands() {
        let aligned = beat_aligned(
            plan(5.0),
            Some(tapped(120.0, 0.0)),
            None,
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(5));
        assert_eq!(aligned.start_offset, Duration::ZERO);
    }

    #[test]
    fn a_provider_tempo_rounds_the_fade_but_shifts_nothing() {
        // no phase on the incoming side: bars yes, grid no
        let aligned = beat_aligned(
            plan(5.0),
            Some(tapped(120.0, 0.0)),
            TrackBpm::provider(120.0),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.fade, Duration::from_secs(6));
        assert_eq!(aligned.start_offset, Duration::ZERO);
    }

    #[test]
    fn the_incoming_tempo_bends_to_meet_the_outgoing_one() {
        // 126 against 120: a twentieth faster through the fade
        let aligned = beat_aligned(
            plan(5.0),
            Some(tapped(126.0, 0.0)),
            Some(tapped(120.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert!(
            (aligned.to_speed - 1.05).abs() < 1e-6,
            "{}",
            aligned.to_speed
        );
        // and slower the other way round
        assert!((tempo_speed(tapped(120.0, 0.0), tapped(126.0, 0.0)) - 120.0 / 126.0).abs() < 1e-6);
        // the same tempo needs no bend
        assert_eq!(tempo_speed(tapped(120.0, 0.0), tapped(120.0, 0.0)), 1.0);
    }

    #[test]
    fn a_bend_past_the_pitch_range_keeps_the_incoming_tempo() {
        // 140 against 120 is a sixth faster: heard as the wrong speed
        assert_eq!(tempo_speed(tapped(140.0, 0.0), tapped(120.0, 0.0)), 1.0);
        // just inside the range still bends, just outside does not
        assert!(tempo_speed(tapped(127.0, 0.0), tapped(120.0, 0.0)) > 1.0);
        assert_eq!(tempo_speed(tapped(128.0, 0.0), tapped(120.0, 0.0)), 1.0);
    }

    #[test]
    fn half_and_double_time_read_as_already_matched() {
        // counted at half time against double time, the beats already land
        assert_eq!(tempo_speed(tapped(140.0, 0.0), tapped(70.0, 0.0)), 1.0);
        assert_eq!(tempo_speed(tapped(70.0, 0.0), tapped(140.0, 0.0)), 1.0);
        // near half time bends by the near reading, not the far one
        let speed = tempo_speed(tapped(142.0, 0.0), tapped(70.0, 0.0));
        assert!((speed - 142.0 / 140.0).abs() < 1e-6, "{speed}");
    }

    #[test]
    fn a_hand_shaped_pair_still_bends_and_a_cut_does_not() {
        let mut shaped = plan(5.0);
        shaped.start_offset = Duration::from_secs(30);
        let aligned = beat_aligned(
            shaped,
            Some(tapped(126.0, 0.0)),
            Some(tapped(120.0, 0.25)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            true,
        );
        assert!(
            (aligned.to_speed - 1.05).abs() < 1e-6,
            "{}",
            aligned.to_speed
        );
        assert_eq!(aligned.start_offset, Duration::from_secs(30));
        // no fade, no span to bend over
        let aligned = beat_aligned(
            plan(0.0),
            Some(tapped(126.0, 0.0)),
            Some(tapped(120.0, 0.0)),
            Duration::from_secs(180),
            Duration::from_secs(180),
            false,
        );
        assert_eq!(aligned.to_speed, 1.0);
    }

    #[test]
    fn a_saved_tempo_loads_back_and_deletes() {
        let root = tempfile::tempdir().unwrap();
        let store = TrackBpmStore::new(Database::at(root.path().join("state.sqlite")));
        store
            .save("youtube:me", "youtube", "abc", &tapped(128.0, 0.125))
            .unwrap();
        // another account's tempo for the same track is a different one
        store
            .save("youtube:other", "youtube", "abc", &tapped(64.0, 0.0))
            .unwrap();
        let tempos = store.load("youtube:me", "youtube").unwrap();
        assert_eq!(tempos.len(), 1);
        assert_eq!(tempos["abc"], tapped(128.0, 0.125));

        store.delete("youtube:me", "youtube", "abc").unwrap();
        assert!(store.load("youtube:me", "youtube").unwrap().is_empty());
        assert_eq!(store.load("youtube:other", "youtube").unwrap().len(), 1);
    }
}
