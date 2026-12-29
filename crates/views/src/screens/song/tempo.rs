//! The song page's tap tempo: a button the listener taps along with the
//! beat, naming a tempo for a track the provider gave none for — YouTube
//! Music never does — or overruling the one it gave. Saving keeps the
//! tempo and where a beat falls, so the track's joins can count their
//! fade in bars and line their beats up.

use std::time::Instant;

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window, div};
use i18n::t;
use music::Track;
use state::{BpmSource, Playback, Shelf, TapCounter, TrackBpm, rescale_bpm};
use ui::{ActiveTheme as _, Button, Label, Text};

/// The tap counter standing on a song's page, over whichever song the
/// page shows. A count belongs to the song it was tapped on: opening
/// another song forgets it rather than saving one song's tempo against
/// another.
pub(crate) struct TempoTap {
    playback: Entity<Playback>,
    track: Option<Track>,
    counter: TapCounter,
    /// The tempo the taps name, once they name one, as corrected by the
    /// double and half buttons since.
    measured: Option<TrackBpm>,
    /// When the count's first tap landed, the clock later taps count from.
    started: Option<Instant>,
}

impl TempoTap {
    pub(crate) fn new(playback: Entity<Playback>) -> Self {
        Self {
            playback,
            track: None,
            counter: TapCounter::new(),
            measured: None,
            started: None,
        }
    }

    /// Stands the counter over `track`, forgetting a count tapped on
    /// another song and reading the saved tempos for this one's shelf.
    pub(crate) fn show(&mut self, track: Option<Track>, cx: &mut Context<Self>) {
        let same = self.track.as_ref().and_then(|held| held.id.as_ref())
            == track.as_ref().and_then(|shown| shown.id.as_ref());
        if !same {
            self.counter.clear();
            self.measured = None;
            self.started = None;
        }
        if let Some(id) = track.as_ref().and_then(|shown| shown.id.as_ref()) {
            let shelf = Shelf::of_track(id);
            self.playback
                .update(cx, |playback, cx| playback.ensure_bpms(shelf, cx));
        }
        self.track = track;
        cx.notify();
    }

    /// One tap along with the beat. The phase is only worth keeping
    /// while this song is the one playing: tapped against silence or
    /// another song, the tempo still counts and the phase does not.
    fn tap(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.track.clone() else {
            return;
        };
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        let at = now.duration_since(started).as_secs_f64();
        let (playing, position) = {
            let playback = self.playback.read(cx);
            (
                playback.track().and_then(|held| held.id.as_ref()) == track.id.as_ref(),
                playback.live_position().as_secs_f64(),
            )
        };
        self.counter.tap(at, position);
        // a count that started over restarts its clock with it
        if self.counter.taps() == 1 {
            self.started = Some(now);
        }
        self.measured = self.counter.estimate().map(|mut tempo| {
            if !playing {
                tempo.phase_secs = None;
            }
            tempo
        });
        cx.notify();
    }

    fn rescale(&mut self, factor: f64, cx: &mut Context<Self>) {
        if let Some(tempo) = self.measured.and_then(|tempo| rescale_bpm(tempo, factor)) {
            self.measured = Some(tempo);
            cx.notify();
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let (Some(track), Some(tempo)) = (self.track.clone(), self.measured) else {
            return;
        };
        self.playback.update(cx, |playback, cx| {
            playback.save_tapped_bpm(&track, tempo, cx);
        });
        self.counter.clear();
        self.measured = None;
        self.started = None;
        cx.notify();
    }

    fn clear_saved(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.track.clone() else {
            return;
        };
        self.playback.update(cx, |playback, cx| {
            playback.delete_tapped_bpm(&track, cx);
        });
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.counter.clear();
        self.measured = None;
        self.started = None;
        cx.notify();
    }
}

impl Render for TempoTap {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let Some(track) = self.track.clone().filter(|track| track.id.is_some()) else {
            return div().into_any_element();
        };
        let saved = self.playback.read(cx).tempo_of(&track, cx);
        let standing = match saved {
            Some(tempo) if tempo.source == BpmSource::Tapped => {
                t!("song-tempo-tapped", value = tempo.bpm.round())
            }
            Some(tempo) => t!("song-tempo-provider", value = tempo.bpm.round()),
            None => t!("song-tempo-none"),
        };
        let measured = self.measured;
        let taps = self.counter.taps();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new(t!("song-tempo-tap"))
                            .spoken("song-tempo-tap-label")
                            .text_size(theme.text(Text::Body)),
                    )
                    .child(
                        div()
                            .text_size(theme.text(Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(t!("song-tempo-tap-detail")),
                    )
                    .child(
                        div()
                            .text_size(theme.text(Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(standing),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("song-tempo-tap-button")
                            .primary()
                            .large()
                            .label(match measured {
                                Some(tempo) => {
                                    t!("unit-bpm", value = tempo.bpm.round())
                                }
                                None => t!("song-tempo-tap"),
                            })
                            .name(t!("song-tempo-tap"))
                            .on_click(cx.listener(|this, _, _, cx| this.tap(cx))),
                    )
                    .when(taps > 0, |row| {
                        row.child(
                            div()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(t!("song-tempo-taps", count = taps as i64)),
                        )
                    })
                    .child(
                        Button::new("song-tempo-double")
                            .secondary()
                            .label(t!("song-tempo-double"))
                            .name(t!("song-tempo-double"))
                            .disabled(measured.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.rescale(2.0, cx))),
                    )
                    .child(
                        Button::new("song-tempo-half")
                            .secondary()
                            .label(t!("song-tempo-half"))
                            .name(t!("song-tempo-half"))
                            .disabled(measured.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.rescale(0.5, cx))),
                    )
                    .child(
                        Button::new("song-tempo-save")
                            .secondary()
                            .label(t!("song-tempo-save"))
                            .name(t!("song-tempo-save"))
                            .disabled(measured.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(
                        Button::new("song-tempo-reset")
                            .secondary()
                            .quiet()
                            .label(t!("song-tempo-reset"))
                            .name(t!("song-tempo-reset"))
                            .disabled(taps == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
                    )
                    .when(
                        saved.is_some_and(|tempo| tempo.source == BpmSource::Tapped),
                        |row| {
                            row.child(
                                Button::new("song-tempo-clear")
                                    .secondary()
                                    .quiet()
                                    .label(t!("song-tempo-clear"))
                                    .name(t!("song-tempo-clear"))
                                    .on_click(cx.listener(|this, _, _, cx| this.clear_saved(cx))),
                            )
                        },
                    ),
            )
            .into_any_element()
    }
}
