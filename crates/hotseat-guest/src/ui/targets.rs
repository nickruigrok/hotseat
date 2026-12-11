//! A built-in app's click targets, as its last frame drew them: what the
//! pointer is over, what a press went down on, and what letting go there
//! runs. A press acts only when let go on the target it went down on.

use crate::damage::Rect;

/// The targets of the frame last drawn, and the pointer over them.
#[derive(Debug)]
pub struct Targets<A> {
    hits: Vec<(Rect, A)>,
    pressed: Option<A>,
    pointer: Option<(i32, i32)>,
}

impl<A> Default for Targets<A> {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            pressed: None,
            pointer: None,
        }
    }
}

impl<A: Copy + PartialEq> Targets<A> {
    /// The list a new frame records its targets into, emptied: give it
    /// back with [`Targets::end`].
    pub fn begin(&mut self) -> Vec<(Rect, A)> {
        let mut hits = std::mem::take(&mut self.hits);
        hits.clear();
        hits
    }

    /// Keeps the targets the frame recorded.
    pub fn end(&mut self, hits: Vec<(Rect, A)>) {
        self.hits = hits;
    }

    /// Where the pointer is, while it is over the window.
    #[must_use]
    pub const fn pointer(&self) -> Option<(i32, i32)> {
        self.pointer
    }

    /// The target the button went down on, while it is held.
    #[must_use]
    pub const fn pressed(&self) -> Option<A> {
        self.pressed
    }

    /// The target at `x`, `y`: the last drawn, which is on top.
    #[must_use]
    pub fn at(&self, x: i32, y: i32) -> Option<A> {
        self.hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|&(_, action)| action)
    }

    /// The target under the pointer.
    #[must_use]
    pub fn hovered(&self) -> Option<A> {
        self.pointer.and_then(|(x, y)| self.at(x, y))
    }

    /// The pointer moved to `x`, `y`; returns whether it is over another
    /// target now.
    pub fn motion(&mut self, x: i32, y: i32) -> bool {
        let before = self.hovered();
        self.pointer = Some((x, y));
        self.hovered() != before
    }

    /// The pointer left the window; a press held is let go of without
    /// acting. Returns whether anything showed it.
    pub fn leave(&mut self) -> bool {
        let lit = self.hovered().is_some() || self.pressed.is_some();
        self.pointer = None;
        self.pressed = None;
        lit
    }

    /// The button went down at `x`, `y`: the target there, now pressed.
    pub fn press(&mut self, x: i32, y: i32) -> Option<A> {
        self.pointer = Some((x, y));
        self.pressed = self.at(x, y);
        self.pressed
    }

    /// The button came up at `x`, `y`: the target pressed, when it is let
    /// go on it.
    pub fn release(&mut self, x: i32, y: i32) -> Option<A> {
        self.pointer = Some((x, y));
        self.pressed
            .take()
            .filter(|&pressed| self.at(x, y) == Some(pressed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_acts_only_when_let_go_on_its_own_target() {
        let mut targets = Targets::default();
        let mut hits = targets.begin();
        hits.push((Rect::new_clamped(0, 0, 50, 50), 'a'));
        hits.push((Rect::new_clamped(40, 0, 50, 50), 'b'));
        targets.end(hits);
        assert!(targets.motion(45, 10));
        assert_eq!(targets.hovered(), Some('b'), "the one drawn last is on top");
        assert!(!targets.motion(46, 10));
        assert_eq!(targets.press(10, 10), Some('a'));
        assert_eq!(targets.pressed(), Some('a'));
        assert_eq!(targets.release(60, 10), None, "let go elsewhere");
        assert_eq!(targets.pressed(), None);
        targets.press(10, 10);
        assert_eq!(targets.release(12, 12), Some('a'));
        targets.press(10, 10);
        assert!(targets.leave());
        assert_eq!(targets.release(10, 10), None, "left: let go of");
        assert_eq!(targets.press(200, 200), None);
        assert!(targets.begin().is_empty(), "a new frame starts empty");
    }
}
