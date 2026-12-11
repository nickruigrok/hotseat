//! The Seat's sound on the taskbar: the audio button between the mode
//! pill and the clock, whose icon shows the volume, and its popover, a
//! small card with a mute button, a slider and the volume in percent. A
//! click on the button opens and closes the popover, a right click offers
//! `Mute` or `Unmute`, and the wheel over either nudges the volume. While
//! the popover is open, the arrow keys nudge it, `M` mutes and `Escape`
//! closes it; a press off it closes it too, as only one of the shell's
//! popovers is ever open. The speaker hears each change at once
//! ([`ShellAction::SetAudio`]).

use std::ops::ControlFlow;

use hotseat_proto::MouseButton;

use super::popover::{POPOVER_SHADOW, rise_area};
use super::{BAR, Drag, Hit, ShellAction, WindowManager};
use crate::audio::MAX_VOLUME;
use crate::damage::Rect;
use crate::ui::icons::Glyph;
use crate::ui::widgets::MENU_MARGIN;

/// The popover's card.
pub const VOLUME_SIZE: (i32, i32) = (242, 52);
/// The card's padding at its ends.
const PADDING: i32 = 12;
/// The mute button's square.
pub const VOLUME_BUTTON: i32 = 28;
/// The gap either side of the slider.
const GAP: i32 = 12;
/// The room the percentage takes: `100%` whole in any font the shell
/// draws with, the bitmap one's four 12 pixel cells the widest, so the
/// slider never moves as the number changes.
const PERCENT_WIDTH: i32 = 48;
/// The slider's thumb and its track's thickness.
pub const VOLUME_THUMB: i32 = 14;
pub const VOLUME_TRACK: i32 = 4;
/// What a wheel notch, an arrow key or a scroll step moves the volume by.
const STEP: u8 = 5;
/// The volume unmuting at zero restores, until another was chosen.
pub(super) const RESTORED_VOLUME: u8 = 50;
/// The most the volume is shown as half or less, with one wave.
const LOW_VOLUME: u8 = 50;

/// A part of the volume popover a click acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumePart {
    /// Mutes the sound, or turns it back on.
    Mute,
    /// Sets the volume where it is pressed, and follows the pointer.
    Slider,
}

/// The open volume popover: the part the pointer is over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumePopover {
    hovered: Option<VolumePart>,
}

impl VolumePopover {
    /// The part the pointer is over.
    #[must_use]
    pub const fn hovered(&self) -> Option<VolumePart> {
        self.hovered
    }
}

/// The volume popover's parts on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeLayout {
    /// The whole card.
    pub card: Rect,
    /// The mute button, at its left.
    pub mute: Rect,
    /// The slider's track, its thumb's center's whole travel.
    pub track: Rect,
    /// Where a press sets the volume: the track and around it.
    pub slider: Rect,
    /// The percentage, right-aligned in it, at the card's right.
    pub percent: Rect,
}

impl VolumeLayout {
    /// The part at `x`, `y`.
    #[must_use]
    pub fn part_at(&self, x: i32, y: i32) -> Option<VolumePart> {
        if self.mute.contains(x, y) {
            Some(VolumePart::Mute)
        } else if self.slider.contains(x, y) {
            Some(VolumePart::Slider)
        } else {
            None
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

    /// Where it draws, its shadow and rise included.
    #[must_use]
    pub fn area(&self, from_above: bool) -> Rect {
        rise_area(self.card, POPOVER_SHADOW, from_above)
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

    /// The audio button's icon: muted, or one wave or two by the volume.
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

    /// The open volume popover.
    #[must_use]
    pub const fn volume_popover(&self) -> Option<&VolumePopover> {
        self.volume_popover.get()
    }

    /// The open volume popover's parts.
    #[must_use]
    pub fn volume_layout(&self) -> Option<VolumeLayout> {
        self.volume_popover.get()?;
        self.volume_card()
    }

    /// The volume popover to draw, open or fading out, its parts and how
    /// far it has risen into place.
    #[must_use]
    pub fn drawn_volume(&self) -> Option<(&VolumePopover, VolumeLayout, f32)> {
        let popover = self.volume_popover.drawn()?;
        let rise = self.volume_popover.rise(self.now);
        (rise > 0.0).then_some((popover, self.volume_card()?, rise))
    }

    /// Whether the slider follows the pointer.
    #[must_use]
    pub const fn is_dragging_volume(&self) -> bool {
        matches!(self.drag, Some(Drag::VolumeSlider))
    }

    /// The popover's parts, off the audio button: centered on it, kept in
    /// the work area, above the taskbar at the foot and under it at the
    /// top.
    pub(super) fn volume_card(&self) -> Option<VolumeLayout> {
        let layout = self.taskbar_layout()?;
        let button = layout.audio?;
        let work = self.work_area();
        let (width, height) = VOLUME_SIZE;
        let center = button.x() + button.width() / 2;
        let x = (center - width / 2)
            .min(work.right() - MENU_MARGIN - width)
            .max(work.x() + MENU_MARGIN);
        let y = if self.popovers_from_above() {
            layout.bar.bottom() + MENU_MARGIN
        } else {
            layout.bar.y() - MENU_MARGIN - height
        };
        // On a very short screen it stays in the work area, its top first.
        let y = y.min(work.bottom() - height).max(work.y());
        let card = Rect::new_clamped(x, y, width, height);
        let middle = card.y() + height / 2;
        let mute = Rect::new_clamped(
            card.x() + PADDING,
            middle - VOLUME_BUTTON / 2,
            VOLUME_BUTTON,
            VOLUME_BUTTON,
        );
        let percent = Rect::new_clamped(
            card.right() - PADDING - PERCENT_WIDTH,
            card.y(),
            PERCENT_WIDTH,
            height,
        );
        let slider = Rect::new_clamped(
            mute.right() + GAP / 2,
            card.y() + 4,
            percent.x() - GAP / 2 - mute.right() - GAP / 2,
            height - 8,
        );
        let left = mute.right() + GAP + VOLUME_THUMB / 2;
        let track = Rect::new_clamped(
            left,
            middle - VOLUME_TRACK / 2,
            percent.x() - GAP - VOLUME_THUMB / 2 - left,
            VOLUME_TRACK,
        );
        Some(VolumeLayout {
            card,
            mute,
            track,
            slider,
            percent,
        })
    }

    /// A click on the audio button: opens the volume popover, closing any
    /// other, or closes it.
    pub(super) fn toggle_volume_popover(&mut self) {
        if self.volume_popover.is_open() {
            self.close_volume_popover();
            return;
        }
        self.dismiss_switcher();
        self.close_launcher_menu();
        self.close_context_menu();
        self.close_control_center();
        self.damage_volume();
        self.volume_popover.open(VolumePopover::default());
        let (x, y) = self.pointer;
        self.hover_volume_popover(x, y);
        self.damage_volume();
        self.damage_audio_button();
    }

    /// Closes the volume popover, which fades out from the next tick, and
    /// lets go of its slider.
    pub(super) fn close_volume_popover(&mut self) {
        if matches!(self.drag, Some(Drag::VolumeSlider)) {
            self.drag = None;
        }
        if self.volume_popover.is_open() {
            self.damage_volume();
            self.volume_popover.close(self.now);
            self.damage_volume();
            self.damage_audio_button();
        }
    }

    /// Lights the part under `x`, `y`.
    pub(super) fn hover_volume_popover(&mut self, x: i32, y: i32) {
        let hovered = self.volume_layout().and_then(|layout| layout.part_at(x, y));
        if let Some(popover) = self.volume_popover.get_mut()
            && popover.hovered != hovered
        {
            popover.hovered = hovered;
            self.damage_volume();
        }
    }

    /// A press on `hit` while the volume popover is open: on it, it takes
    /// the press, and the primary button mutes or sets the volume there,
    /// the slider then following the pointer until it is let go; a click
    /// on the audio button leaves it for the button to close; anywhere
    /// else, it closes, and the press goes on to do what it does.
    pub(super) fn press_volume_popover(
        &mut self,
        hit: Hit,
        (x, y): (i32, i32),
        button: MouseButton,
    ) -> ControlFlow<Option<ShellAction>> {
        let Some(layout) = self.volume_layout() else {
            return ControlFlow::Continue(());
        };
        match hit {
            Hit::Volume => {
                if button != MouseButton::Left {
                    return ControlFlow::Break(None);
                }
                ControlFlow::Break(match layout.part_at(x, y) {
                    Some(VolumePart::Mute) => self.toggle_mute(),
                    Some(VolumePart::Slider) => {
                        self.drag = Some(Drag::VolumeSlider);
                        // The thumb lifts as it is held, even pressed
                        // where the volume already is.
                        self.damage_volume();
                        self.slide_volume(x)
                    }
                    None => None,
                })
            }
            Hit::Audio if button == MouseButton::Left => ControlFlow::Continue(()),
            _ => {
                self.close_volume_popover();
                ControlFlow::Continue(())
            }
        }
    }

    /// The slider pressed follows the pointer to `x`: the volume is where
    /// it is along the track, heard.
    pub(super) fn slide_volume(&mut self, x: i32) -> Option<ShellAction> {
        let volume = self.volume_card()?.volume_at(x);
        self.set_audio(false, volume)
    }

    /// A key while the volume popover is open: `Escape` closes it, the
    /// arrows nudge the volume and `M` mutes it or turns it back on. The
    /// rest go on.
    pub(super) fn volume_key(&mut self, code: &str) -> ControlFlow<Option<ShellAction>> {
        match code {
            "Escape" => {
                self.close_volume_popover();
                ControlFlow::Break(None)
            }
            "ArrowLeft" | "ArrowDown" => ControlFlow::Break(self.nudge_volume(-1)),
            "ArrowRight" | "ArrowUp" => ControlFlow::Break(self.nudge_volume(1)),
            "KeyM" => ControlFlow::Break(self.toggle_mute()),
            _ => ControlFlow::Continue(()),
        }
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

    /// Mutes the sound or not, at `volume`: the button and the popover
    /// show it, and the speaker hears it, unless nothing changed.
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
        self.damage_audio_button();
        self.damage_volume();
        Some(ShellAction::SetAudio { muted, volume })
    }

    /// Redraws the volume popover, open or fading out, its shadow and the
    /// room it rises through included, leaving its frosted glass as it was:
    /// with the whole taskbar when it reaches onto it.
    pub(super) fn damage_volume(&mut self) {
        if self.volume_popover.drawn().is_some()
            && let Some(layout) = self.volume_card()
        {
            self.damage_card(layout.card);
        }
    }

    /// Redraws the audio button, whose look follows the sound and the
    /// popover.
    fn damage_audio_button(&mut self) {
        if let Some(audio) = self.taskbar_layout().and_then(|layout| layout.audio) {
            self.damage.add(audio);
        }
    }
}

/// The audio button's width on the taskbar: a square of the bar's items.
pub(super) const AUDIO_WIDTH: i32 = BAR.item;
