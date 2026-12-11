//! The Seat's sound in the Control Center: its volume row, a mute button
//! whose icon shows the volume, a slider and the volume in percent. The
//! wheel over the row nudges the volume; while the Control Center is
//! open, the arrow keys nudge it and `M` mutes it. The speaker hears each
//! change at once ([`ShellAction::SetAudio`]).

use super::{ShellAction, WindowManager};
use crate::audio::MAX_VOLUME;
use crate::damage::Rect;
use crate::ui::icons::Glyph;

/// The mute button's square, at the row's left edge: snug around its
/// icon, so the icon lines up with the tiles above.
const VOLUME_BUTTON: i32 = 24;
/// Where the track's center line starts past the mute button: its round
/// end then shows about 10 pixels after the speaker drawn inside it.
const TRACK_INSET: i32 = 7;
/// The gap between the track's round end and the percentage's column.
const TRACK_GAP: i32 = 12;
/// The room the percentage takes, right-aligned at the row's right edge:
/// `100%` whole in the shell's fonts across macOS and Linux, so the slider
/// never moves as the number changes.
const PERCENT_WIDTH: i32 = 42;
/// The slider's thumb and its track's thickness.
pub const VOLUME_THUMB: i32 = 14;
pub const VOLUME_TRACK: i32 = 4;
/// What a wheel notch, an arrow key or a scroll step moves the volume by.
const STEP: u8 = 5;
/// The volume unmuting at zero restores, until another was chosen.
pub(super) const RESTORED_VOLUME: u8 = 50;
/// The most the volume is shown as half or less, with one wave.
const LOW_VOLUME: u8 = 50;

/// The volume row's parts on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeRow {
    /// The mute button, at its left.
    pub mute: Rect,
    /// The slider's track, its thumb's center's whole travel.
    pub track: Rect,
    /// Where a press sets the volume: the track and around it.
    pub slider: Rect,
    /// The percentage, right-aligned in it, at the row's right.
    pub percent: Rect,
}

/// The widest the percentage may draw: its column and the gap before it,
/// so the bitmap font's wider `100%`, four 12 pixel cells, still shows
/// whole.
pub const PERCENT_ROOM: i32 = PERCENT_WIDTH + TRACK_GAP;

impl VolumeRow {
    /// The row filling `row`: the mute button, then the slider, then the
    /// percentage.
    #[must_use]
    pub fn new(row: Rect) -> Self {
        let middle = row.y() + row.height() / 2;
        let mute = Rect::new_clamped(
            row.x(),
            middle - VOLUME_BUTTON / 2,
            VOLUME_BUTTON,
            VOLUME_BUTTON,
        );
        let percent = Rect::new_clamped(
            row.right() - PERCENT_WIDTH,
            row.y(),
            PERCENT_WIDTH,
            row.height(),
        );
        let slider = Rect::new_clamped(
            mute.right(),
            row.y(),
            percent.x() - mute.right(),
            row.height(),
        );
        let left = mute.right() + TRACK_INSET;
        let track = Rect::new_clamped(
            left,
            middle - VOLUME_TRACK / 2,
            percent.x() - TRACK_GAP - VOLUME_TRACK / 2 - left,
            VOLUME_TRACK,
        );
        Self {
            mute,
            track,
            slider,
            percent,
        }
    }

    /// Where the thumb's center is at `volume`.
    #[must_use]
    pub fn thumb_x(&self, volume: u8) -> i32 {
        self.track.x() + self.track.width() * i32::from(volume.min(MAX_VOLUME)) / 100
    }

    /// The volume the slider sets at `x`: along the track, rounded.
    fn volume_at(&self, x: i32) -> u8 {
        let width = self.track.width().max(1);
        let along = (x - self.track.x()).clamp(0, width);
        let volume = (along * 200 + width) / (2 * width);
        u8::try_from(volume).unwrap_or(MAX_VOLUME).min(MAX_VOLUME)
    }
}

impl WindowManager {
    /// The volume, from 0 to 100, kept while muted.
    #[must_use]
    pub const fn volume(&self) -> u8 {
        self.volume
    }

    /// Whether the Seat's sound is muted.
    #[must_use]
    pub const fn is_muted(&self) -> bool {
        self.muted
    }

    /// Whether nothing is heard: muted, or at zero.
    #[must_use]
    pub const fn is_silent(&self) -> bool {
        self.muted || self.volume == 0
    }

    /// The mute button's icon: muted, or one wave or two by the volume.
    #[must_use]
    pub const fn audio_glyph(&self) -> Glyph {
        if self.is_silent() {
            Glyph::VolumeMuted
        } else if self.volume <= LOW_VOLUME {
            Glyph::VolumeLow
        } else {
            Glyph::VolumeHigh
        }
    }

    /// Whether the slider follows the pointer.
    #[must_use]
    pub const fn is_dragging_volume(&self) -> bool {
        matches!(self.drag, Some(super::Drag::VolumeSlider))
    }

    /// The slider pressed follows the pointer to `x`: the volume is where
    /// it is along the track, heard.
    pub(super) fn slide_volume(&mut self, x: i32) -> Option<ShellAction> {
        let volume = self.control_center_card().volume.volume_at(x);
        self.set_audio(false, volume)
    }

    /// Moves the volume `steps` of [`STEP`] up, or down when negative,
    /// within 0 to 100; up turns a muted sound back on.
    pub(super) fn nudge_volume(&mut self, steps: i32) -> Option<ShellAction> {
        let delta = steps.saturating_mul(i32::from(STEP));
        let volume = (i32::from(self.volume) + delta).clamp(0, i32::from(MAX_VOLUME));
        let volume = u8::try_from(volume).unwrap_or(MAX_VOLUME);
        let muted = self.muted && steps <= 0;
        self.set_audio(muted, volume)
    }

    /// Mutes the sound, or turns it back on: at the last volume chosen
    /// above zero when it was at zero, so it is always heard.
    pub(super) fn toggle_mute(&mut self) -> Option<ShellAction> {
        if self.is_silent() {
            let volume = if self.volume == 0 {
                self.restore_volume
            } else {
                self.volume
            };
            self.set_audio(false, volume)
        } else {
            self.set_audio(true, self.volume)
        }
    }

    /// Mutes the sound or not, at `volume`: the Control Center shows it,
    /// and the speaker hears it, unless nothing changed.
    pub(super) fn set_audio(&mut self, muted: bool, volume: u8) -> Option<ShellAction> {
        let volume = volume.min(MAX_VOLUME);
        if (self.muted, self.volume) == (muted, volume) {
            return None;
        }
        self.muted = muted;
        self.volume = volume;
        if volume > 0 {
            self.restore_volume = volume;
        }
        self.damage_control_center();
        Some(ShellAction::SetAudio { muted, volume })
    }
}
