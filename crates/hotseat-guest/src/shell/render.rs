//! The software compositor: draws the desktop, windows and chrome with
//! `tiny-skia` into one persistent RGBA frame, redrawing only damage.
//!
//! The taskbar and the focused window are frosted glass: the wallpaper
//! blurred once whenever it is drawn, then tinted once per glass, so a
//! redraw only copies from it. A window's titlebar and an app's
//! transparent sidebar show the same calm Mica, with no seam between
//! them; unfocused windows settle to the flat surface, so stacked windows
//! stand apart. The Start menu, the switcher and the other popovers blur
//! what is drawn behind them, windows and all, as they are drawn: they
//! are small, so it is cheap. Window and popup shadows are
//! blurred once per corner radius and scheme, and drawn as nine slices.
//! The desktop's icons, on the wallpaper under the windows, and its
//! context menus are drawn in [`desktop`]; the clock's Control Center in
//! [`control_center`], and a region screenshot's overlay in
//! [`screenshot`].
//!
//! A new wallpaper or scheme crossfades over the old one, and a new accent
//! eases in, while the compositor ticks the renderer; drawn without a
//! tick, as previews and tests are, everything shows settled.
//!
//! The frame is shared with the encoder without copying it: while the
//! encoder still reads one frame, or two (the one it encodes and the one
//! it keeps), the next is drawn into a spare of a ring of three, which
//! only needs what was drawn since it was last current copied over. Once
//! the desktop has been still for [`TRIM_AFTER`], the spares and the
//! scratch pixels are let go: the next frame copies the current one.
//!
//! A damaged rectangle wholly inside an opaque window's app draws neither
//! the wallpaper nor anything under that window.
//!
//! Layout and damage are in screen pixels; the frame is drawn at the
//! screen's scale, 1 or 2 buffer pixels to each, with the wallpaper, its
//! glass and the apps' pixels at that scale too, so a 2x screen is sharp.

mod control_center;
mod desktop;
mod screenshot;
mod volume;

use std::cell::OnceCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tiny_skia::{
    ColorU8, FilterQuality, Paint, Pattern, Pixmap, PixmapPaint, PremultipliedColorU8, SpreadMode,
    Transform,
};

use hotseat_proto::{ColorScheme, Wallpaper, WindowControlsPosition};

use super::text::TextRenderer;
use super::theme::{Palette, ShellStyle};
use super::wm::{
    BAR, GHOST_EXTENT, Hover, LauncherMenu, LauncherMenuLayout, MENU_HEADER_Y, PREVIEW_CLOSE,
    Placement, SHADOW_EXTENT, Switcher, TASK_ICON, TILE_HEADER, TILE_PADDING, TOAST_RISE, Task,
    TaskPreviewLayout, TitleButton, ToastKind, Window, WindowId, WindowManager, WindowMotion,
    rise_area, rise_offset,
};
use super::{to_f32, to_i32, to_u8};
use crate::damage::Rect;
use crate::ui::draw::{
    self, BADGE, BODY, CAPTION, CAPTION_STRONG, Label, LabelCache, WHITE, mix, pixmap_height,
    pixmap_width, with_alpha,
};
use crate::ui::icons::{self, AppIcon, Glyph};
use crate::ui::motion::{ColorFade, Tween, ease_in_out_quad};
use crate::ui::thumbnails::Thumbnails;
use crate::ui::tokens::{
    CARD_RADIUS, CONTROL_RADIUS, PILL_RADIUS, POPUP_RADIUS, TITLEBAR_HEIGHT, TITLEBAR_ICON,
    TITLEBAR_ICON_GAP, WINDOW_RADIUS,
};
use crate::ui::wallpaper;
use crate::ui::widgets::{MENU_SHADOW_EXTENT, TOAST_MAX_WIDTH, Ui, draw_marquee, toast_rect};

/// The Start menu's search placeholder and empty states.
const SEARCH_PLACEHOLDER: &str = "Search apps...";
const NO_MATCHES: &str = "No matching apps";
const NO_APPS: &str = "No apps installed";
/// The Start menu's section headers, in small capitals.
const APPS_HEADER: &str = "APPS";
const RESULTS_HEADER: &str = "RESULTS";
/// App icons' sides: in the Start menu's grid and results, and in the
/// switcher.
const GRID_ICON: i32 = 40;
const RESULT_ICON: i32 = 28;
const SWITCHER_ICON: i32 = 16;
/// Where a Start menu tile's icon starts from the tile's top, the gap
/// between the icon and its name, the name's lines, of which it takes up
/// to two, and the room it keeps from the tile's sides.
const TILE_ICON_TOP: i32 = 9;
const TILE_NAME_GAP: i32 = 6;
const TILE_LINE: i32 = 16;
const TILE_NAME_INSET: i32 = 6;
/// The accent's tint for what the accent marks softly: an open launcher,
/// the search box's focus ring.
const ACCENT_SOFT: u8 = 36;
/// The narrowest the search box shows its magnifier, text and caret.
const SEARCH_MIN_WIDTH: i32 = 64;
/// The box blur radius of the wide shadow and the tight one; each runs
/// three times, which is close to a Gaussian.
const WIDE_BLUR: usize = 12;
const TIGHT_BLUR: usize = 1;
/// The furthest a shadow falls below its frame.
const MAX_SHADOW_OFFSET: i32 = 10;
/// How far down a frame's specular rim fades.
const RIM_FADE: f32 = 48.0;
/// How much more colorful each glass makes what is behind it: the
/// taskbar's, a window's and a popup's.
const FROST_SATURATION: f32 = 1.42;
const MICA_SATURATION: f32 = 1.35;
const POPUP_SATURATION: f32 = 1.25;
/// The Quick Look panel's corner radius.
const PANEL_RADIUS: f32 = 12.0;
/// How strongly an app icon shows on a window without the focus and on a
/// minimized window's taskbar button, which step back.
const INACTIVE_ICON: f32 = 0.6;
/// A resting taskbar mark's ink, and every mark's thickness.
const RESTING_MARK_ALPHA: u8 = 140;
const MARK_HEIGHT: f32 = 3.0;
/// A taskbar button of several windows draws as a front tile and a
/// thinner card tucked behind it, all inside the button: how far the card
/// peeks past the tile's right edge, how far it is inset above and below,
/// and the tile's corner radius.
const STACK_PEEK: i32 = 3;
const STACK_INSET: i32 = 4;
const STACK_RADIUS: f32 = 6.0;
/// A toast's badge, its inset from the card's left, the gap before its
/// words, the room after them, and the badge's tint.
const TOAST_BADGE: i32 = 26;
const TOAST_INSET: i32 = 9;
const TOAST_GAP: i32 = 10;
const TOAST_PADDING: i32 = 18;
const TOAST_TINT: u8 = 40;
/// How many earlier frames are kept to draw into while the encoder holds
/// the current one and the one before.
const SPARE_FRAMES: usize = 2;
/// The most rectangles a spare frame is kept behind by; past this, they
/// merge into one.
const MAX_BEHIND: usize = 32;
/// How long after the last frame the spares and scratch pixels, which
/// only drawing needs, are let go.
pub const TRIM_AFTER: Duration = Duration::from_secs(2);
/// How long a new wallpaper or scheme crossfades, and a new accent eases.
const WALLPAPER_FADE: Duration = Duration::from_millis(300);
const ACCENT_FADE: Duration = Duration::from_millis(180);

/// Draws the shell into a persistent premultiplied RGBA frame.
#[derive(Debug)]
pub struct ShellRenderer {
    /// The buffer pixels drawn to each screen pixel.
    scale: i32,
    /// The scale `frame` was last drawn at.
    frame_scale: i32,
    frame: Arc<Pixmap>,
    /// Earlier frames, oldest first, drawn into next while the encoder
    /// still holds `frame`; each with what it lacks of `frame`, what was
    /// drawn since it was current.
    spares: Vec<(Arc<Pixmap>, Vec<Rect>)>,
    /// The pixels of the last damaged rectangle drawn, reused for the next.
    scratch: Vec<u8>,
    labels: LabelCache,
    /// The desktop's labels, wrapped and shadowed once.
    desktop_labels: desktop::DesktopLabels,
    /// The desktop's pictures' thumbnails.
    thumbnails: Thumbnails,
    /// The theme font `labels` was loaded for.
    font: Option<String>,
    /// Whether `labels` follows the theme's font; not when the caller chose
    /// it.
    themed: bool,
    /// The wallpaper drawn once for the screen, which damage copies from.
    wallpaper: Option<CachedWallpaper>,
    /// A new wallpaper drawn ahead by [`ShellRenderer::prepare`], before
    /// the tick that fades it in.
    prepared: Option<CachedWallpaper>,
    /// The wallpaper before it, of the same size, while the new one fades
    /// in over it from 0 to 1.
    prev_wallpaper: Option<(CachedWallpaper, Tween)>,
    /// The accent drawn, easing to each new one.
    accent: ColorFade,
    /// When the frame being drawn is, from the last tick.
    now: Instant,
    /// Whether a fade ran at the last tick.
    animating: bool,
    /// The shadows blurred once for the theme.
    shadows: Option<Shadows>,
    /// The open popups' frosted backdrops.
    glass: PopupGlass,
}

/// The frosted glass behind each open popup, blurred once when it opens
/// where it rests and kept while it stays open there, so a popup fading,
/// rising or redrawn on hover blurs nothing again: the blur is the frame's
/// costliest step. Kept per place, scale and tint, and let go once the
/// popup closes or moves, or the wallpaper or anything behind a card
/// changes.
#[derive(Debug, Default)]
struct PopupGlass {
    /// Each backdrop, in buffer pixels, with where it is on the screen and
    /// the tint it was made with.
    frosted: Vec<((Pixmap, Rect), ColorU8)>,
    /// The window manager's [`WindowManager::backdrop_revision`] they
    /// were blurred from.
    backdrop: u64,
}

impl PopupGlass {
    /// The frosted glass for a popup resting at `rect`, as
    /// [`Canvas::vibrancy`] makes it from what `canvas` has drawn, reused
    /// while the popup stays there.
    fn get(&mut self, canvas: &Canvas<'_>, rect: Rect) -> Option<&(Pixmap, Rect)> {
        let tint = canvas.palette.popup_glass;
        let kept = self
            .frosted
            .iter()
            .position(|((_, at), kept_tint)| *at == rect && *kept_tint == tint);
        let index = if let Some(index) = kept {
            index
        } else {
            // A canvas over part of `rect` makes part of a backdrop, which
            // no later lookup matches: it is let go after this frame.
            let made = canvas.vibrancy(rect)?;
            self.frosted.push((made, tint));
            self.frosted.len() - 1
        };
        self.frosted.get(index).map(|(frosted, _)| frosted)
    }

    /// Lets go of every backdrop but those of popups resting at `open`.
    fn keep(&mut self, open: &[Rect]) {
        self.frosted.retain(|((_, at), _)| open.contains(at));
    }
}

/// What a wallpaper is drawn for: the frame's size, the scheme, the
/// wallpaper, the taskbar's and windows' glass tints, and the scale.
type WallpaperKey = (u32, u32, ColorScheme, Wallpaper, ColorU8, ColorU8, i32);

/// A wallpaper drawn for one screen size and style, and the glass made
/// from it with the palette's tints.
#[derive(Debug)]
struct CachedWallpaper {
    key: WallpaperKey,
    /// `None` only when the screen is too large to allocate twice.
    pixmap: Option<Pixmap>,
    /// The wallpaper blurred and tinted, which the taskbar and the
    /// desktop's selected icons show. Kept as small as the blur left it,
    /// a fraction of the screen's size, and stretched as it is drawn.
    frosted: Option<Pixmap>,
    /// The wallpaper blurred and tinted for the focused window, under its
    /// titlebar and whatever of its app is transparent, kept small as
    /// `frosted` is. Made with the rest, so a crossfade's frames do no
    /// blurring.
    mica: Option<Pixmap>,
}

impl CachedWallpaper {
    /// This wallpaper with `over` drawn on it at `opacity`, as a crossfade
    /// shows them; its windows' glass is frosted again from the blend.
    fn blend(self, over: &Self, opacity: f32) -> Self {
        let paint = PixmapPaint {
            opacity,
            ..PixmapPaint::default()
        };
        let mix = |under: Option<Pixmap>, over: Option<&Pixmap>| {
            let mut under = under?;
            if let Some(over) = over {
                under.draw_pixmap(0, 0, over.as_ref(), &paint, Transform::identity(), None);
            }
            Some(under)
        };
        Self {
            key: over.key.clone(),
            pixmap: mix(self.pixmap, over.pixmap.as_ref()),
            frosted: mix(self.frosted, over.frosted.as_ref()),
            mica: mix(self.mica, over.mica.as_ref()),
        }
    }

    fn frosted(&self) -> Option<&Pixmap> {
        self.frosted.as_ref()
    }

    fn mica(&self) -> Option<&Pixmap> {
        self.mica.as_ref()
    }
}

/// A blurred shadow of a square frame, drawn stretched as nine slices.
#[derive(Debug)]
struct Shadow {
    pixmap: Pixmap,
    /// Half the frame's side in the pixmap: the corners' slices reach
    /// this far into the frame.
    core: i32,
}

/// The shadows for one corner radius and scheme, each blurred the first
/// time a floating window or popup needs it.
#[derive(Debug)]
struct Shadows {
    key: (u8, ColorScheme),
    focused: OnceCell<Option<Shadow>>,
    unfocused: OnceCell<Option<Shadow>>,
    popup: OnceCell<Option<Shadow>>,
}

impl Shadows {
    fn new(key: (u8, ColorScheme)) -> Self {
        Self {
            key,
            focused: OnceCell::new(),
            unfocused: OnceCell::new(),
            popup: OnceCell::new(),
        }
    }

    fn focused_layers(&self) -> [(i32, usize, f32); 2] {
        let (wide, tight) = if self.key.1 == ColorScheme::Dark {
            (0.5, 0.35)
        } else {
            (0.2, 0.1)
        };
        [(10, WIDE_BLUR, wide), (1, TIGHT_BLUR, tight)]
    }

    fn focused(&self) -> Option<&Shadow> {
        self.focused
            .get_or_init(|| bake_shadow(self.key.0, &self.focused_layers()))
            .as_ref()
    }

    fn unfocused(&self) -> Option<&Shadow> {
        self.unfocused
            .get_or_init(|| {
                let rest = if self.key.1 == ColorScheme::Dark {
                    0.3
                } else {
                    0.11
                };
                bake_shadow(self.key.0, &[(5, WIDE_BLUR, rest)])
            })
            .as_ref()
    }

    fn popup(&self) -> Option<&Shadow> {
        self.popup
            .get_or_init(|| {
                bake_shadow(
                    u8::try_from(POPUP_RADIUS).unwrap_or(u8::MAX),
                    &self.focused_layers(),
                )
            })
            .as_ref()
    }
}

impl ShellRenderer {
    /// A renderer for `wm`'s screen with the theme's font, or `None` when
    /// the screen is too large to allocate.
    #[must_use]
    pub fn new(wm: &WindowManager) -> Option<Self> {
        let font = wm.style().font.clone();
        let text = TextRenderer::new(font.as_deref());
        Self::build(wm, text, true)
    }

    /// A renderer drawing labels with `text`, whatever the theme's font.
    #[must_use]
    pub fn with_text(wm: &WindowManager, text: TextRenderer) -> Option<Self> {
        Self::build(wm, text, false)
    }

    fn build(wm: &WindowManager, text: TextRenderer, themed: bool) -> Option<Self> {
        let (width, height) = wm.size();
        Some(Self {
            scale: 1,
            frame_scale: 1,
            frame: Arc::new(Pixmap::new(
                u32::try_from(width).ok()?,
                u32::try_from(height).ok()?,
            )?),
            spares: Vec::new(),
            scratch: Vec::new(),
            labels: LabelCache::new(text),
            desktop_labels: desktop::DesktopLabels::default(),
            thumbnails: Thumbnails::default(),
            font: wm.style().font.clone(),
            themed,
            wallpaper: None,
            prepared: None,
            prev_wallpaper: None,
            accent: ColorFade::settled(wm.style().palette.accent),
            now: Instant::now(),
            animating: false,
            shadows: None,
            glass: PopupGlass::default(),
        })
    }

    /// Draws the frame `scale` buffer pixels to each screen pixel from the
    /// next render on, which then redraws all of it.
    pub fn set_scale(&mut self, scale: i32) {
        let scale = scale.max(1);
        if scale != self.scale {
            self.scale = scale;
            self.labels.set_scale(scale);
            self.desktop_labels.clear();
            self.spares.clear();
            self.prev_wallpaper = None;
            self.glass = PopupGlass::default();
        }
    }

    /// The frame's size for `wm`'s screen at the scale.
    fn frame_size(&self, wm: &WindowManager) -> (u32, u32) {
        let (width, height) = wm.size();
        let side = |value: i32| u32::try_from(value.saturating_mul(self.scale)).unwrap_or(0);
        (side(width), side(height))
    }

    /// Draws a wallpaper `wm`'s theme or screen changed to, and all its
    /// glass, ahead of the tick that fades it in: drawing and blurring it
    /// takes longer than its fade, which would otherwise end before its
    /// first frame shows.
    pub fn prepare(&mut self, wm: &WindowManager) {
        let (width, height) = self.frame_size(wm);
        let key = wallpaper_key(width, height, wm.style(), self.scale);
        let ready = [&self.wallpaper, &self.prepared]
            .into_iter()
            .flatten()
            .any(|cached| cached.key == key);
        if !ready {
            self.prepared = Some(bake_wallpaper(key));
        }
    }

    /// Moves the fades on to `now`, before a frame is drawn: a wallpaper or
    /// scheme that changed on a screen of the same size sets off a
    /// crossfade from the old one, and a new accent eases in. While either
    /// runs, and for the frame it ends on, returns the screen to redraw;
    /// the old wallpaper is let go the moment its crossfade ends.
    pub fn tick(&mut self, wm: &WindowManager, now: Instant) -> Option<Rect> {
        self.now = now;
        let (frame_width, frame_height) = self.frame_size(wm);
        let key = wallpaper_key(frame_width, frame_height, wm.style(), self.scale);
        let same_size = |cached: &CachedWallpaper| {
            cached.key.0 == key.0 && cached.key.1 == key.1 && cached.key.6 == key.6
        };
        if wm.style().reduced_motion {
            let mut changed = self.prev_wallpaper.take().is_some();
            if self
                .wallpaper
                .as_ref()
                .is_some_and(|cached| same_size(cached) && cached.key != key)
            {
                self.wallpaper = None;
                changed = true;
            }
            if self.accent.value(now) != wm.style().palette.accent || self.accent.is_active(now) {
                self.accent = ColorFade::settled(wm.style().palette.accent);
                changed = true;
            }
            let redraw = changed || self.animating;
            self.animating = false;
            if redraw {
                self.glass = PopupGlass::default();
            }
            let (width, height) = wm.size();
            return redraw.then(|| Rect::new_clamped(0, 0, width, height));
        }
        self.prev_wallpaper = self
            .prev_wallpaper
            .take()
            .filter(|(cached, fade)| same_size(cached) && fade.is_active(now));
        if self
            .wallpaper
            .as_ref()
            .is_some_and(|cached| same_size(cached) && cached.key != key)
        {
            let mut fade = Tween::settled(0.0);
            fade.animate_to(1.0, now, WALLPAPER_FADE);
            let shown = self
                .wallpaper
                .take()
                .map(|cached| match self.prev_wallpaper.take() {
                    // Changed again mid-fade: the new one fades in over what
                    // shows now, not over the one that was fading in.
                    Some((prev, prev_fade)) => prev.blend(&cached, fade_opacity(&prev_fade, now)),
                    None => cached,
                });
            self.prev_wallpaper = shown.map(|cached| (cached, fade));
        }
        self.accent
            .retarget(wm.style().palette.accent, now, ACCENT_FADE);
        let active = self.prev_wallpaper.is_some() || self.accent.is_active(now);
        let redraw = active || self.animating;
        self.animating = active;
        if redraw {
            // Behind the popups, every pixel changes: their glass with it.
            self.glass = PopupGlass::default();
        }
        let (width, height) = wm.size();
        redraw.then(|| Rect::new_clamped(0, 0, width, height))
    }

    /// Ends the fades where they are heading, as a screenshot shows the
    /// desktop: settled. The next tick redraws all of it.
    pub fn finish_animations(&mut self) {
        self.prev_wallpaper = None;
        self.accent.finish();
    }

    /// Whether a fade runs, so the compositor keeps drawing frames.
    #[must_use]
    pub const fn has_active_animations(&self) -> bool {
        self.animating
    }

    /// Confines the desktop's thumbnail worker below `home` without following
    /// links and restricted to files owned by `owner_uid`.
    pub fn confine_thumbnails(&mut self, home: std::path::PathBuf, owner_uid: Option<u32>) {
        self.thumbnails = Thumbnails::confined(home, owner_uid);
    }

    /// What the worker making the desktop's thumbnails wakes the
    /// compositor through, once it started.
    #[must_use]
    pub fn thumbnails_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.thumbnails.wake_fd()
    }

    /// Keeps the desktop's thumbnails made since; returns whether any
    /// was, so the desktop's icons are drawn again.
    pub fn take_thumbnails(&self) -> bool {
        self.thumbnails.take_ready()
    }

    /// When [`ShellRenderer::trim`] lets go of what only drawing needs,
    /// while it holds any and no fade runs.
    #[must_use]
    pub fn trim_deadline(&self) -> Option<Instant> {
        let holds = !self.spares.is_empty() || self.scratch.capacity() > 0;
        (holds && !self.animating).then(|| self.now + TRIM_AFTER)
    }

    /// Lets go of the spare frames and the scratch pixels once nothing was
    /// drawn for [`TRIM_AFTER`]. Nothing shown changes: the next frame
    /// drawn while the encoder holds this one copies it.
    pub fn trim(&mut self, now: Instant) {
        if self.trim_deadline().is_some_and(|due| due <= now) {
            self.spares = Vec::new();
            self.scratch = Vec::new();
        }
    }

    /// The current frame, in buffer pixels at the scale.
    #[must_use]
    pub fn frame(&self) -> &Pixmap {
        &self.frame
    }

    /// The current frame, shared: the encoder reads it while the next one
    /// is drawn.
    #[must_use]
    pub fn shared_frame(&self) -> Arc<Pixmap> {
        Arc::clone(&self.frame)
    }

    /// Redraws `damage` from `wm`'s state, and returns what it redrew: the
    /// damage on the screen and the popups it drew again whole, in screen
    /// pixels. After a screen resize or a new scale, it redraws everything.
    pub fn render(&mut self, wm: &WindowManager, damage: &[Rect]) -> Vec<Rect> {
        let (width, height) = wm.size();
        let screen = Rect::new_clamped(0, 0, width, height);
        let size = self.frame_size(wm);
        let resized =
            (self.frame.width(), self.frame.height()) != size || self.frame_scale != self.scale;
        if resized {
            let Some(frame) = Pixmap::new(size.0, size.1) else {
                return Vec::new();
            };
            self.frame = Arc::new(frame);
            self.frame_scale = self.scale;
            self.spares.clear();
        }
        if self.themed && self.font != wm.style().font {
            self.font.clone_from(&wm.style().font);
            self.labels
                .set_renderer(TextRenderer::new(self.font.as_deref()));
            self.desktop_labels.clear();
        }
        self.own_frame();
        // The key drawn last, read before the wallpaper is taken for this
        // frame.
        let drawn = self.wallpaper.as_ref().map(|cached| cached.key.clone());
        let wallpaper = self.wallpaper(wm.style());
        if resized
            || drawn.as_ref() != Some(&wallpaper.key)
            || self.glass.backdrop != wm.backdrop_revision()
        {
            self.glass = PopupGlass {
                backdrop: wm.backdrop_revision(),
                ..PopupGlass::default()
            };
        }
        let shadows = self.shadows(wm.style());
        let palette = wm.style().palette;
        let palette = palette.with_accent(self.accent.toward(palette.accent, self.now));
        // The new wallpaper over the old one while it fades in.
        let backdrop: Vec<(&CachedWallpaper, f32)> = match &self.prev_wallpaper {
            Some((prev, fade)) if !resized => {
                vec![(prev, 1.0), (&wallpaper, fade_opacity(fade, self.now))]
            }
            _ => vec![(&wallpaper, 1.0)],
        };
        let full = [screen];
        let rects = if resized { &full[..] } else { damage };
        let mut rects: Vec<Rect> = rects
            .iter()
            .filter_map(|rect| rect.intersect(screen))
            .collect();
        let popups = popups_damaged_in_part(wm, &rects, screen);
        rects.extend(popups);
        self.thumbnails.begin_pass();
        for &rect in &rects {
            let pixels = std::mem::take(&mut self.scratch);
            let Some(mut canvas) = Canvas::reusing(pixels, rect, self.scale, &backdrop, palette)
            else {
                continue;
            };
            draw_scene(
                &mut canvas,
                wm,
                &shadows,
                &mut self.glass,
                &mut self.labels,
                (&mut self.desktop_labels, &self.thumbnails),
            );
            canvas.copy_into(Arc::make_mut(&mut self.frame));
            self.scratch = canvas.pixmap.take();
        }
        // On partial damage rects (e.g. hovering an uncached overflow icon),
        // count already-cached desktop icons outside `rects` before deciding
        // whether misses may be enqueued, preventing eviction thrash.
        if self.thumbnails.has_wanted()
            && let Ok(side) = u32::try_from(crate::shell::wm::DESKTOP_ICON * self.scale)
        {
            for index in 0..wm.desktop_items().len() {
                if let Some((path, stamp)) = wm.desktop_file(index) {
                    self.thumbnails.touch(&path, stamp, side);
                }
            }
        }
        self.thumbnails.end_pass();
        for (_, behind) in &mut self.spares {
            behind.extend_from_slice(&rects);
            if behind.len() > MAX_BEHIND {
                let merged = behind.iter().copied().reduce(Rect::union);
                *behind = merged.into_iter().collect();
            }
        }
        self.wallpaper = Some(wallpaper);
        self.shadows = Some(shadows);
        let open: Vec<Rect> = wm
            .drawn_launcher_menu()
            .map(|(_, layout)| layout.card)
            .into_iter()
            .chain(wm.switcher_layout().map(|(card, _)| card))
            .chain(wm.drawn_control_center().map(|(_, layout, _)| layout.card))
            .chain(wm.drawn_task_preview().map(|(_, layout, _)| layout.card))
            .collect();
        self.glass.keep(&open);
        rects
    }

    /// Makes the frame writable without copying all of it. While the
    /// encoder still holds it, drawing moves to a spare frame the encoder
    /// let go, brought up to date by copying what was drawn since it was
    /// current; only when it holds every spare too is the whole frame
    /// copied, and the oldest spare left to it.
    fn own_frame(&mut self) {
        if Arc::get_mut(&mut self.frame).is_some() {
            return;
        }
        let size = (self.frame.width(), self.frame.height());
        let free = self.spares.iter_mut().position(|(spare, _)| {
            Arc::get_mut(spare).is_some_and(|pixels| (pixels.width(), pixels.height()) == size)
        });
        let next = if let Some(index) = free {
            let (mut spare, behind) = self.spares.remove(index);
            if let Some(pixels) = Arc::get_mut(&mut spare) {
                for &rect in &behind {
                    draw::copy_rect(&self.frame, pixels, rect.scale(self.scale));
                }
            }
            spare
        } else {
            if self.spares.len() >= SPARE_FRAMES {
                self.spares.remove(0);
            }
            Arc::new(Pixmap::clone(&self.frame))
        };
        let current = std::mem::replace(&mut self.frame, next);
        self.spares.push((current, Vec::new()));
    }

    /// The wallpaper for the frame's size and `style`, drawn and frosted
    /// again only when either changed, unless already prepared.
    fn wallpaper(&mut self, style: &ShellStyle) -> CachedWallpaper {
        let key = wallpaper_key(self.frame.width(), self.frame.height(), style, self.scale);
        let prepared = self.prepared.take().filter(|cached| cached.key == key);
        match self.wallpaper.take() {
            Some(cached) if cached.key == key => cached,
            _ => prepared.unwrap_or_else(|| bake_wallpaper(key)),
        }
    }

    /// The shadows for `style`'s corner radius and scheme, blurred lazily
    /// on first use and reset only when either changed.
    fn shadows(&mut self, style: &ShellStyle) -> Shadows {
        let key = (style.radius, style.scheme);
        match self.shadows.take() {
            Some(cached) if cached.key == key => cached,
            _ => Shadows::new(key),
        }
    }
}

/// The wallpaper drawn for `key`, blurred once and frosted for the
/// taskbar and the focused window.
fn bake_wallpaper(key: WallpaperKey) -> CachedWallpaper {
    let pixmap = wallpaper::render(&key.3, key.0, key.1, key.2);
    // One blur, tinted for each glass.
    let small = pixmap.as_ref().and_then(|pixmap| blur(pixmap, key.6));
    let glass = |saturation, tint| small.as_ref().map(|small| frost(small, saturation, tint));
    let frosted = glass(FROST_SATURATION, key.4);
    let mica = glass(MICA_SATURATION, key.5);
    CachedWallpaper {
        key,
        pixmap,
        frosted,
        mica,
    }
}

/// How far a crossfade has come at `now`: eased in and out, so its first
/// frames show as much of it as its last.
fn fade_opacity(fade: &Tween, now: Instant) -> f32 {
    fade.value_eased(now, ease_in_out_quad)
}

fn wallpaper_key(width: u32, height: u32, style: &ShellStyle, scale: i32) -> WallpaperKey {
    (
        width,
        height,
        style.scheme,
        style.wallpaper.clone(),
        style.palette.glass,
        style.palette.mica,
        scale,
    )
}

/// Where the open popups and the toast draw, their shadows and the
/// popovers' rise included: each blurs what is under it.
fn popup_areas(wm: &WindowManager) -> impl Iterator<Item = Rect> {
    let from_above = wm.popovers_from_above();
    let menu = wm
        .drawn_launcher_menu()
        .map(|(_, layout)| menu_area(wm, layout.card));
    let switcher = wm
        .switcher_layout()
        .map(|(card, _)| card.outset(SHADOW_EXTENT));
    let control_center = wm
        .drawn_control_center()
        .map(|(_, layout, _)| layout.area(from_above));
    let preview = wm
        .drawn_task_preview()
        .map(|(_, layout, _)| layout.area(from_above));
    menu.into_iter()
        .chain(switcher)
        .chain(control_center)
        .chain(preview)
        .chain(wm.toast_area())
        .chain(desktop::context_menu_area(wm))
}

/// `image`, drawn `scale` buffer pixels to each screen pixel, halved until
/// it is an eighth of the screen's size: smoothly stretched back to its
/// size, it is a wide, soft blur, as wide at every scale.
fn blur(image: &Pixmap, scale: i32) -> Option<Pixmap> {
    let half = |image: &Pixmap| {
        draw::resample(
            image,
            image.width() / 2,
            image.height() / 2,
            FilterQuality::Bilinear,
        )
    };
    let mut small = half(&half(&half(image)?)?)?;
    let mut scale = scale;
    while scale > 1 {
        small = half(&small)?;
        scale /= 2;
    }
    Some(small)
}

/// Frosted glass from `small`, an image [`blur`]red: its colors lifted by
/// `saturation` so the hues behind bloom through, and tinted with `tint`.
/// Both are linear, as stretching is, so it stays small and
/// [`Canvas::glass`] stretches it as it draws. Not dithered: noise would
/// cost every frame and every lossless tile of it far more than the faint
/// banding it hides.
fn frost(small: &Pixmap, saturation: f32, tint: ColorU8) -> Pixmap {
    let mut frosted = small.clone();
    for pixel in frosted.pixels_mut() {
        *pixel = saturate(*pixel, saturation);
    }
    let all = Rect::new_clamped(0, 0, pixmap_width(&frosted), pixmap_height(&frosted));
    draw::fill_rect(&mut frosted, all, tint, Transform::identity());
    frosted
}

/// `pixel` with its colors pushed `amount` times as far from its luma
/// (Rec. 601), kept within its alpha.
fn saturate(pixel: PremultipliedColorU8, amount: f32) -> PremultipliedColorU8 {
    let channels = [pixel.red(), pixel.green(), pixel.blue()].map(f32::from);
    let luma = 0.299 * channels[0] + 0.587 * channels[1] + 0.114 * channels[2];
    let alpha = pixel.alpha();
    let [red, green, blue] =
        channels.map(|channel| to_u8(luma + (channel - luma) * amount).min(alpha));
    PremultipliedColorU8::from_rgba(red, green, blue, alpha).unwrap_or(pixel)
}

/// The shadow of a square frame with corner `radius`, from `layers` of
/// `(offset down, blur radius, opacity)`, cut off at [`SHADOW_EXTENT`].
/// The frame is large enough that its middle row and column are never
/// reached by a corner's blur, so they stretch to any frame size.
fn bake_shadow(radius: u8, layers: &[(i32, usize, f32)]) -> Option<Shadow> {
    let core = i32::from(radius) + SHADOW_EXTENT + MAX_SHADOW_OFFSET;
    let frame = 2 * core + 1;
    let side = frame + 2 * SHADOW_EXTENT;
    let pixels = usize::try_from(side).ok()?;
    let mut total = vec![0.0_f32; pixels * pixels];
    for &(offset, blur, opacity) in layers {
        let mut mask = Pixmap::new(u32::try_from(side).ok()?, u32::try_from(side).ok()?)?;
        let shape = Rect::new_clamped(SHADOW_EXTENT, SHADOW_EXTENT + offset, frame, frame);
        let corner = f32::from(radius);
        draw::fill_rounded(
            &mut mask,
            shape,
            [corner; 4],
            draw::rgb(0, 0, 0),
            Transform::identity(),
        );
        let mut layer: Vec<f32> = mask
            .pixels()
            .iter()
            .map(|pixel| f32::from(pixel.alpha()) / 255.0)
            .collect();
        for _ in 0..3 {
            box_blur(&mut layer, pixels, blur);
        }
        for (total, value) in total.iter_mut().zip(layer) {
            *total += value * opacity * (1.0 - *total);
        }
    }
    let mut pixmap = Pixmap::new(u32::try_from(side).ok()?, u32::try_from(side).ok()?)?;
    for (pixel, alpha) in pixmap.pixels_mut().iter_mut().zip(total) {
        *pixel = PremultipliedColorU8::from_rgba(0, 0, 0, to_u8(alpha * 255.0))?;
    }
    Some(Shadow { pixmap, core })
}

/// One box blur pass over a `side` by `side` square of values, `radius`
/// pixels each way, rows then columns; outside the square is empty.
fn box_blur(values: &mut [f32], side: usize, radius: usize) {
    let window = f32::from(u16::try_from(2 * radius + 1).unwrap_or(u16::MAX));
    let mut line = vec![0.0_f32; side];
    for columns in [false, true] {
        for outer in 0..side {
            let at = |inner: usize| {
                if columns {
                    inner * side + outer
                } else {
                    outer * side + inner
                }
            };
            for (inner, slot) in line.iter_mut().enumerate() {
                *slot = values.get(at(inner)).copied().unwrap_or(0.0);
            }
            let mut sum: f32 = line.iter().take(radius + 1).sum();
            for inner in 0..side {
                if let Some(value) = values.get_mut(at(inner)) {
                    *value = sum / window;
                }
                sum += line.get(inner + radius + 1).copied().unwrap_or(0.0);
                sum -= inner
                    .checked_sub(radius)
                    .and_then(|gone| line.get(gone))
                    .copied()
                    .unwrap_or(0.0);
            }
        }
    }
}

/// A damaged rectangle being drawn: a pixmap of its size at the scale,
/// with drawing in screen coordinates scaled and shifted onto it.
struct Canvas<'a> {
    pixmap: Pixmap,
    /// Where it is on the screen, in screen pixels.
    area: Rect,
    /// The buffer pixels to each screen pixel.
    scale: i32,
    /// Screen coordinates to the pixmap's.
    transform: Transform,
    /// The wallpapers, bottom first, each at its opacity: the new one over
    /// the old one while it fades in. Glass shows their frosted glass.
    backdrop: &'a [(&'a CachedWallpaper, f32)],
    /// The colors drawn with: the theme's, with the accent as it eases.
    palette: Palette,
}

impl<'a> Canvas<'a> {
    fn new(
        area: Rect,
        scale: i32,
        backdrop: &'a [(&'a CachedWallpaper, f32)],
        palette: Palette,
    ) -> Option<Self> {
        Self::reusing(Vec::new(), area, scale, backdrop, palette)
    }

    /// [`Self::new`], drawing into `pixels`, cleared, in place of new ones.
    fn reusing(
        mut pixels: Vec<u8>,
        area: Rect,
        scale: i32,
        backdrop: &'a [(&'a CachedWallpaper, f32)],
        palette: Palette,
    ) -> Option<Self> {
        let scale = scale.max(1);
        let size = tiny_skia::IntSize::from_wh(
            u32::try_from(area.width().checked_mul(scale)?).ok()?,
            u32::try_from(area.height().checked_mul(scale)?).ok()?,
        )?;
        let bytes = usize::try_from(size.width()).ok()? * usize::try_from(size.height()).ok()? * 4;
        pixels.clear();
        pixels.resize(bytes, 0);
        let ratio = to_f32(scale);
        Some(Self {
            pixmap: Pixmap::from_vec(pixels, size)?,
            area,
            scale,
            transform: Transform::from_scale(ratio, ratio)
                .pre_translate(-to_f32(area.x()), -to_f32(area.y())),
            backdrop,
            palette,
        })
    }

    /// One buffer pixel, in screen pixels: what undoes the scale when an
    /// image drawn at it is placed on the screen.
    fn pixel(&self) -> f32 {
        1.0 / to_f32(self.scale)
    }

    fn visible(&self, rect: Rect) -> bool {
        rect.intersect(self.area).is_some()
    }

    /// Whether this canvas lies wholly inside `rect`.
    fn within(&self, rect: Rect) -> bool {
        self.area.intersect(rect) == Some(self.area)
    }

    fn fill_rect(&mut self, rect: Rect, color: ColorU8) {
        self.fill_round(rect, [0.0; 4], color);
    }

    fn fill_round(&mut self, rect: Rect, radii: [f32; 4], color: ColorU8) {
        if self.visible(rect) {
            draw::fill_rounded(&mut self.pixmap, rect, radii, color, self.transform);
        }
    }

    /// A `width` pixel line just inside `rect`.
    fn outline(&mut self, rect: Rect, radii: [f32; 4], width: f32, color: ColorU8) {
        if self.visible(rect.outset(1)) {
            draw::stroke_rounded(&mut self.pixmap, rect, radii, width, color, self.transform);
        }
    }

    fn circle(&mut self, center: (f32, f32), radius: f32, color: ColorU8) {
        draw::fill_circle(&mut self.pixmap, center, radius, color, self.transform);
    }

    fn line(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: ColorU8) {
        draw::line(&mut self.pixmap, [from, to], width, color, self.transform);
    }

    /// Draws `image`, in buffer pixels at the scale, with its top-left
    /// corner at buffer pixel `x`, `y` of the frame.
    fn image_at(&mut self, image: &Pixmap, (x, y): (i32, i32)) {
        draw::blit(
            &mut self.pixmap,
            image,
            x - self.area.x() * self.scale,
            y - self.area.y() * self.scale,
        );
    }

    /// Draws `icon` filling the square `rect`.
    fn icon(&mut self, icon: &AppIcon, rect: Rect, dark: bool, labels: &mut LabelCache) {
        if self.visible(rect) {
            icon.draw(&mut self.pixmap, labels, rect, dark, self.transform);
        }
    }

    /// Draws `icon` filling the square `rect` at `opacity`.
    fn icon_faded(
        &mut self,
        icon: &AppIcon,
        rect: Rect,
        dark: bool,
        labels: &mut LabelCache,
        opacity: f32,
    ) {
        if self.visible(rect) {
            icon.draw_faded(
                &mut self.pixmap,
                labels,
                rect,
                (dark, opacity),
                self.transform,
            );
        }
    }

    /// Draws `kind` centered at `center` on the screen.
    fn glyph(&mut self, kind: Glyph, center: (i32, i32), color: ColorU8) {
        let at = (center.0 - self.area.x(), center.1 - self.area.y());
        icons::glyph(&mut self.pixmap, kind, at, color, self.scale);
    }

    /// Where `label` from `x` with its capital letters centered on
    /// `center_y` has its top-left corner, in buffer pixels of the frame.
    fn label_origin(&self, label: &Label, x: i32, center_y: i32) -> (i32, i32) {
        (
            x * self.scale,
            center_y * self.scale - pixmap_height(label.pixmap()) / 2,
        )
    }

    /// Where the middle of `label`'s ink is, drawn from `x` with its
    /// capital letters centered on `center_y`, in screen points.
    fn label_ink_center(&self, label: &Label, x: i32, center_y: i32) -> Option<(f32, f32)> {
        let (left, top) = self.label_origin(label, x, center_y);
        let (ink_x, ink_y) = label.ink_center()?;
        let scale = to_f32(self.scale);
        Some((
            (to_f32(left) + ink_x) / scale,
            (to_f32(top) + ink_y) / scale,
        ))
    }

    /// Draws a label with its capital letters centered on `center_y`.
    fn label_centered(&mut self, label: &Label, x: i32, center_y: i32) {
        let origin = self.label_origin(label, x, center_y);
        self.image_at(label.pixmap(), origin);
    }

    /// The wallpaper's glass that `glass` picks, filling `rect` with corner
    /// `radii`; `fallback` when there is no wallpaper to frost.
    fn glass(
        &mut self,
        rect: Rect,
        radii: [f32; 4],
        fallback: ColorU8,
        glass: fn(&CachedWallpaper) -> Option<&Pixmap>,
    ) {
        if !self.visible(rect) {
            return;
        }
        let backdrop = self.backdrop;
        let mut layers = backdrop
            .iter()
            .filter_map(|(wallpaper, opacity)| Some((glass(wallpaper)?, &wallpaper.key, *opacity)))
            .peekable();
        if layers.peek().is_none() {
            return self.fill_round(rect, radii, fallback);
        }
        let Some(path) = draw::rounded_rect_path(rect, radii, 0.0) else {
            return;
        };
        // The glass is small: smoothly stretched over the frame's buffer
        // pixels, as it is drawn on them.
        let pixel = self.pixel();
        for (frosted, key, opacity) in layers {
            let stretch = Transform::from_scale(
                image_side(key.0) / image_side(frosted.width()),
                image_side(key.1) / image_side(frosted.height()),
            )
            .post_scale(pixel, pixel);
            let paint = Paint {
                shader: Pattern::new(
                    frosted.as_ref(),
                    SpreadMode::Pad,
                    FilterQuality::Bilinear,
                    opacity,
                    stretch,
                ),
                ..Paint::default()
            };
            self.pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                self.transform,
                None,
            );
        }
    }

    /// What is drawn so far under `rect`, made popup glass: blurred, its
    /// colors lifted by [`POPUP_SATURATION`] and tinted with the palette's
    /// popup glass, in buffer pixels; with where on the screen it is, or
    /// `None` when none of `rect` is on this canvas.
    fn vibrancy(&self, rect: Rect) -> Option<(Pixmap, Rect)> {
        let source = rect.intersect(self.area)?;
        let pixels = source.scale(self.scale);
        let (width, height) = (
            u32::try_from(pixels.width()).ok()?,
            u32::try_from(pixels.height()).ok()?,
        );
        let mut behind = Pixmap::new(width, height)?;
        let (x, y) = (
            (self.area.x() - source.x()) * self.scale,
            (self.area.y() - source.y()) * self.scale,
        );
        draw::copy(&mut behind, &self.pixmap, x, y);
        let small = frost(
            &blur(&behind, self.scale)?,
            POPUP_SATURATION,
            self.palette.popup_glass,
        );
        let glass = draw::resample(&small, width, height, FilterQuality::Bicubic)?;
        Some((glass, source))
    }

    /// The wallpapers under everything, the new one blended over the old
    /// one while it fades in.
    fn wallpaper(&mut self) {
        let (x, y) = (-self.area.x() * self.scale, -self.area.y() * self.scale);
        for (wallpaper, opacity) in self.backdrop {
            let Some(wallpaper) = &wallpaper.pixmap else {
                continue;
            };
            if *opacity >= 1.0 {
                draw::copy(&mut self.pixmap, wallpaper, x, y);
            } else {
                let paint = PixmapPaint {
                    opacity: *opacity,
                    ..PixmapPaint::default()
                };
                self.pixmap.draw_pixmap(
                    x,
                    y,
                    wallpaper.as_ref(),
                    &paint,
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    /// `shadow` around `frame`, its middle slices stretched to fit. The
    /// shadow is baked in screen pixels: at 2x it is smoothly stretched,
    /// soft as it is.
    fn shadow(&mut self, shadow: Option<&Shadow>, frame: Rect) {
        let Some(shadow) = shadow.filter(|_| self.visible(frame.outset(SHADOW_EXTENT))) else {
            return;
        };
        let (pad, core) = (SHADOW_EXTENT, shadow.core);
        let side = pixmap_width(&shadow.pixmap);
        let quality = if self.scale == 1 {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        };
        // Per axis, each slice as (source start, source length, target
        // start, target length); a frame smaller than the baked one shows
        // its corners cut at its middle.
        let slices = |start: i32, length: i32| {
            let near = (pad + core).min(pad + length / 2);
            let far = (pad + core).min(pad + length - length / 2);
            let total = length + 2 * pad;
            [
                (0, near, start - pad, near),
                (pad + core, 1, start - pad + near, total - near - far),
                (side - far, far, start - pad + total - far, far),
            ]
        };
        for (source_x, source_width, x, width) in slices(frame.x(), frame.width()) {
            for (source_y, source_height, y, height) in slices(frame.y(), frame.height()) {
                let Some(target) = Rect::new(x, y, width, height).filter(|&t| self.visible(t))
                else {
                    continue;
                };
                let scale_x = to_f32(width) / to_f32(source_width.max(1));
                let scale_y = to_f32(height) / to_f32(source_height.max(1));
                let paint = Paint {
                    shader: Pattern::new(
                        shadow.pixmap.as_ref(),
                        SpreadMode::Pad,
                        quality,
                        1.0,
                        Transform::from_row(
                            scale_x,
                            0.0,
                            0.0,
                            scale_y,
                            to_f32(x) - to_f32(source_x) * scale_x,
                            to_f32(y) - to_f32(source_y) * scale_y,
                        ),
                    ),
                    ..Paint::default()
                };
                if let Some(path) = draw::rounded_rect_path(target, [0.0; 4], 0.0) {
                    self.pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        self.transform,
                        None,
                    );
                }
            }
        }
    }

    /// A frame's restrained glass edge: a dark hairline outside, or the
    /// host's border, and just inside it a light rim, brightest along the
    /// top, and softer on a window without the focus, which steps back.
    fn edges(&mut self, rect: Rect, radii: [f32; 4], palette: &Palette, focused: bool) {
        if !self.visible(rect.outset(1)) {
            return;
        }
        let (shade, top, bottom) = match (palette.dark, focused) {
            (true, true) => (
                ColorU8::from_rgba(0, 0, 0, 166),
                with_alpha(WHITE, 31),
                with_alpha(WHITE, 10),
            ),
            (true, false) => (
                ColorU8::from_rgba(0, 0, 0, 166),
                with_alpha(WHITE, 16),
                with_alpha(WHITE, 6),
            ),
            (false, true) => (
                ColorU8::from_rgba(0, 0, 0, 31),
                with_alpha(WHITE, 179),
                with_alpha(WHITE, 0),
            ),
            (false, false) => (
                ColorU8::from_rgba(0, 0, 0, 31),
                with_alpha(WHITE, 102),
                with_alpha(WHITE, 0),
            ),
        };
        let border = palette.host_border.unwrap_or(shade);
        self.outline(rect, radii, 1.0, border);
        let from = to_f32(rect.y()) + 1.0;
        if let Some(path) = draw::rounded_rect_path(rect, radii, 1.5)
            && let Some(shader) = draw::vertical_gradient(from, from + RIM_FADE, top, bottom)
        {
            draw::paint_path(&mut self.pixmap, &path, shader, Some(1.0), self.transform);
        }
    }

    /// Draws `image` scaled by `scale`, screen pixels to each of its
    /// pixels, from `origin`, clipped to `clip` with corner `radii` and to
    /// the whole pixels the scaled image covers, so its edges never smear
    /// past it. A corner the image doesn't reach stays square. An image
    /// one to one with the canvas's pixels is copied as it is.
    fn image_in(
        &mut self,
        image: &Pixmap,
        origin: (i32, i32),
        scale: f32,
        clip: Rect,
        radii: [f32; 4],
        opaque: bool,
    ) {
        let scaled = |pixels: u32| to_i32(image_side(pixels) * scale);
        let Some(drawn) = Rect::new(
            origin.0,
            origin.1,
            scaled(image.width()),
            scaled(image.height()),
        )
        .and_then(|drawn| drawn.intersect(clip))
        .filter(|&drawn| self.visible(drawn)) else {
            return;
        };
        let (left, top) = (drawn.x() == clip.x(), drawn.y() == clip.y());
        let (right, bottom) = (
            drawn.right() == clip.right(),
            drawn.bottom() == clip.bottom(),
        );
        let keep = |reaches: bool, radius: f32| if reaches { radius } else { 0.0 };
        let radii = [
            keep(left && top, radii[0]),
            keep(right && top, radii[1]),
            keep(right && bottom, radii[2]),
            keep(left && bottom, radii[3]),
        ];
        let square = radii.iter().all(|&radius| radius <= 0.0);
        let one_to_one = (scale * to_f32(self.scale) - 1.0).abs() < f32::EPSILON;
        if square && one_to_one && self.copy_opaque(image, origin, drawn, opaque) {
            return;
        }
        let quality = if one_to_one {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        };
        let paint = Paint {
            shader: Pattern::new(
                image.as_ref(),
                SpreadMode::Pad,
                quality,
                1.0,
                Transform::from_row(scale, 0.0, 0.0, scale, to_f32(origin.0), to_f32(origin.1)),
            ),
            anti_alias: radii.iter().any(|&radius| radius > 0.0),
            ..Paint::default()
        };
        if let Some(path) = draw::rounded_rect_path(drawn, radii, 0.0) {
            self.pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                self.transform,
                None,
            );
        }
    }

    /// Copies `drawn` of `image`, in buffer pixels at the scale with its
    /// top-left corner at `origin` on the screen, row by row: what drawing
    /// it over does when all of it is opaque, as it is when `opaque` and
    /// otherwise when its pixels say so. `false`, copying nothing, when
    /// some of it isn't.
    fn copy_opaque(
        &mut self,
        image: &Pixmap,
        origin: (i32, i32),
        drawn: Rect,
        opaque: bool,
    ) -> bool {
        let Some(target) = drawn.intersect(self.area) else {
            return true;
        };
        let scale = self.scale;
        let index = |value: i32| usize::try_from(value.checked_mul(scale)?).ok();
        let (Some(x), Some(y), Some(width), Some(height), Some(stride), Some(canvas_width)) = (
            index(target.x() - origin.0),
            index(target.y() - origin.1),
            index(target.width()),
            index(target.height()),
            usize::try_from(image.width()).ok(),
            usize::try_from(self.pixmap.width()).ok(),
        ) else {
            return false;
        };
        let rows = || {
            (y..y + height).map(move |row| {
                let start = (row * stride + x) * 4;
                image.data().get(start..start + width * 4)
            })
        };
        let opaque = opaque
            || rows().all(|row| {
                row.is_some_and(|row| {
                    row.as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| pixel[3] == u8::MAX)
                })
            });
        if !opaque {
            return false;
        }
        let (Some(left), Some(top)) = (
            index(target.x() - self.area.x()),
            index(target.y() - self.area.y()),
        ) else {
            return false;
        };
        let data = self.pixmap.data_mut();
        for (offset, row) in rows().enumerate() {
            let start = ((top + offset) * canvas_width + left) * 4;
            if let (Some(row), Some(into)) = (row, data.get_mut(start..start + width * 4)) {
                into.copy_from_slice(row);
            }
        }
        true
    }

    /// An empty canvas over `area` of the screen, with the same scale,
    /// backdrop and colors, for [`Self::composite`].
    fn layer(&self, area: Rect) -> Option<Self> {
        Self::new(area, self.scale, self.backdrop, self.palette)
    }

    /// Blends `layer`, made by [`Self::layer`], over this canvas at
    /// `opacity`, with what it holds moved on the screen by `motion`:
    /// smoothly resampled when that scales it.
    fn composite(&mut self, layer: &Self, opacity: f32, motion: Transform) {
        let quality = if motion.has_scale() {
            FilterQuality::Bilinear
        } else {
            FilterQuality::Nearest
        };
        let paint = PixmapPaint {
            opacity,
            quality,
            ..PixmapPaint::default()
        };
        let pixel = self.pixel();
        let transform = self
            .transform
            .pre_concat(motion)
            .pre_translate(to_f32(layer.area.x()), to_f32(layer.area.y()))
            .pre_scale(pixel, pixel);
        self.pixmap
            .draw_pixmap(0, 0, layer.pixmap.as_ref(), &paint, transform, None);
    }

    /// Writes the drawn rectangle into `frame`, which holds the screen at
    /// the same scale.
    fn copy_into(&self, frame: &mut Pixmap) {
        let pixels = self.area.scale(self.scale);
        let (Ok(frame_width), Ok(x), Ok(y), Ok(width)) = (
            usize::try_from(frame.width()),
            usize::try_from(pixels.x()),
            usize::try_from(pixels.y()),
            usize::try_from(pixels.width()),
        ) else {
            return;
        };
        let row_bytes = width * 4;
        let data = frame.data_mut();
        for (row, source) in self.pixmap.data().chunks_exact(row_bytes).enumerate() {
            let start = ((y + row) * frame_width + x) * 4;
            if let Some(target) = data.get_mut(start..start + row_bytes) {
                target.copy_from_slice(source);
            }
        }
    }
}

/// How a drag's ghost shows, and its count badge's height and the room
/// around its number.
const GHOST_OPACITY: f32 = 0.85;
const GHOST_BADGE: i32 = 18;
const GHOST_BADGE_PAD: i32 = 5;

fn draw_scene(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadows: &Shadows,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
    desktop: (&mut desktop::DesktopLabels, &Thumbnails),
) {
    let palette = canvas.palette;
    if wm.is_borderless() {
        let windows: Vec<&Window> = wm.visible_windows().collect();
        if !windows.iter().any(|window| covers(canvas, wm, window)) {
            canvas.wallpaper();
        }
        for window in windows {
            draw_client(canvas, wm, window, 0.0, 0.0);
        }
        draw_overlays(canvas, wm);
        return;
    }

    // The topmost window at rest whose opaque app covers all of the canvas
    // hides everything under it.
    let windows: Vec<&Window> = wm.drawn_windows().collect();
    let hidden = windows
        .iter()
        .rposition(|window| wm.window_motion(window).is_rest() && covers(canvas, wm, window));
    if hidden.is_none() {
        canvas.wallpaper();
        desktop::draw_desktop(canvas, wm, labels, desktop);
        desktop::draw_drop_mark(canvas, wm);
        if let Some(marquee) = wm.desktop_marquee() {
            draw_marquee(
                &mut canvas.pixmap,
                marquee,
                palette.accent,
                canvas.transform,
            );
        }
    }
    for &window in windows.iter().skip(hidden.unwrap_or(0)) {
        let focused = wm.is_drawn_focused(window);
        // The snap preview sits under the window being dragged, which is
        // always the focused one, fading in and out.
        if focused
            && Some(window.id()) == wm.focused()
            && let Some((preview, opacity)) = wm.drawn_snap_preview()
            && let Some(inner) = Rect::new(
                preview.x() + 8,
                preview.y() + 8,
                preview.width() - 16,
                preview.height() - 16,
            )
        {
            let radii = [to_f32(WINDOW_RADIUS); 4];
            let faded = |alpha: f32| with_alpha(palette.accent, to_u8(alpha * opacity));
            canvas.fill_round(inner, radii, faded(56.0));
            canvas.outline(inner, radii, 1.0, faded(160.0));
        }
        let shadow = if window.is_panel() {
            shadows.popup()
        } else if window.placement() != Placement::Normal {
            None
        } else if focused {
            shadows.focused()
        } else {
            shadows.unfocused()
        };
        let motion = wm.window_motion(window);
        if motion.is_rest() {
            draw_window(canvas, wm, window, focused, shadow, labels);
        } else {
            draw_moving_window(canvas, wm, window, motion, focused, shadow, labels);
        }
    }
    draw_taskbar(canvas, wm, labels);
    draw_overlays(canvas, wm);
    if wm.drawn_launcher_menu().is_some() {
        draw_launcher_menu(canvas, wm, shadows.popup(), glass, labels);
    }
    if wm.drawn_switcher().is_some() {
        draw_switcher(canvas, wm, shadows.popup(), glass, labels);
    }
    control_center::draw_control_center(canvas, wm, shadows.popup(), glass, labels);
    draw_task_preview(canvas, wm, shadows.popup(), glass, labels);
    desktop::draw_context_menu(canvas, wm, labels);
    draw_drag_ghost(canvas, wm, labels);
    draw_properties(canvas, wm, labels);
    draw_toast(canvas, wm, shadows.popup(), labels);
    draw_tooltip(canvas, wm, labels);
    screenshot::draw_region_screenshot(canvas, wm, labels);
}

/// The popups `rects` damage in part, on `screen`, to draw again whole,
/// last, over what the parts drew: a popup blurs what is drawn behind
/// it, so its glass is then the same as a full redraw's. With the whole
/// taskbar when it reaches onto it, as the window manager damages it,
/// since a damage edge across the bar's rounded items draws them a shade
/// off.
fn popups_damaged_in_part(wm: &WindowManager, rects: &[Rect], screen: Rect) -> Vec<Rect> {
    let bar = (!wm.taskbar_covered()).then(|| wm.taskbar_bar()).flatten();
    popup_areas(wm)
        .filter_map(|area| area.intersect(screen))
        .filter(|&area| {
            let touched = rects.iter().any(|rect| rect.intersect(area).is_some());
            let whole = rects.iter().any(|rect| rect.intersect(area) == Some(area));
            touched && !whole
        })
        .map(|area| match bar {
            Some(bar) if area.intersect(bar).is_some() => area.union(bar),
            _ => area,
        })
        .filter_map(|area| area.intersect(screen))
        .collect()
}

/// The toast at the foot of the work area, over everything: a card of
/// the popups' frosted glass, a tinted badge of what it reports before its
/// words. It rises in fading in, and sinks away fading out.
fn draw_toast(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let Some((kind, text, opacity)) = wm.drawn_toast() else {
        return;
    };
    if !wm.toast_area().is_some_and(|area| canvas.visible(area)) {
        return;
    }
    let palette = canvas.palette;
    let chrome = TOAST_INSET + TOAST_BADGE + TOAST_GAP + TOAST_PADDING;
    let label = labels
        .get(text, BODY, palette.text, TOAST_MAX_WIDTH - chrome)
        .cloned();
    let width = chrome + label.as_ref().map_or(0, Label::width);
    let card = toast_rect(width, wm.work_area());
    // Blurred from what is under it before it is drawn, as it rests.
    let behind = canvas.vibrancy(card);
    let (glyph, tint) = match kind {
        ToastKind::Done => (Glyph::Check, palette.accent),
        ToastKind::Note => (Glyph::Info, palette.text_muted),
        ToastKind::Failed => (Glyph::Alert, palette.close),
    };
    let draw = |canvas: &mut Canvas<'_>| {
        draw_glass_card(
            canvas,
            &palette,
            (card, CARD_RADIUS),
            shadow,
            behind.as_ref(),
        );
        let middle = card.y() + card.height() / 2;
        let badge = (card.x() + TOAST_INSET + TOAST_BADGE / 2, middle);
        canvas.circle(
            (to_f32(badge.0), to_f32(badge.1)),
            to_f32(TOAST_BADGE) / 2.0,
            with_alpha(tint, TOAST_TINT),
        );
        canvas.glyph(glyph, badge, tint);
        if let Some(label) = &label {
            let x = card.x() + TOAST_INSET + TOAST_BADGE + TOAST_GAP;
            canvas.label_centered(label, x, middle);
        }
    };
    let below = to_i32(((1.0 - opacity) * to_f32(TOAST_RISE)).round());
    draw_shifted(canvas, opacity, below, draw);
}

/// A desktop icon's Properties card, centered on the screen over all but
/// toasts and tooltips.
fn draw_properties(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    let Some((properties, layout)) = wm.desktop_properties() else {
        return;
    };
    if !canvas.visible(layout.card.outset(MENU_SHADOW_EXTENT)) {
        return;
    }
    let rows = properties.rows();
    float_ui(canvas, labels, |ui, (x, y)| {
        ui.properties_card(layout.translate(-x, -y), &rows, ());
    });
}

/// The tooltip of what the pointer rests on, over everything, kept on the
/// screen.
fn draw_tooltip(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    let Some((text, anchor)) = wm.tooltip() else {
        return;
    };
    if !wm.tooltip_area().is_some_and(|area| canvas.visible(area)) {
        return;
    }
    let (width, height) = wm.size();
    let screen = Rect::new_clamped(0, 0, width, height);
    float_ui(canvas, labels, |ui, (x, y)| {
        ui.tooltip(text, anchor.translate(-x, -y), screen.translate(-x, -y));
    });
}

/// Draws with the built-in apps' widgets on `canvas`, as `draw` does at
/// the canvas's origin on the screen, which it is given: nothing is hit.
fn float_ui(
    canvas: &mut Canvas<'_>,
    labels: &mut LabelCache,
    draw: impl FnOnce(&mut Ui<'_, ()>, (i32, i32)),
) {
    let (area, palette) = (canvas.area, canvas.palette);
    let origin = (area.x(), area.y());
    let mut hits = Vec::new();
    let mut ui = Ui::new(
        &mut canvas.pixmap,
        labels,
        palette,
        origin,
        area,
        None,
        &mut hits,
    );
    draw(&mut ui, origin);
}

/// What a drag carries under the pointer, over everything: its icon, and
/// when it carries more than one item their count in an accent badge on
/// the icon's top-right corner, within [`GHOST_EXTENT`] of it.
fn draw_drag_ghost(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    let Some(ghost) = wm.drag_ghost() else {
        return;
    };
    let palette = canvas.palette;
    canvas.icon_faded(&ghost.icon, ghost.rect, palette.dark, labels, GHOST_OPACITY);
    if ghost.count < 2 {
        return;
    }
    let Some(label) = labels
        .get(&ghost.count.to_string(), BADGE, WHITE, i32::MAX)
        .cloned()
    else {
        return;
    };
    let width = (label.width() + 2 * GHOST_BADGE_PAD).max(GHOST_BADGE);
    let badge = Rect::new_clamped(
        ghost.rect.right() + GHOST_EXTENT - width,
        ghost.rect.y() - GHOST_EXTENT / 2,
        width,
        GHOST_BADGE,
    );
    canvas.fill_round(badge, [to_f32(GHOST_BADGE) / 2.0; 4], palette.accent);
    canvas.label_centered(
        &label,
        badge.x() + (width - label.width()) / 2,
        badge.y() + GHOST_BADGE / 2,
    );
}

/// Whether `window`'s app is drawn over all of `canvas`, opaque: its
/// buffer, at the canvas's scale, reaches across the canvas inside its
/// client area, square of the frame's rounded corners, and every pixel of
/// it there is opaque.
fn covers(canvas: &Canvas<'_>, wm: &WindowManager, window: &Window) -> bool {
    let client = wm.drawn_client_rect(window);
    let Some(buffer) = window.buffer() else {
        return false;
    };
    let scale = canvas.scale;
    let corner = if wm.is_borderless() {
        0
    } else if window.is_panel() {
        to_i32(PANEL_RADIUS.ceil())
    } else if window.placement() == Placement::Normal {
        i32::from(wm.style().radius)
    } else {
        0
    };
    let shown = Rect::new(
        client.x(),
        client.y(),
        pixmap_width(buffer) / scale,
        pixmap_height(buffer) / scale,
    )
    .and_then(|shown| shown.intersect(client))
    .and_then(|shown| {
        let inner = shown.height() - 2 * corner;
        Rect::new(shown.x(), shown.y() + corner, shown.width(), inner)
    });
    if !shown.is_some_and(|shown| canvas.within(shown)) {
        return false;
    }
    if window.is_opaque() {
        return true;
    }
    let area = canvas.area;
    let (Ok(x), Ok(y), Ok(width), Ok(stride)) = (
        usize::try_from((area.x() - client.x()) * scale),
        usize::try_from((area.y() - client.y()) * scale),
        usize::try_from(area.width() * scale),
        usize::try_from(buffer.width()),
    ) else {
        return false;
    };
    let rows = usize::try_from(area.height() * scale).unwrap_or(0);
    (y..y + rows).all(|row| {
        let start = (row * stride + x) * 4;
        buffer
            .data()
            .get(start..start + width * 4)
            .is_some_and(|row| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == u8::MAX)
            })
    })
}

/// A window on its way in or out: drawn on a layer of what of it lands on
/// the canvas, then blended over at its opacity, scaled about its center
/// and moved down.
fn draw_moving_window(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    motion: WindowMotion,
    focused: bool,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let rect = wm.frame_rect(window);
    let (cx, cy) = (
        to_f32(rect.x()) + to_f32(rect.width()) / 2.0,
        to_f32(rect.y()) + to_f32(rect.height()) / 2.0,
    );
    let scale = motion.scale.max(f32::EPSILON);
    let transform = Transform::from_translate(cx, cy + motion.dy)
        .pre_scale(scale, scale)
        .pre_translate(-cx, -cy);
    // The canvas's area mapped back onto the window, a pixel wider for
    // the smoothing, as far as the window and its shadow reach.
    let area = canvas.area;
    let back =
        |value: i32, center: f32, shift: f32| center + (to_f32(value) - shift - center) / scale;
    let (left, top) = (back(area.x(), cx, 0.0), back(area.y(), cy, motion.dy));
    let (right, bottom) = (
        back(area.right(), cx, 0.0),
        back(area.bottom(), cy, motion.dy),
    );
    let (left, top) = (to_i32(left.floor()) - 1, to_i32(top.floor()) - 1);
    let (right, bottom) = (to_i32(right.ceil()) + 1, to_i32(bottom.ceil()) + 1);
    let Some(source) = Rect::new(left, top, right - left, bottom - top)
        .and_then(|source| source.intersect(rect.outset(SHADOW_EXTENT)))
    else {
        return;
    };
    if let Some(mut layer) = canvas.layer(source) {
        draw_window(&mut layer, wm, window, focused, shadow, labels);
        canvas.composite(&layer, motion.opacity, transform);
    }
}

/// Apps' menus and tooltips, unframed where they placed them.
fn draw_overlays(canvas: &mut Canvas<'_>, wm: &WindowManager) {
    for overlay in wm.overlays() {
        let rect = overlay.rect();
        if let Some(buffer) = overlay.buffer() {
            let pixel = canvas.pixel();
            canvas.image_in(buffer, (rect.x(), rect.y()), pixel, rect, [0.0; 4], false);
        }
    }
}

fn draw_window(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    focused: bool,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let rect = wm.frame_rect(window);
    if !canvas.visible(rect.outset(SHADOW_EXTENT)) {
        return;
    }
    let style = wm.style();
    let palette = canvas.palette;
    let floating = window.placement() == Placement::Normal;
    let radius = if floating {
        f32::from(style.radius)
    } else {
        0.0
    };
    if floating {
        canvas.shadow(shadow, rect);
    }
    // Quick Look floats frameless, its own header at its top, its corners
    // rounded under a hairline.
    if window.is_panel() {
        let radii = [PANEL_RADIUS; 4];
        draw_client(canvas, wm, window, PANEL_RADIUS, PANEL_RADIUS);
        canvas.outline(rect, radii, 1.0, palette.border);
        return;
    }
    // An app that draws its own frame fills it, its corners rounded as
    // the shell's frames are.
    if !window.is_decorated() {
        draw_client(canvas, wm, window, radius, radius);
        return;
    }
    // The focused window is glass, its titlebar and whatever its app
    // leaves transparent, such as a built-in app's sidebar: one piece, with
    // no line between them. Opaque apps draw over it. Unfocused windows
    // lose the glass for the flat surface, as they lose their vibrancy, so
    // windows stacked over each other stand apart.
    if covers(canvas, wm, window) {
        // All the canvas shows of it is its opaque app.
    } else if focused {
        canvas.glass(rect, [radius; 4], palette.surface, CachedWallpaper::mica);
    } else {
        canvas.fill_round(rect, [radius; 4], palette.surface);
    }
    draw_client(canvas, wm, window, 0.0, radius);
    canvas.edges(rect, [radius; 4], &palette, focused);

    let ink =
        |strong: u8, faint: u8| with_alpha(palette.text, if focused { strong } else { faint });
    let area = wm.title_area(rect);
    if canvas.visible(area) {
        draw_title(canvas, wm, window, area, focused, labels);
    }

    let radii = [to_f32(CONTROL_RADIUS); 4];
    for (button, area) in wm.window_title_buttons(window, rect) {
        if !canvas.visible(area) {
            continue;
        }
        let hovered = wm.hover() == Some(Hover::Button(window.id(), button));
        let pressed = wm.pressed() == Some((window.id(), button));
        let close = button == TitleButton::Close;
        // A soft pill under the pointer: red under the close button.
        let (background, glyph) = match (close, pressed, hovered) {
            (true, true, _) => (Some(with_alpha(palette.close, 61)), palette.close),
            (true, false, true) => (Some(with_alpha(palette.close, 36)), palette.close),
            (false, true, _) => (Some(palette.pressed), palette.text),
            (false, false, true) => (Some(palette.hover), palette.text),
            (_, false, false) => (None, ink(204, 115)),
        };
        if let Some(background) = background {
            canvas.fill_round(area, radii, background);
        }
        draw_glyph(canvas, button, area, floating, glyph);
    }
}

/// A window's app icon and title in its titlebar's `area`: from its left
/// edge, or centered in it while the buttons are on the left.
fn draw_title(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    area: Rect,
    focused: bool,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let color = if focused {
        with_alpha(palette.text, 230)
    } else {
        palette.text_muted
    };
    let lead = TITLEBAR_ICON + TITLEBAR_ICON_GAP;
    let room = area.width() - lead;
    let title_width = labels
        .get(window.title(), CAPTION_STRONG, color, room)
        .map_or(0, Label::width);
    let x = if wm.style().window_controls == WindowControlsPosition::Left {
        area.x() + (area.width() - lead - title_width) / 2
    } else {
        area.x()
    };
    let center_y = area.y() + TITLEBAR_HEIGHT / 2;
    let icon = Rect::new_clamped(
        x,
        center_y - TITLEBAR_ICON / 2,
        TITLEBAR_ICON,
        TITLEBAR_ICON,
    );
    if icon.right() <= area.right() {
        let opacity = if focused { 1.0 } else { INACTIVE_ICON };
        canvas.icon_faded(&wm.window_icon(window), icon, palette.dark, labels, opacity);
    }
    if let Some(title) = labels.get(window.title(), CAPTION_STRONG, color, room) {
        canvas.label_centered(title, x + lead, center_y);
    }
}

/// Crisp 10 px minimize, maximize or restore, and close glyphs, in
/// [`GLYPH_STROKE`] strokes kept inside the 10 px box, so the square's
/// corners stay whole at 1x.
fn draw_glyph(
    canvas: &mut Canvas<'_>,
    button: TitleButton,
    area: Rect,
    floating: bool,
    color: ColorU8,
) {
    const GLYPH_STROKE: f32 = 1.25;
    const HALF: f32 = GLYPH_STROKE / 2.0;
    let (left, top) = (
        area.x() + area.width() / 2 - 5,
        area.y() + area.height() / 2 - 5,
    );
    let (x, y) = (to_f32(left), to_f32(top));
    match button {
        TitleButton::Minimize => {
            canvas.line((x, y + 5.5), (x + 10.0, y + 5.5), GLYPH_STROKE, color);
        }
        TitleButton::Maximize if floating => {
            let square = Rect::new_clamped(left, top, 10, 10);
            canvas.outline(square, [1.5; 4], GLYPH_STROKE, color);
        }
        TitleButton::Maximize => {
            // Restore: an 8 by 8 square in front of the corner of another.
            let front = Rect::new_clamped(left, top + 2, 8, 8);
            canvas.outline(front, [1.5; 4], GLYPH_STROKE, color);
            let mut back = tiny_skia::PathBuilder::new();
            back.move_to(x + 2.0 + HALF, y + 2.0);
            back.line_to(x + 2.0 + HALF, y + HALF);
            back.line_to(x + 10.0 - HALF, y + HALF);
            back.line_to(x + 10.0 - HALF, y + 8.0 - HALF);
            back.line_to(x + 8.0, y + 8.0 - HALF);
            if let Some(back) = back.finish() {
                draw::stroke_path(
                    &mut canvas.pixmap,
                    &back,
                    GLYPH_STROKE,
                    color,
                    canvas.transform,
                );
            }
        }
        TitleButton::Close => {
            canvas.line((x + 0.5, y + 0.5), (x + 9.5, y + 9.5), 1.2, color);
            canvas.line((x + 9.5, y + 0.5), (x + 0.5, y + 9.5), 1.2, color);
        }
    }
}

/// The app's pixels, clipped to its client area: the top `top` and bottom
/// `bottom` rows clipped to the frame's round corners of those radii, and
/// the rest, most of it, plainly.
fn draw_client(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    top: f32,
    bottom: f32,
) {
    let client = wm.drawn_client_rect(window);
    if wm.is_borderless() {
        canvas.fill_rect(client, canvas.palette.window);
    }
    let Some(buffer) = window.buffer() else {
        return;
    };
    // The app's pixels are at the screen's scale: one to one.
    let pixel = canvas.pixel();
    let opaque = window.is_opaque();
    let origin = (client.x(), client.y());
    let head = to_i32(top.ceil()).min(client.height());
    let foot = to_i32(bottom.ceil()).min(client.height() - head);
    if let Some(head) = Rect::new(client.x(), client.y(), client.width(), head) {
        canvas.image_in(buffer, origin, pixel, head, [top, top, 0.0, 0.0], opaque);
    }
    if let Some(body) = Rect::new(
        client.x(),
        client.y() + head,
        client.width(),
        client.height() - head - foot,
    ) {
        canvas.image_in(buffer, origin, pixel, body, [0.0; 4], opaque);
    }
    if let Some(foot) = Rect::new(client.x(), client.bottom() - foot, client.width(), foot) {
        canvas.image_in(
            buffer,
            origin,
            pixel,
            foot,
            [0.0, 0.0, bottom, bottom],
            opaque,
        );
    }
}

fn draw_taskbar(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    // Laid out only when drawn: most frames change only a window. A
    // focused full-screen window covers it.
    if wm.taskbar_covered() || !wm.taskbar_bar().is_some_and(|bar| canvas.visible(bar)) {
        return;
    }
    let Some(layout) = wm.taskbar_layout() else {
        return;
    };
    let palette = canvas.palette;
    let bar = layout.bar;
    canvas.glass(
        bar,
        [to_f32(BAR.radius); 4],
        palette.surface,
        CachedWallpaper::frosted,
    );
    // A crisp edge toward the desktop: a shade, or the host's border,
    // then a highlight.
    let (shade, shine) = if palette.dark {
        (ColorU8::from_rgba(0, 0, 0, 102), with_alpha(WHITE, 28))
    } else {
        (ColorU8::from_rgba(0, 0, 0, 18), with_alpha(WHITE, 180))
    };
    let shade = palette.host_border.unwrap_or(shade);
    let (shade_y, shine_y) = if bar.y() == 0 {
        (bar.bottom() - 1, bar.bottom() - 2)
    } else {
        (bar.y(), bar.y() + 1)
    };
    canvas.fill_rect(Rect::new_clamped(bar.x(), shade_y, bar.width(), 1), shade);
    canvas.fill_rect(Rect::new_clamped(bar.x(), shine_y, bar.width(), 1), shine);

    let launcher = layout.launcher;
    let open = wm.launcher_menu().is_some();
    tray_button(canvas, wm, launcher, Hover::Launcher, open);
    if canvas.visible(launcher) {
        let color = if open {
            palette.accent
        } else {
            with_alpha(palette.text, 230)
        };
        icons::launcher_glyph(&mut canvas.pixmap, launcher, color, canvas.transform);
    }

    let all_windows = wm.task_windows_all();
    for (task, button) in wm.drawn_tasks(&layout) {
        if canvas.visible(button) {
            draw_task(canvas, wm, task, all_windows.for_task(task), button, labels);
        }
    }
    if let Some(mark) = wm.taskbar_pin_mark() {
        canvas.fill_round(mark, [to_f32(mark.width()) / 2.0; 4], palette.accent);
    }

    if let Some(clock) = layout.clock {
        // Lit while the Control Center it opens is open.
        let open = wm.control_center().is_some();
        tray_button(canvas, wm, clock, Hover::Clock, open);
        let color = if open {
            palette.accent
        } else {
            with_alpha(palette.text, 230)
        };
        if wm.style().clock {
            if let Some(label) =
                labels.get(wm.clock(), CAPTION_STRONG.tabular(), color, clock.width())
            {
                let x = clock.x() + (clock.width() - label.width()) / 2;
                canvas.label_centered(label, x, clock.y() + clock.height() / 2);
            }
        } else {
            icons::glyph(
                &mut canvas.pixmap,
                wm.audio_glyph(),
                (
                    clock.x() + clock.width() / 2,
                    clock.y() + clock.height() / 2,
                ),
                color,
                canvas.scale,
            );
        }
    }
    draw_show_desktop(canvas, wm, layout.show_desktop);
}

/// A tray button's face at `rect`: in the accent's tint while what it
/// opens is `open`, else lit as the pointer's glow on it eases.
fn tray_button(canvas: &mut Canvas<'_>, wm: &WindowManager, rect: Rect, hover: Hover, open: bool) {
    let palette = canvas.palette;
    let item = [to_f32(BAR.item_radius); 4];
    if open {
        canvas.fill_round(rect, item, with_alpha(palette.accent, ACCENT_SOFT));
    } else {
        glow(canvas, rect, item, wm.taskbar_glow(hover));
    }
}

/// The palette's hover fill over `rect` at `amount` of its strength.
fn glow(canvas: &mut Canvas<'_>, rect: Rect, radii: [f32; 4], amount: f32) {
    if amount > 0.0 {
        let hover = canvas.palette.hover;
        let alpha = to_u8(f32::from(hover.alpha()) * amount.min(1.0));
        canvas.fill_round(rect, radii, with_alpha(hover, alpha));
    }
}

/// The Show desktop sliver at the bar's far edge: a hairline before it,
/// lit as the pointer's glow on it eases.
fn draw_show_desktop(canvas: &mut Canvas<'_>, wm: &WindowManager, sliver: Rect) {
    if !canvas.visible(sliver) {
        return;
    }
    let palette = canvas.palette;
    glow(
        canvas,
        sliver,
        [0.0; 4],
        wm.taskbar_glow(Hover::ShowDesktop),
    );
    let height = sliver.height() / 2;
    let hairline = Rect::new_clamped(
        sliver.x(),
        sliver.y() + (sliver.height() - height) / 2,
        1,
        height,
    );
    canvas.fill_rect(hairline, palette.border);
}

/// A running app's tile on the taskbar, its glass brightened as it is lit.
fn draw_task_tile(canvas: &mut Canvas<'_>, tile: Rect, radii: [f32; 4], card: TaskCard, lit: f32) {
    let (fill, edge) = task_card_tones(&canvas.palette, card);
    let fill = brighten_task_card(&canvas.palette, fill, lit);
    canvas.fill_round(tile, radii, fill);
    canvas.outline(tile, radii, 1.0, edge);
}

/// A taskbar button, a pinned app's or a group of windows': a compact
/// square with its app icon centered, the same for every app. Raised
/// while its app has the focus, lit as the pointer's glow on it eases,
/// its icon shrinking while held and hopping as its app starts. More
/// than one window draws it as a front tile with a thinner card tucked
/// behind its right edge, all inside the button, its icon and mark
/// centered on the tile; one window draws the tile alone, and a pinned app
/// not running only its icon until lit. The one mark underneath shows its
/// app runs, wide in the accent while focused.
fn draw_task(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    task: Task,
    windows: &[WindowId],
    button: Rect,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let radii = [to_f32(BAR.item_radius); 4];
    let focused = wm.focused().is_some_and(|id| windows.contains(&id));
    let previewed = wm
        .task_preview()
        .is_some_and(|preview| preview.task() == task);
    let lit = if previewed {
        1.0
    } else {
        wm.taskbar_glow(task.hover())
    };
    // Several windows: a front tile, and a thinner card tucked behind its
    // right edge, both inside the button so its damage holds them whole.
    // All taskbar tiles stay luminous Clarity glass (never muddied with a
    // dark hover wash over a light card): hovering brightens the glass.
    let button = if windows.len() > 1 {
        let front = Rect::new_clamped(
            button.x(),
            button.y(),
            button.width() - STACK_PEEK,
            button.height(),
        );
        // From just under the tile's hairline, so the two translucent
        // fills never overlap.
        let back = Rect::new_clamped(
            front.right() - 1,
            button.y() + STACK_INSET,
            button.right() - front.right() + 1,
            button.height() - 2 * STACK_INSET,
        );
        let peek = to_f32(STACK_PEEK);
        let back_radii = [0.0, peek, peek, 0.0];
        let (fill, edge) = task_card_tones(&palette, TaskCard::Behind);
        canvas.fill_round(back, back_radii, fill);
        canvas.outline(back, back_radii, 1.0, edge);
        let card = if focused || lit > 0.0 {
            TaskCard::Active
        } else {
            TaskCard::Resting
        };
        draw_task_tile(canvas, front, [STACK_RADIUS; 4], card, lit);
        front
    } else {
        if !windows.is_empty() {
            // A running app's tile, as a stack's front one is.
            let card = if focused {
                TaskCard::Active
            } else {
                TaskCard::Resting
            };
            draw_task_tile(canvas, button, radii, card, lit);
        } else if lit > 0.0 {
            let (fill, edge) = task_card_tones(&palette, TaskCard::Active);
            let scale = lit.min(1.0);
            let fill = with_alpha(fill, to_u8(f32::from(fill.alpha()) * scale));
            let edge = with_alpha(edge, to_u8(f32::from(edge.alpha()) * scale));
            canvas.fill_round(button, radii, fill);
            canvas.outline(button, radii, 1.0, edge);
        }
        button
    };

    let icon = match task {
        Task::Pinned(index) => wm.pinned_app(index).map(AppIcon::for_app),
        Task::Windows(id) => wm.window(id).map(|window| wm.window_icon(window)),
    };
    if let Some(icon) = icon {
        let side = to_i32((to_f32(TASK_ICON) * wm.task_icon_scale(task)).round());
        let hop = to_i32(wm.task_hop(task).round());
        let rect = Rect::new_clamped(
            button.x() + (button.width() - side) / 2,
            button.y() + (button.height() - side) / 2 - hop,
            side,
            side,
        );
        let minimized = !windows.is_empty()
            && windows
                .iter()
                .all(|&id| wm.window(id).is_some_and(Window::is_minimized));
        let opacity = match task {
            // Carried along the bar, it fades where it was.
            Task::Pinned(index) if wm.pinned_dragged(index) => desktop::DRAGGED_OPACITY,
            _ if minimized => INACTIVE_ICON,
            _ => 1.0,
        };
        canvas.icon_faded(&icon, rect, palette.dark, labels, opacity);
    }

    // A whole pill of rows a pixel above the button's foot, centered to
    // the subpixel as it widens or narrows.
    let (width, accent) = wm.task_mark(windows);
    let center = to_f32(button.x()) + to_f32(button.width()) / 2.0;
    let top = to_f32(button.bottom() - 1) - MARK_HEIGHT;
    if width > 0.0
        && let Some(mark) = draw::rounded_path(
            (center - width / 2.0, top),
            (center + width / 2.0, top + MARK_HEIGHT),
            [MARK_HEIGHT / 2.0; 4],
        )
    {
        // From a resting mark's quiet ink to the accent, as it glides.
        let alpha = f32::from(RESTING_MARK_ALPHA);
        let color = with_alpha(
            mix(palette.text_muted, palette.accent, accent),
            to_u8(alpha + (255.0 - alpha) * accent),
        );
        draw::fill_path(&mut canvas.pixmap, &mark, color, canvas.transform);
    }
}

/// How a taskbar button's card stands out: the card stacked behind a
/// button of several windows, the front tile at rest, and either while
/// its app is focused or under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCard {
    Behind,
    Resting,
    Active,
}

/// A taskbar button's card as it stands out: its translucent fill and
/// its hairline.
fn task_card_tones(palette: &Palette, card: TaskCard) -> (ColorU8, ColorU8) {
    let slate = |alpha| ColorU8::from_rgba(15, 23, 42, alpha);
    match (palette.dark, card) {
        (true, TaskCard::Active) => (with_alpha(WHITE, 28), with_alpha(WHITE, 22)),
        (true, TaskCard::Resting) => (with_alpha(WHITE, 15), with_alpha(WHITE, 16)),
        (true, TaskCard::Behind) => (with_alpha(WHITE, 9), with_alpha(WHITE, 13)),
        (false, TaskCard::Active) => (with_alpha(WHITE, 155), slate(18)),
        (false, TaskCard::Resting) => (with_alpha(WHITE, 112), slate(15)),
        (false, TaskCard::Behind) => (with_alpha(WHITE, 72), slate(16)),
    }
}

/// Lifts a taskbar tile's luminous glass slightly while the pointer or its
/// preview rests on it.
fn brighten_task_card(palette: &Palette, fill: ColorU8, lit: f32) -> ColorU8 {
    let boost = if palette.dark { 10.0 } else { 40.0 };
    let alpha = to_u8((f32::from(fill.alpha()) + boost * lit.clamp(0.0, 1.0)).min(255.0));
    with_alpha(fill, alpha)
}

/// A popup card of frosted glass: the Start menu and the switcher, over
/// `behind`, [`Canvas::vibrancy`] of what is under it, at its place; with a
/// crisp specular line just inside its top edge, between the corners.
fn draw_popup(
    canvas: &mut Canvas<'_>,
    palette: &Palette,
    card: Rect,
    shadow: Option<&Shadow>,
    behind: Option<&(Pixmap, Rect)>,
) {
    draw_glass_card(canvas, palette, (card, POPUP_RADIUS), shadow, behind);
}

/// A card of the popups' frosted glass at `card` with corners of `radius`,
/// as [`draw_popup`] draws one.
fn draw_glass_card(
    canvas: &mut Canvas<'_>,
    palette: &Palette,
    (card, radius): (Rect, i32),
    shadow: Option<&Shadow>,
    behind: Option<&(Pixmap, Rect)>,
) {
    let radii = [to_f32(radius); 4];
    canvas.shadow(shadow, card);
    match behind {
        Some((glass, at)) if canvas.visible(card) => draw::image_rounded(
            &mut canvas.pixmap,
            glass,
            (at.x(), at.y()),
            card,
            radii,
            canvas.transform,
        ),
        _ => canvas.fill_round(card, radii, palette.surface),
    }
    canvas.edges(card, radii, palette, true);
    let shine = with_alpha(WHITE, if palette.dark { 34 } else { 190 });
    let rim = Rect::new_clamped(
        card.x() + radius,
        card.y() + 1,
        card.width() - 2 * radius,
        1,
    );
    canvas.fill_rect(rim, shine);
}

/// The Start menu, open or fading out: a card over everything but the
/// switcher, with the search box on top and the apps under their header.
fn draw_launcher_menu(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let Some((menu, layout)) = wm.drawn_launcher_menu() else {
        return;
    };
    if !canvas.visible(menu_area(wm, layout.card)) {
        return;
    }
    // Blurred from where the card rests on the screen, before it is
    // drawn, once while it is open there: the few pixels lower it is while
    // it rises don't show through the blur.
    let behind = glass.get(canvas, layout.card);
    draw_risen(canvas, wm, wm.menu_rise(), |canvas| {
        draw_menu_card(canvas, wm, menu, &layout, shadow, behind, labels);
    });
}

/// Draws a popover off the taskbar with `draw`, risen `rise` of the way
/// into place: at rest, as it is; on its way, on a layer faded to `rise`
/// and moved toward the taskbar by what it has still to rise, so it fades
/// in rising and sinks fading out. Nothing at all once faded out.
fn draw_risen(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    rise: f32,
    draw: impl FnOnce(&mut Canvas<'_>),
) {
    let offset = rise_offset(rise, wm.popovers_from_above());
    draw_shifted(canvas, rise, offset, draw);
}

/// Draws with `draw` at `opacity`, moved `offset` pixels down: as it is
/// when wholly shown; else on a layer, faded and moved. Nothing at all
/// once faded out.
fn draw_shifted(
    canvas: &mut Canvas<'_>,
    opacity: f32,
    offset: i32,
    draw: impl FnOnce(&mut Canvas<'_>),
) {
    if opacity <= 0.0 {
        return;
    }
    if opacity >= 1.0 {
        return draw(canvas);
    }
    if let Some(mut layer) = canvas.layer(canvas.area.translate(0, -offset)) {
        draw(&mut layer);
        canvas.composite(
            &layer,
            opacity,
            Transform::from_translate(0.0, to_f32(offset)),
        );
    }
}

/// Where the Start menu with `card` draws: its shadow, and the room it
/// rises through.
fn menu_area(wm: &WindowManager, card: Rect) -> Rect {
    rise_area(card, SHADOW_EXTENT, wm.popovers_from_above())
}

/// The Start menu's card and everything on it.
fn draw_menu_card(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    menu: &LauncherMenu,
    layout: &LauncherMenuLayout,
    shadow: Option<&Shadow>,
    behind: Option<&(Pixmap, Rect)>,
    labels: &mut LabelCache,
) {
    let card = layout.card;
    let palette = canvas.palette;
    draw_popup(canvas, &palette, card, shadow, behind);
    draw_menu_search(canvas, &menu.query, layout.search, labels);
    let header = if layout.grid {
        APPS_HEADER
    } else {
        RESULTS_HEADER
    };
    let header_x = layout.body.x() + 4;
    let room = layout.body.right() - header_x;
    if let Some(label) = labels.get(header, BADGE, palette.text_muted, room) {
        canvas.label_centered(label, header_x, card.y() + MENU_HEADER_Y);
    }
    draw_menu_apps(canvas, wm, menu, layout, labels);
}

/// The search box: a magnifier, then what was typed and the caret, or the
/// placeholder, over an accent focus bar.
fn draw_menu_search(canvas: &mut Canvas<'_>, query: &str, search: Rect, labels: &mut LabelCache) {
    if !canvas.visible(search) {
        return;
    }
    let palette = canvas.palette;
    let colors = (palette.card, palette.accent);
    let radius = to_f32(PILL_RADIUS);
    draw::focused_field(&mut canvas.pixmap, search, radius, colors, canvas.transform);
    // On a screen too narrow for its parts, the box stays empty.
    if search.width() < SEARCH_MIN_WIDTH {
        return;
    }
    let center_y = search.y() + search.height() / 2;
    canvas.glyph(
        Glyph::Search,
        (search.x() + 20, center_y),
        palette.text_muted,
    );
    let text_x = search.x() + 36;
    let room = search.right() - 12 - text_x;
    let (text, color) = if query.is_empty() {
        (SEARCH_PLACEHOLDER, palette.text_muted)
    } else {
        (query, palette.text)
    };
    let typed = labels.get(text, BODY, color, room).map(|label| {
        canvas.label_centered(label, text_x, center_y);
        label.width()
    });
    let caret_x = if query.is_empty() {
        text_x
    } else {
        text_x + typed.unwrap_or(0) + 1
    };
    let caret_height = 16;
    canvas.fill_round(
        Rect::new_clamped(
            caret_x.min(search.right() - 12),
            center_y - caret_height / 2,
            2,
            caret_height,
        ),
        [1.0; 4],
        palette.accent,
    );
}

/// The matching apps, as tiles or results: the highlighted one pressed and
/// the hovered one lit; or why there are none.
fn draw_menu_apps(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    menu: &LauncherMenu,
    layout: &LauncherMenuLayout,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let matches = menu.matches();
    if matches.is_empty() {
        let empty = if wm.apps().is_empty() {
            NO_APPS
        } else {
            NO_MATCHES
        };
        let body = layout.body;
        if canvas.visible(body)
            && let Some(label) = labels.get(empty, CAPTION, palette.text_muted, body.width())
        {
            let x = body.x() + (body.width() - label.width()) / 2;
            canvas.label_centered(label, x, body.y() + body.height() / 2);
        }
        return;
    }
    for (index, item) in layout.items() {
        let Some(app) = matches.get(index).and_then(|&app| wm.apps().get(app)) else {
            continue;
        };
        if !canvas.visible(item) {
            continue;
        }
        let radii = [to_f32(CARD_RADIUS); 4];
        if menu.selected == Some(index) || wm.pressed_tile() == Some(index) {
            canvas.fill_round(item, radii, palette.pressed);
        } else if menu.hovered == Some(index) {
            canvas.fill_round(item, radii, palette.hover);
        }
        let icon = AppIcon::for_app(app);
        if layout.grid {
            // On a screen too narrow for it, the icon shrinks to its tile.
            let side = GRID_ICON.min(item.width());
            let center_x = item.x() + item.width() / 2;
            let tile = Rect::new_clamped(center_x - side / 2, item.y() + TILE_ICON_TOP, side, side);
            canvas.icon(&icon, tile, palette.dark, labels);
            // The name centered under it, in two lines when one is too
            // short, the second cut with an ellipsis only when still long.
            let room = item.width() - 2 * TILE_NAME_INSET;
            let (first, second) = draw::wrap_lines(labels, &app.name, CAPTION, room);
            let mut center_y = tile.bottom() + TILE_NAME_GAP + TILE_LINE / 2;
            for line in [Some(first), second].into_iter().flatten() {
                if let Some(name) = labels.get(line, CAPTION, palette.text, room) {
                    canvas.label_centered(name, center_x - name.width() / 2, center_y);
                }
                center_y += TILE_LINE;
            }
            continue;
        }
        let center_y = item.y() + item.height() / 2;
        let tile = Rect::new_clamped(
            item.x() + 10,
            center_y - RESULT_ICON / 2,
            RESULT_ICON,
            RESULT_ICON,
        );
        if tile.right() + 10 <= item.right() {
            canvas.icon(&icon, tile, palette.dark, labels);
        }
        let text_x = item.x() + 50;
        let room = item.right() - 10 - text_x;
        let comment = app.comment.as_deref().and_then(|comment| {
            labels
                .get(comment, CAPTION, palette.text_muted, room)
                .cloned()
        });
        // With a description, the name sits above it, both centered as a
        // pair; alone, it is centered in the row.
        let name_y = if comment.is_some() {
            center_y - 7
        } else {
            center_y
        };
        if let Some(name) = labels.get(&app.name, BODY, palette.text, room) {
            canvas.label_centered(name, text_x, name_y);
        }
        if let Some(comment) = comment {
            canvas.label_centered(&comment, text_x, center_y + 8);
        }
    }
}

/// The `Alt+Tab` switcher, open or fading out, over everything.
fn draw_switcher(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let (Some(switcher), Some((card, tiles))) = (wm.drawn_switcher(), wm.switcher_layout()) else {
        return;
    };
    let opacity = wm.switcher_opacity();
    if opacity <= 0.0 || !canvas.visible(card.outset(SHADOW_EXTENT)) {
        return;
    }
    let behind = glass.get(canvas, card);
    if opacity >= 1.0 {
        return draw_switcher_card(canvas, wm, switcher, (card, &tiles), shadow, behind, labels);
    }
    if let Some(mut layer) = canvas.layer(canvas.area) {
        let card_and_tiles = (card, &tiles[..]);
        draw_switcher_card(
            &mut layer,
            wm,
            switcher,
            card_and_tiles,
            shadow,
            behind,
            labels,
        );
        canvas.composite(&layer, opacity, Transform::identity());
    }
}

/// The switcher's card and its tiles, a preview of each window.
fn draw_switcher_card(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    switcher: &Switcher,
    (card, tiles): (Rect, &[(WindowId, Rect)]),
    shadow: Option<&Shadow>,
    behind: Option<&(Pixmap, Rect)>,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    draw_popup(canvas, &palette, card, shadow, behind);

    for (index, &(id, tile)) in tiles.iter().enumerate() {
        if let Some(window) = wm.window(id) {
            let selected = index == switcher.selected;
            draw_window_tile(canvas, wm, window, tile, (selected, None), labels);
        }
    }
}

/// A taskbar button's preview, open or fading out: a card of a live
/// thumbnail of each of its windows, rising off the taskbar.
fn draw_task_preview(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let Some((preview, layout, rise)) = wm.drawn_task_preview() else {
        return;
    };
    if !canvas.visible(layout.area(wm.popovers_from_above())) {
        return;
    }
    let behind = glass.get(canvas, layout.card);
    let hovered = preview.hovered();
    draw_risen(canvas, wm, rise, |canvas| {
        let palette = canvas.palette;
        draw_popup(canvas, &palette, layout.card, shadow, behind);
        for &(id, tile) in &layout.tiles {
            let Some(window) = wm.window(id) else {
                continue;
            };
            let close = hovered
                .filter(|&(hovered, _)| hovered == id)
                .map(|(_, on_close)| on_close);
            draw_window_tile(canvas, wm, window, tile, (false, close), labels);
        }
    });
}

/// A window's tile at `tile`, in the switcher or a taskbar button's
/// preview: its app icon and title over its live pixels, scaled to fit.
/// Ringed in the accent when `selected`; lit when hovered, which `close`
/// says, with its close button, red while the pointer is on it.
fn draw_window_tile(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    tile: Rect,
    (selected, close): (bool, Option<bool>),
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let radii = [to_f32(CARD_RADIUS); 4];
    if selected {
        canvas.fill_round(tile, radii, palette.hover);
        canvas.outline(tile, radii, 2.0, palette.accent);
    } else if close.is_some() {
        canvas.fill_round(tile, radii, palette.hover);
    }
    let middle = tile.y() + TILE_HEADER / 2;
    let icon = Rect::new_clamped(
        tile.x() + TILE_PADDING,
        middle - SWITCHER_ICON / 2,
        SWITCHER_ICON,
        SWITCHER_ICON,
    );
    canvas.icon(&wm.window_icon(window), icon, palette.dark, labels);
    let title_x = icon.right() + TILE_PADDING;
    let title_right = if close.is_some() {
        TaskPreviewLayout::close(tile).x() - 2
    } else {
        tile.right() - TILE_PADDING
    };
    if let Some(label) = labels.get(window.title(), CAPTION, palette.text, title_right - title_x) {
        canvas.label_centered(label, title_x, middle);
    }
    if let Some(on_close) = close {
        let button = TaskPreviewLayout::close(tile);
        let (fill, ink) = if on_close {
            (palette.close, WHITE)
        } else {
            (palette.hover, palette.text)
        };
        canvas.fill_round(button, [to_f32(CONTROL_RADIUS); 4], fill);
        let center = (
            button.x() + PREVIEW_CLOSE / 2,
            button.y() + PREVIEW_CLOSE / 2,
        );
        canvas.glyph(Glyph::Close, center, ink);
    }
    let preview = Rect::new_clamped(
        tile.x() + TILE_PADDING,
        tile.y() + TILE_HEADER,
        tile.width() - 2 * TILE_PADDING,
        tile.height() - TILE_HEADER - TILE_PADDING,
    );
    let radii = [to_f32(CONTROL_RADIUS); 4];
    let Some(buffer) = window.buffer() else {
        canvas.fill_round(preview, radii, palette.window);
        return;
    };
    // Scaled to fit and centered, so a window of any shape shows whole.
    let scale = (to_f32(preview.width()) / image_side(buffer.width()))
        .min(to_f32(preview.height()) / image_side(buffer.height()));
    let drawn = Rect::new_clamped(
        0,
        0,
        to_i32(image_side(buffer.width()) * scale),
        to_i32(image_side(buffer.height()) * scale),
    );
    let at = (
        preview.x() + (preview.width() - drawn.width()) / 2,
        preview.y() + (preview.height() - drawn.height()) / 2,
    );
    let shown = drawn.translate(at.0, at.1);
    canvas.fill_round(shown, radii, palette.window);
    canvas.image_in(buffer, at, scale, shown, radii, false);
}

fn image_side(pixels: u32) -> f32 {
    to_f32(i32::try_from(pixels).unwrap_or(i32::MAX).max(1))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use hotseat_proto::{ColorScheme, InputEvent, MouseButton, SeatMode, Theme};
    use tiny_skia::PremultipliedColorU8;

    use super::*;
    use crate::apps::AppEntry;

    fn renderer(wm: &WindowManager) -> ShellRenderer {
        ShellRenderer::with_text(wm, TextRenderer::bitmap()).expect("renderer")
    }

    fn pixel(frame: &Pixmap, x: i32, y: i32) -> PremultipliedColorU8 {
        frame
            .pixel(u32::try_from(x).expect("x"), u32::try_from(y).expect("y"))
            .expect("pixel on screen")
    }

    fn solid_buffer(width: u32, height: u32, color: ColorU8) -> Pixmap {
        let mut buffer = Pixmap::new(width, height).expect("buffer");
        buffer.fill(tiny_skia::Color::from_rgba8(
            color.red(),
            color.green(),
            color.blue(),
            color.alpha(),
        ));
        buffer
    }

    #[test]
    fn draws_wallpaper_chrome_taskbar_and_the_clipped_client() {
        let mut wm = WindowManager::new(1024, 768, Theme::default(), SeatMode::Agent);
        let id = wm.add_window("Inbox");
        let window = wm.window(id).expect("window");
        let client = wm.client_rect(window);
        let red = ColorU8::from_rgba(220, 20, 20, 255);
        // Larger than the client area: the rest must not spill out.
        wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
        wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
        let mut renderer = renderer(&wm);
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);

        let frame = renderer.frame();
        let wallpaper = wallpaper::render(&wm.style().wallpaper, 1024, 768, ColorScheme::Light)
            .expect("wallpaper");
        assert_eq!(pixel(frame, 1000, 5), pixel(&wallpaper, 1000, 5));
        assert_eq!(
            pixel(frame, client.x() + 10, client.y() + 10).demultiply(),
            red
        );
        assert_eq!(
            pixel(frame, client.right() - 20, client.bottom() - 2).demultiply(),
            red
        );
        // The bottom corners are round: the corner pixel isn't the app's.
        assert_ne!(
            pixel(frame, client.right() - 1, client.bottom() - 1).demultiply(),
            red
        );
        assert_ne!(
            pixel(frame, client.right() + 20, client.y() + 10).demultiply(),
            red
        );
        // The taskbar is frosted glass: the wallpaper, blurred and tinted
        // lighter, its blue still showing through.
        let bar = wm.taskbar_layout().expect("taskbar").bar;
        let (x, y) = (bar.x() + 900, bar.y() + 20);
        let glass = pixel(frame, x, y).demultiply();
        let behind = pixel(&wallpaper, x, y).demultiply();
        assert!(
            glass.red() > behind.red() + 12 && glass.green() > behind.green() + 12,
            "lighter: {glass:?} over {behind:?}"
        );
        assert!(glass.blue() > glass.red() + 24, "still blue: {glass:?}");
    }

    /// The focused window is glass: its titlebar and whatever its app
    /// leaves transparent show the same blurred wallpaper, with no seam
    /// between them, lighter than the desktop beside it; an opaque app
    /// covers it. Unfocused, it settles to the flat surface.
    #[test]
    fn a_windows_titlebar_and_transparent_client_are_one_glass() {
        let mut wm = WindowManager::new(1024, 768, Theme::default(), SeatMode::Agent);
        let id = wm.add_window("Settings");
        let window = wm.window(id).expect("window");
        let (rect, client) = (window.rect(), wm.client_rect(window));
        // A sidebar left transparent, beside an opaque sheet.
        let mut buffer = Pixmap::new(
            u32::try_from(client.width()).expect("width"),
            u32::try_from(client.height()).expect("height"),
        )
        .expect("buffer");
        let sheet = ColorU8::from_rgba(0xF9, 0xF9, 0xFB, 255);
        let sidebar = 200;
        draw::fill_rect(
            &mut buffer,
            Rect::new_clamped(sidebar, 0, client.width() - sidebar, client.height()),
            sheet,
            Transform::identity(),
        );
        wm.commit_client_buffer(id, buffer, &[]);
        let mut renderer = renderer(&wm);
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);

        let frame = renderer.frame();
        // Past the title, over the sidebar.
        let x = rect.x() + 180;
        let column: Vec<ColorU8> = (rect.y() + 2..client.y() + 60)
            .map(|y| pixel(frame, x, y).demultiply())
            .collect();
        let titlebar = column[20];
        let below = column[column.len() - 1];
        assert!(near(titlebar, below, 3), "{titlebar:?} and {below:?}");
        assert!(
            column.windows(2).all(|pair| near(pair[0], pair[1], 2)),
            "no seam under the titlebar: {column:?}"
        );
        let wallpaper = wallpaper::render(&wm.style().wallpaper, 1024, 768, ColorScheme::Light)
            .expect("wallpaper");
        let behind = pixel(&wallpaper, x, client.y() + 40).demultiply();
        assert!(
            titlebar.red() > behind.red() + 16 && titlebar.green() > behind.green() + 16,
            "frosted lighter: {titlebar:?} over {behind:?}"
        );
        let opaque = pixel(frame, client.x() + sidebar + 40, client.y() + 40).demultiply();
        assert_eq!(opaque, sheet);

        wm.add_window("Inbox");
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);
        assert_eq!(
            pixel(renderer.frame(), x, rect.y() + 3).demultiply(),
            wm.style().palette.surface,
            "unfocused"
        );
    }

    /// A host's surface tints the frosted glass at once, and its border
    /// draws the outer hairline of frames and of the taskbar.
    #[test]
    fn the_hosts_surface_tints_the_glass_and_its_border_edges_frames() {
        let mut wm = WindowManager::new(1024, 768, Theme::default(), SeatMode::Agent);
        let id = wm.add_window("Inbox");
        let mut incremental = renderer(&wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        let bar = wm.taskbar_layout().expect("taskbar").bar;
        let (x, y) = (bar.x() + 900, bar.y() + 20);
        let neutral = pixel(incremental.frame(), x, y).demultiply();

        let green = ColorU8::from_rgba(0x10, 0xC0, 0x40, 255);
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            light: Some(hotseat_proto::ThemePalette {
                surface: Some("#C81E1E".parse().expect("a color")),
                border: Some("#10C040".parse().expect("a color")),
                ..hotseat_proto::ThemePalette::default()
            }),
            ..hotseat_proto::ThemeConfig::default()
        })));
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        assert_matches_full_redraw(&wm, &incremental);
        let frame = incremental.frame();
        let tinted = pixel(frame, x, y).demultiply();
        assert!(
            tinted.red() > tinted.green() + 40 && tinted.green() + 40 < neutral.green(),
            "the glass is red now: {tinted:?}"
        );
        let rect = window_rect(&wm, id);
        let edge = pixel(frame, rect.x(), rect.y() + rect.height() / 2).demultiply();
        assert!(near(edge, green, 8), "the frame's edge: {edge:?}");
        let taskbar_edge = pixel(frame, x, bar.y()).demultiply();
        assert!(
            near(taskbar_edge, green, 8),
            "the taskbar's edge: {taskbar_edge:?}"
        );
    }

    /// Whether `a` and `b` differ by at most `tolerance` in every channel.
    fn near(a: ColorU8, b: ColorU8, tolerance: u8) -> bool {
        a.red().abs_diff(b.red()) <= tolerance
            && a.green().abs_diff(b.green()) <= tolerance
            && a.blue().abs_diff(b.blue()) <= tolerance
    }

    fn window_rect(wm: &WindowManager, id: WindowId) -> Rect {
        wm.window(id).expect("window").rect()
    }

    /// Whatever happens, redrawing only the damage leaves the same frame as
    /// redrawing everything.
    #[test]
    fn damage_redraws_match_a_full_redraw() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let first = wm.add_window("Files");
        let second = wm.add_window("Browser");
        let mut incremental = renderer(&wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);

        let blue = ColorU8::from_rgba(30, 60, 200, 255);
        wm.commit_client_buffer(first, solid_buffer(300, 200, blue), &[]);
        let translucent = ColorU8::from_rgba(0, 128, 0, 128);
        wm.commit_client_buffer(second, solid_buffer(500, 300, translucent), &[]);
        let now = Instant::now();
        let rect = window_rect(&wm, second);
        let steps = [
            InputEvent::PointerMove { x: 100, y: 100 },
            InputEvent::PointerDown {
                x: u16::try_from(rect.x() + 200).expect("x"),
                y: u16::try_from(rect.y() + 10).expect("y"),
                button: MouseButton::Left,
            },
            InputEvent::PointerMove { x: 400, y: 300 },
            InputEvent::PointerMove { x: 2, y: 300 },
            InputEvent::PointerUp {
                x: 2,
                y: 300,
                button: MouseButton::Left,
            },
            InputEvent::PointerMove { x: 790, y: 580 },
        ];
        for event in &steps {
            wm.handle_input(event, now);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
        }
        wm.set_mode(SeatMode::Human);
        wm.set_title(second, "Browser - Docs");
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);

        let mut full = renderer(&wm);
        let (width, height) = wm.size();
        full.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        // Curves clipped at a damage edge may anti-alias one level apart;
        // missing damage would differ by far more.
        let close = incremental
            .frame()
            .data()
            .iter()
            .zip(full.frame().data())
            .all(|(a, b)| a.abs_diff(*b) <= 1);
        assert!(close, "incremental redraw differs from a full redraw");
    }

    fn assert_matches_full_redraw(wm: &WindowManager, incremental: &ShellRenderer) {
        let mut full = renderer(wm);
        full.set_scale(incremental.scale);
        let (width, height) = wm.size();
        full.render(wm, &[Rect::new_clamped(0, 0, width, height)]);
        let close = incremental
            .frame()
            .data()
            .iter()
            .zip(full.frame().data())
            .all(|(a, b)| a.abs_diff(*b) <= 1);
        assert!(close, "incremental redraw differs from a full redraw");
    }

    /// The scene of a window, the desktop's icons and the Start menu, its
    /// window drawn by an app at the renderer's `scale`.
    fn scene(scale: i32) -> (WindowManager, ShellRenderer, WindowId) {
        use crate::shell::{DesktopItem, DesktopKind};
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Human);
        let id = wm.add_window("Files");
        wm.set_desktop(
            "/home/seat/Desktop".into(),
            vec![DesktopItem::new("notes.md", DesktopKind::File(Glyph::Text))],
        );
        let client = wm.client_rect(wm.window(id).expect("window"));
        let side = |pixels: i32| u32::try_from(pixels * scale).expect("side");
        let blue = ColorU8::from_rgba(30, 60, 200, 255);
        let buffer = solid_buffer(side(client.width()), side(client.height()), blue);
        wm.commit_client_buffer(id, buffer, &[]);
        open_menu(&mut wm);
        let mut renderer = renderer(&wm);
        renderer.set_scale(scale);
        let (width, height) = wm.size();
        renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        (wm, renderer, id)
    }

    /// At 2x the frame has four pixels for each of the screen's, showing
    /// the picture drawn at 1x, and a partial redraw matches a full one.
    #[test]
    fn a_2x_frame_shows_the_1x_picture_in_twice_the_pixels() {
        let (_, once, _) = scene(1);
        let (mut wm, mut twice, id) = scene(2);
        assert_eq!(
            (twice.frame().width(), twice.frame().height()),
            (1600, 1200)
        );
        draw::assert_2x_shows_1x(twice.frame(), once.frame());

        let now = Instant::now();
        let rect = window_rect(&wm, id);
        let (x, y) = (
            u16::try_from(rect.x() + 200).expect("x"),
            u16::try_from(rect.y() + 10).expect("y"),
        );
        let button = MouseButton::Left;
        for event in [
            InputEvent::KeyDown {
                keysym: 0xff1b,
                code: "Escape".to_owned(),
            },
            InputEvent::PointerDown { x, y, button },
            InputEvent::PointerMove { x: 300, y: 260 },
            InputEvent::PointerUp {
                x: 300,
                y: 260,
                button,
            },
        ] {
            wm.handle_input(&event, now);
            let damage = wm.take_damage();
            twice.render(&wm, &damage);
        }
        assert_matches_full_redraw(&wm, &twice);
    }

    fn app(name: &str, comment: Option<&str>) -> AppEntry {
        AppEntry {
            id: name.to_lowercase(),
            name: name.to_owned(),
            comment: comment.map(str::to_owned),
            program: name.to_lowercase().into(),
            args: Vec::new(),
            is_browser: false,
            icon: None,
            icon_name: None,
            ..AppEntry::default()
        }
    }

    fn press(wm: &mut WindowManager, event: &InputEvent) {
        wm.handle_input(event, Instant::now());
    }

    fn key(wm: &mut WindowManager, code: &str, keysym: u32) {
        let code = code.to_owned();
        press(
            wm,
            &InputEvent::KeyDown {
                keysym,
                code: code.clone(),
            },
        );
        press(wm, &InputEvent::KeyUp { keysym, code });
    }

    fn open_menu(wm: &mut WindowManager) {
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        // On a screen too small for it, the press lands off the launcher.
        let (x, y) = (
            u16::try_from((launcher.x() + 4).max(0)).expect("x"),
            u16::try_from((launcher.y() + 4).max(0)).expect("y"),
        );
        press(
            wm,
            &InputEvent::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            },
        );
        press(
            wm,
            &InputEvent::PointerUp {
                x,
                y,
                button: MouseButton::Left,
            },
        );
    }

    /// The launcher's dots are the text's color, and the accent only while
    /// the Start menu is open.
    #[test]
    fn the_launcher_glyph_is_accent_only_while_start_is_open() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Agent);
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let palette = wm.style().palette;
            let launcher = wm.taskbar_layout().expect("taskbar").launcher;
            // The middle dot, and the one at the top left.
            let dots = [
                (launcher.x() + 17, launcher.y() + 17),
                (launcher.x() + 12, launcher.y() + 12),
            ];
            for (x, y) in dots {
                let dot = pixel(incremental.frame(), x, y).demultiply();
                assert!(near(dot, palette.text, 24), "{scheme:?}: {dot:?}");
                assert!(!near(dot, palette.accent, 40), "{scheme:?}: {dot:?}");
            }
            open_menu(&mut wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            for (x, y) in dots {
                let dot = pixel(incremental.frame(), x, y).demultiply();
                assert!(near(dot, palette.accent, 16), "{scheme:?}: {dot:?}");
            }
        }
    }

    /// The Start menu's frosted glass is blurred again when the window
    /// behind it changes, and kept while only the menu redraws itself.
    #[test]
    fn the_start_menus_glass_follows_the_window_behind_it() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let id = wm.add_window("Behind");
        let red = ColorU8::from_rgba(220, 20, 20, 255);
        wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
        wm.set_apps(vec![app("Chromium", None), app("Files", None)]);
        let mut incremental = renderer(&wm);
        open_menu(&mut wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        let card = wm.launcher_menu_layout().expect("open").card;
        let (x, y) = (card.right() - 4, card.y() + card.height() / 2);
        let glass = pixel(incremental.frame(), x, y).demultiply();
        assert!(glass.red() > glass.green() + 40, "red behind: {glass:?}");

        // Hovering a tile redraws only the menu: the glass is kept.
        let revision = wm.backdrop_revision();
        let (_, tile) = wm
            .launcher_menu_layout()
            .expect("open")
            .items()
            .nth(1)
            .expect("a tile");
        press(
            &mut wm,
            &InputEvent::PointerMove {
                x: u16::try_from(tile.x() + 20).expect("x"),
                y: u16::try_from(tile.y() + 4).expect("y"),
            },
        );
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        assert_eq!(wm.backdrop_revision(), revision);

        // The window behind turns green: so does the glass.
        let green = ColorU8::from_rgba(20, 200, 20, 255);
        wm.commit_client_buffer(id, solid_buffer(2000, 2000, green), &[]);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        let glass = pixel(incremental.frame(), x, y).demultiply();
        assert!(glass.green() > glass.red() + 40, "green behind: {glass:?}");
        assert_matches_full_redraw(&wm, &incremental);
    }

    /// The Start menu draws over the windows in light and dark, its
    /// search, apps and empty state redrawn by damage alone; an app's own
    /// icon shows in it and on its window's taskbar button.
    #[test]
    fn the_start_menu_draws_in_both_schemes() {
        let blue = draw::rgb(0x1A, 0x73, 0xE8);
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Agent);
            let id = wm.add_window("Behind");
            wm.set_app_id(id, "chromium");
            let red = ColorU8::from_rgba(220, 20, 20, 255);
            wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
            let chromium = AppEntry {
                icon: Some(Arc::new(solid_buffer(48, 48, blue))),
                ..app("Chromium", Some("Browse the web"))
            };
            wm.set_apps(vec![chromium, app("Files", None)]);
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let palette = wm.style().palette;
            let before = incremental.frame().clone();
            let (_, pill) = wm.taskbar_layout().expect("taskbar").pills[0];
            let (x, y) = (pill.x() + pill.width() / 2, pill.y() + pill.height() / 2);
            let shown = pixel(&before, x, y).demultiply();
            assert_eq!(shown, blue, "{scheme:?}: the taskbar shows the app's icon");

            open_menu(&mut wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            let layout = wm.launcher_menu_layout().expect("open");
            let frame = incremental.frame();
            let launcher = wm.taskbar_layout().expect("taskbar").launcher;
            let (x, y) = (launcher.x() + 2, launcher.y() + 18);
            assert_ne!(
                pixel(frame, x, y),
                pixel(&before, x, y),
                "the launcher looks pressed"
            );
            let card = layout.card;
            let (x, y) = (card.right() - 4, card.y() + card.height() / 2);
            let glass = pixel(frame, x, y).demultiply();
            assert_ne!(glass, red, "{scheme:?}: the card covers what is behind it");
            assert!(
                glass.red() > glass.green() + 40,
                "{scheme:?}: the window behind shows through, blurred: {glass:?}"
            );
            let search = layout.search;
            assert_eq!(
                pixel(frame, search.right() - 4, search.y() + search.height() / 2).demultiply(),
                palette.card
            );
            // The browser's tile shows its own icon.
            let (_, first) = layout.items().next().expect("a tile");
            let (_, second) = layout.items().nth(1).expect("a tile");
            let center_x = first.x() + first.width() / 2;
            let shown =
                pixel(frame, center_x, first.y() + TILE_ICON_TOP + GRID_ICON / 2).demultiply();
            assert_eq!(shown, blue, "{scheme:?}: the menu shows the app's icon");
            // Nothing is picked until an arrow picks the first app.
            let highlight = |frame: &Pixmap, tile: Rect| {
                pixel(frame, tile.right() - 4, tile.y() + 4).demultiply()
            };
            assert!(near(highlight(frame, first), highlight(frame, second), 2));
            key(&mut wm, "ArrowRight", 0);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            let frame = incremental.frame();
            assert!(
                !near(highlight(frame, first), highlight(frame, second), 2),
                "the highlight"
            );

            // Hovering a tile and moving the highlight redraw only tiles,
            // and still match a full redraw.
            press(
                &mut wm,
                &InputEvent::PointerMove {
                    x: u16::try_from(second.x() + 20).expect("x"),
                    y: u16::try_from(second.y() + 4).expect("y"),
                },
            );
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            key(&mut wm, "ArrowRight", 0);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);

            // Searching lists results; searching for nothing that matches
            // shows why.
            key(&mut wm, "KeyF", u32::from('f'));
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            key(&mut wm, "KeyZ", u32::from('z'));
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            assert_eq!(wm.launcher_menu_layout().expect("open").items().count(), 0);

            key(&mut wm, "Escape", 0);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            let (x, y) = (card.right() - 4, card.y() + card.height() / 2);
            assert_eq!(
                pixel(incremental.frame(), x, y),
                pixel(&before, x, y),
                "closed, what was behind it shows again"
            );
        }
    }

    /// Ticks the renderer at `now` and draws the wm's damage and its own.
    fn frame_at(renderer: &mut ShellRenderer, wm: &mut WindowManager, now: Instant) {
        let mut damage = wm.take_damage();
        damage.extend(renderer.tick(wm, now));
        renderer.render(wm, &damage);
    }

    /// Whether every channel of `color` lies strictly between `a`'s and
    /// `b`'s where those differ.
    fn between(color: ColorU8, a: ColorU8, b: ColorU8) -> bool {
        let channel = |c: u8, a: u8, b: u8| a == b || (a.min(b) < c && c < a.max(b));
        channel(color.red(), a.red(), b.red())
            && channel(color.green(), a.green(), b.green())
            && channel(color.blue(), a.blue(), b.blue())
    }

    /// A new scheme crossfades over the old wallpaper, desktop and glass
    /// alike, and lets the old one go the moment it ends; the first frame
    /// and a resized screen show the new one at once.
    #[test]
    fn a_new_scheme_crossfades_the_wallpaper_and_drops_the_old_one() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let start = Instant::now();
        frame_at(&mut renderer, &mut wm, start);
        assert!(
            !renderer.has_active_animations(),
            "the first frame shows at once"
        );
        let bar = wm.taskbar_layout().expect("taskbar").bar;
        let (desk, glass) = ((200, 40), (bar.x() + 300, bar.y() + 24));
        let light: Vec<ColorU8> = [desk, glass]
            .map(|(x, y)| pixel(renderer.frame(), x, y).demultiply())
            .into();

        wm.set_theme(Theme::Mode(ColorScheme::Dark));
        frame_at(&mut renderer, &mut wm, start);
        assert!(renderer.has_active_animations());
        frame_at(&mut renderer, &mut wm, start + WALLPAPER_FADE / 4);
        let mut settled = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        let (width, height) = wm.size();
        settled.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        for ((x, y), light) in [desk, glass].into_iter().zip(light) {
            let dark = pixel(settled.frame(), x, y).demultiply();
            let midway = pixel(renderer.frame(), x, y).demultiply();
            assert!(
                between(midway, light, dark),
                "{midway:?} from {light:?} to {dark:?}"
            );
        }

        frame_at(&mut renderer, &mut wm, start + WALLPAPER_FADE);
        assert!(renderer.prev_wallpaper.is_none(), "the old one is let go");
        assert_eq!(renderer.frame().data(), settled.frame().data());
        assert_eq!(renderer.tick(&wm, start + WALLPAPER_FADE), None, "idle");
        assert!(!renderer.has_active_animations());

        wm.resize_viewport(320, 240);
        wm.set_theme(Theme::Mode(ColorScheme::Light));
        frame_at(&mut renderer, &mut wm, start + 2 * WALLPAPER_FADE);
        assert!(
            renderer.prev_wallpaper.is_none(),
            "a resized screen doesn't fade"
        );
        let mut fresh = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        fresh.render(&wm, &[Rect::new_clamped(0, 0, 320, 240)]);
        assert_eq!(
            pixel(renderer.frame(), 200, 40),
            pixel(fresh.frame(), 200, 40)
        );
    }

    /// A wallpaper changed again mid-fade fades in from what shows, not
    /// from the one that was fading in.
    /// Drawing a new wallpaper takes longer than its fade: prepared first,
    /// its fade starts from the tick after, so every frame of it shows.
    #[test]
    fn a_prepared_wallpaper_fades_in_from_the_tick_after_it_was_drawn() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let start = Instant::now();
        frame_at(&mut renderer, &mut wm, start);
        let desk = (200, 40);
        let light = pixel(renderer.frame(), desk.0, desk.1).demultiply();

        wm.set_theme(Theme::Mode(ColorScheme::Dark));
        renderer.prepare(&wm);
        assert!(renderer.prepared.is_some(), "drawn ahead of its fade");
        renderer.prepare(&wm);
        // However long drawing it took, the fade starts at the next tick.
        let fade_start = start + Duration::from_secs(1);
        frame_at(&mut renderer, &mut wm, fade_start);
        assert!(renderer.prepared.is_none(), "the frame took it up");
        assert_eq!(
            pixel(renderer.frame(), desk.0, desk.1).demultiply(),
            light,
            "the first frame of the fade still shows the old wallpaper"
        );

        let mut settled = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        let (width, height) = wm.size();
        settled.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        let dark = pixel(settled.frame(), desk.0, desk.1).demultiply();
        frame_at(&mut renderer, &mut wm, fade_start + WALLPAPER_FADE / 2);
        let midway = pixel(renderer.frame(), desk.0, desk.1).demultiply();
        assert!(
            between(midway, light, dark),
            "{midway:?} from {light:?} to {dark:?}"
        );
        frame_at(&mut renderer, &mut wm, fade_start + WALLPAPER_FADE);
        assert_eq!(renderer.frame().data(), settled.frame().data());
    }

    /// While the encoder holds the frame it encodes and the one before,
    /// drawing goes round three frames, and allocates no more.
    #[test]
    fn drawing_goes_round_three_frames_while_the_encoder_holds_two() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let (width, height) = wm.size();
        renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        let mut held = std::collections::VecDeque::new();
        let mut frames: Vec<*const Pixmap> = Vec::new();
        for title in ["One", "Two", "Three", "Four", "Five", "Six", "Seven"] {
            held.push_back(renderer.shared_frame());
            if held.len() > 2 {
                held.pop_front();
            }
            let drawn: Vec<Vec<u8>> = held.iter().map(|frame| frame.data().to_vec()).collect();
            wm.add_window(title);
            let damage = wm.take_damage();
            renderer.render(&wm, &damage);
            for (frame, drawn) in held.iter().zip(&drawn) {
                assert_eq!(frame.data(), &drawn[..], "a held frame changed");
            }
            let frame = Arc::as_ptr(&renderer.shared_frame());
            if !frames.contains(&frame) {
                frames.push(frame);
            }
            assert_matches_full_redraw(&wm, &renderer);
        }
        assert_eq!(frames.len(), 3, "three frames, reused");
    }

    #[test]
    fn a_still_desktop_lets_its_spare_frames_go_and_draws_the_same() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let start = Instant::now();
        renderer.tick(&wm, start);
        let (width, height) = wm.size();
        renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        let held = renderer.shared_frame();
        wm.add_window("One");
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);
        assert_eq!(renderer.trim_deadline(), Some(start + TRIM_AFTER));

        let just_before = (start + TRIM_AFTER)
            .checked_sub(Duration::from_millis(1))
            .expect("instant");
        renderer.trim(just_before);
        assert_eq!(renderer.spares.len(), 1, "kept while drawing is recent");
        renderer.trim(start + TRIM_AFTER);
        assert_eq!(renderer.spares.len(), 0);
        assert_eq!(renderer.scratch.capacity(), 0);
        assert_eq!(renderer.trim_deadline(), None);

        // The encoder still holds a frame: the next is drawn into a copy,
        // the same as a full redraw.
        let encoding = renderer.shared_frame();
        wm.add_window("Two");
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);
        assert!(!Arc::ptr_eq(&encoding, &renderer.shared_frame()));
        assert_matches_full_redraw(&wm, &renderer);
        drop(held);
    }

    /// Damage inside an opaque app shows only the app, and damage where
    /// it is translucent or at its rounded corners shows what is under it,
    /// as a full redraw does.
    #[test]
    fn damage_inside_an_opaque_app_shows_the_app_alone() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let under = wm.add_window("Under");
        let over = wm.add_window("Over");
        let mut incremental = renderer(&wm);
        let blue = ColorU8::from_rgba(30, 60, 200, 255);
        let translucent = ColorU8::from_rgba(0, 128, 0, 128);
        wm.commit_client_buffer(under, solid_buffer(500, 400, translucent), &[]);
        wm.commit_client_buffer(over, solid_buffer(2000, 2000, blue), &[]);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        let client = wm.client_rect(wm.window(over).expect("window"));
        let inside = Rect::new_clamped(client.x() + 20, client.y() + 20, 40, 30);
        incremental.render(&wm, &[inside]);
        assert_eq!(
            pixel(incremental.frame(), inside.x() + 5, inside.y() + 5).demultiply(),
            blue
        );
        let corner = Rect::new_clamped(client.x(), client.bottom() - 12, 16, 12);
        let edge = Rect::new_clamped(client.x() - 4, client.y() + 30, 30, 10);
        incremental.render(&wm, &[corner, edge]);
        assert_matches_full_redraw(&wm, &incremental);

        // Raised over it, the translucent app lets what is under it show.
        wm.focus_window(under);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        let client = wm.client_rect(wm.window(under).expect("window"));
        incremental.render(
            &wm,
            &[Rect::new_clamped(client.x() + 10, client.y() + 10, 30, 30)],
        );
        assert_matches_full_redraw(&wm, &incremental);
    }

    /// Damage at an opaque Quick Look's rounded corner shows what is under
    /// it there, its corners rounded as the panel's are, whatever the
    /// theme's windows are.
    #[test]
    fn damage_at_quick_looks_corner_shows_what_is_under_it() {
        use hotseat_proto::{CornerRadius, ThemeConfig};
        let theme = Theme::Config(Box::new(ThemeConfig {
            radius: Some(CornerRadius::try_from(0).expect("valid radius")),
            ..ThemeConfig::default()
        }));
        let mut wm = WindowManager::new(1280, 800, theme, SeatMode::Agent);
        assert_eq!(wm.style().radius, 0);
        let under = wm.add_window("Under");
        wm.set_maximized(under, true);
        let look = wm.add_window("photo.png");
        wm.set_app_id(look, crate::preview_app::APP_ID);
        let red = ColorU8::from_rgba(220, 20, 20, 255);
        let blue = ColorU8::from_rgba(30, 60, 200, 255);
        wm.commit_client_buffer(under, solid_buffer(2000, 2000, red), &[]);
        wm.commit_client_buffer(look, solid_buffer(2000, 2000, blue), &[]);
        wm.finish_animations();
        let mut incremental = renderer(&wm);
        let (width, height) = wm.size();
        incremental.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);

        // What is under the corner changes; only the corner is redrawn.
        let green = ColorU8::from_rgba(20, 180, 40, 255);
        wm.commit_client_buffer(under, solid_buffer(2000, 2000, green), &[]);
        wm.take_damage();
        let client = wm.client_rect(wm.window(look).expect("panel"));
        let corner = Rect::new_clamped(client.x(), client.bottom() - 12, 6, 12);
        incremental.render(&wm, &[corner]);
        let mut full = renderer(&wm);
        full.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        let (x, y) = (client.x(), client.bottom() - 1);
        let shown = pixel(full.frame(), x, y).demultiply();
        assert!(near(shown, green, 24), "under the corner: {shown:?}");
        assert_eq!(pixel(incremental.frame(), x, y), pixel(full.frame(), x, y));
    }

    /// A frame the encoder still holds is never drawn over: the next one
    /// is drawn in another, which matches a full redraw all the same.
    #[test]
    fn frames_handed_to_the_encoder_stay_as_they_were_drawn() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let (width, height) = wm.size();
        renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        for title in ["One", "Two", "Three", "Four"] {
            // The encoder holds the frame it encoded last.
            let (held, drawn) = (renderer.shared_frame(), renderer.frame().clone());
            wm.add_window(title);
            let damage = wm.take_damage();
            renderer.render(&wm, &damage);
            assert_eq!(held.data(), drawn.data(), "a held frame changed");
            assert_ne!(renderer.frame().data(), drawn.data());
        }
        assert_matches_full_redraw(&wm, &renderer);
    }

    #[test]
    fn a_wallpaper_changed_mid_fade_fades_from_what_shows() {
        let mut wm = WindowManager::new(400, 300, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let start = Instant::now();
        frame_at(&mut renderer, &mut wm, start);
        wm.set_theme(Theme::Mode(ColorScheme::Dark));
        frame_at(&mut renderer, &mut wm, start);
        let midway_at = start + WALLPAPER_FADE / 2;
        frame_at(&mut renderer, &mut wm, midway_at);
        let midway = pixel(renderer.frame(), 200, 40);

        wm.set_theme(Theme::Mode(ColorScheme::Light));
        frame_at(&mut renderer, &mut wm, midway_at);
        assert_eq!(pixel(renderer.frame(), 200, 40), midway);
    }

    /// Damage that touches an open Start menu reports the whole menu
    /// redrawn, so viewers get all of its glass.
    #[test]
    fn damage_touching_the_start_menu_returns_the_whole_menu() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        open_menu(&mut wm);
        renderer.finish_animations();
        wm.finish_animations();
        let (width, height) = wm.size();
        renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        let card = wm.launcher_menu_layout().expect("open").card;

        let part = Rect::new_clamped(card.x() + 8, card.y() + 8, 16, 16);
        let redrawn = renderer.render(&wm, &[part]);
        assert!(redrawn.contains(&part), "{redrawn:?}");
        assert!(
            redrawn
                .iter()
                .any(|rect| rect.intersect(card) == Some(card)),
            "{redrawn:?} covers {card:?}"
        );
    }

    /// A new accent eases in from the one drawn before, and settles on it.
    #[test]
    fn a_new_accent_eases_in_and_settles() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let mut renderer = renderer(&wm);
        let start = Instant::now();
        open_menu(&mut wm);
        frame_at(&mut renderer, &mut wm, start);
        let blue = wm.style().palette.accent;
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        let dot = |renderer: &ShellRenderer| {
            pixel(renderer.frame(), launcher.x() + 17, launcher.y() + 17).demultiply()
        };
        assert!(near(dot(&renderer), blue, 16));

        let rose = draw::rgb(0xE1, 0x1D, 0x48);
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            accent: Some("#E11D48".parse().expect("a color")),
            ..hotseat_proto::ThemeConfig::default()
        })));
        frame_at(&mut renderer, &mut wm, start);
        assert!(near(dot(&renderer), blue, 16), "it sets off from blue");
        frame_at(&mut renderer, &mut wm, start + ACCENT_FADE / 4);
        let midway = dot(&renderer);
        assert!(
            !near(midway, blue, 16) && !near(midway, rose, 16),
            "between the two: {midway:?}"
        );
        frame_at(&mut renderer, &mut wm, start + ACCENT_FADE);
        assert!(near(dot(&renderer), rose, 16));
        assert_matches_full_redraw(&wm, &renderer);
        assert_eq!(renderer.tick(&wm, start + ACCENT_FADE), None, "idle");
    }

    /// Today's number sits in the middle of its accent ring, by the ink
    /// the eye sees, at 1x and 2x.
    #[test]
    fn todays_number_is_centered_in_its_ring_at_every_scale() {
        const TODAY: i64 = 20_798;
        for scale in [1, 2] {
            let mut wm = WindowManager::new(1280, 800, Theme::default(), SeatMode::Agent);
            wm.set_clock("09:41", "Friday, 11 December 2026", TODAY);
            let clock = wm.taskbar_layout().and_then(|layout| layout.clock);
            let clock = clock.expect("clock");
            let (x, y) = (
                u16::try_from(clock.x() + clock.width() / 2).expect("x"),
                u16::try_from(clock.y() + clock.height() / 2).expect("y"),
            );
            let button = MouseButton::Left;
            press(&mut wm, &InputEvent::PointerDown { x, y, button });
            press(&mut wm, &InputEvent::PointerUp { x, y, button });
            wm.finish_animations();
            let layout = wm.control_center_layout().expect("open");
            let calendar = layout.calendar.expect("calendar");
            let cell = crate::calendar::Month::of(TODAY)
                .grid()
                .iter()
                .position(|&day| day == TODAY)
                .expect("today in its month");
            let cell = calendar.day(cell);

            let mut renderer = renderer(&wm);
            renderer.set_scale(scale);
            let (width, height) = wm.size();
            renderer.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
            let palette = wm.style().palette;
            // The box of the pixels `of` picks within `within` buffer
            // pixels of `around`: twice its middle, and its width.
            let middle = |of: &dyn Fn(ColorU8) -> bool, around: (i32, i32), within: i32| {
                let (mut low, mut high) = ((i32::MAX, i32::MAX), (i32::MIN, i32::MIN));
                for y in cell.y() * scale..cell.bottom() * scale {
                    for x in cell.x() * scale..cell.right() * scale {
                        let (dx, dy) = (2 * x + 1 - around.0, 2 * y + 1 - around.1);
                        if dx * dx + dy * dy < 4 * within * within
                            && of(pixel(renderer.frame(), x, y).demultiply())
                        {
                            low = (low.0.min(x), low.1.min(y));
                            high = (high.0.max(x), high.1.max(y));
                        }
                    }
                }
                ((low.0 + high.0 + 1, low.1 + high.1 + 1), high.0 - low.0 + 1)
            };
            // Ink is at least half the way from the accent to the text on it.
            let toward = |color: ColorU8| {
                let channels = |c: ColorU8| [c.red(), c.green(), c.blue()];
                let from = channels(palette.accent);
                let (to, at) = (channels(palette.on_accent), channels(color));
                let way: u32 = (0..3).map(|i| u32::from(at[i].abs_diff(from[i]))).sum();
                let whole: u32 = (0..3).map(|i| u32::from(to[i].abs_diff(from[i]))).sum();
                way * 2 >= whole
            };
            let cell_middle = (
                (2 * cell.x() + cell.width()) * scale,
                (2 * cell.y() + cell.height()) * scale,
            );
            let (ring, side) = middle(
                &|color| near(color, palette.accent, 8),
                cell_middle,
                cell.width() * scale,
            );
            // Inside the ring, clear of its soft edge.
            let (ink, _) = middle(&toward, ring, side / 2 - 1);
            // In half buffer pixels: within one either way.
            assert!(
                (ring.0 - ink.0).abs() <= 1 && (ring.1 - ink.1).abs() <= 1,
                "at {scale}x: ring {ring:?}, ink {ink:?}"
            );
        }
    }

    /// The clock and Show desktop's sliver sit on the bare glass until
    /// hovered, the sliver behind a hairline; who drives the Seat shows
    /// nowhere on the desktop.
    #[test]
    fn the_clock_and_show_desktop_sit_on_bare_glass_until_hovered_in_both_schemes() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Agent);
            wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let layout = wm.taskbar_layout().expect("taskbar");
            let (clock, sliver) = (layout.clock.expect("clock"), layout.show_desktop);
            // The glass is dithered by a level.
            let shown = |frame: &Pixmap, x: i32, y: i32| pixel(frame, x, y).demultiply();
            let bare = shown(incremental.frame(), clock.x() - 4, clock.y() + 4);
            assert!(near(
                shown(incremental.frame(), clock.x() + 2, clock.y() + 2),
                bare,
                2
            ));
            let middle_y = sliver.y() + sliver.height() / 2;
            assert!(near(
                shown(incremental.frame(), sliver.x() + 5, middle_y),
                bare,
                2
            ));
            assert!(
                !near(shown(incremental.frame(), sliver.x(), middle_y), bare, 2),
                "{scheme:?}: a hairline before the sliver"
            );

            let before = incremental.frame().clone();
            wm.set_mode(SeatMode::Human);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_eq!(incremental.frame().data(), before.data(), "{scheme:?}");

            for (x, y) in [
                (clock.x() + 2, clock.y() + 2),
                (sliver.x() + 5, sliver.y() + 4),
            ] {
                press(
                    &mut wm,
                    &InputEvent::PointerMove {
                        x: u16::try_from(x).expect("x"),
                        y: u16::try_from(y).expect("y"),
                    },
                );
                let damage = wm.take_damage();
                incremental.render(&wm, &damage);
                let hovered = shown(incremental.frame(), x, y);
                assert!(!near(hovered, bare, 2), "{scheme:?}: hovered at {x}, {y}");
                assert_matches_full_redraw(&wm, &incremental);
            }
        }
    }

    /// A button of several windows draws its stacked card inside itself:
    /// peeking past the front tile at its right edge, inset above and
    /// below, so redrawing the button alone, as hovering it does, draws
    /// the same as a full redraw.
    #[test]
    fn a_stacked_taskbar_button_draws_within_itself_in_both_schemes() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Agent);
            let first = wm.add_window("Notes");
            wm.set_app_id(first, "editor");
            let second = wm.add_window("Todo");
            wm.set_app_id(second, "editor");
            wm.add_window("Untitled");
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let button = wm
                .taskbar_layout()
                .and_then(|layout| layout.task(Task::Windows(first)))
                .expect("button");
            let shown = |frame: &Pixmap, x: i32, y: i32| pixel(frame, x, y).demultiply();
            let edge = button.right() - 1;
            let bare = shown(incremental.frame(), edge, button.y() + 1);
            assert!(
                !near(
                    shown(incremental.frame(), edge, button.y() + button.height() / 2),
                    bare,
                    2
                ),
                "{scheme:?}: the card behind peeks at the right edge"
            );

            press(
                &mut wm,
                &InputEvent::PointerMove {
                    x: u16::try_from(button.x() + 4).expect("x"),
                    y: u16::try_from(button.y() + 4).expect("y"),
                },
            );
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
        }
    }

    #[test]
    fn the_start_menu_fits_narrow_and_short_screens() {
        for (width, height) in [(120, 400), (40, 120), (400, 60), (1, 1)] {
            let mut wm = WindowManager::new(width, height, Theme::default(), SeatMode::Agent);
            wm.set_apps(vec![app(
                "A very long application name indeed",
                Some("And a long description"),
            )]);
            let mut incremental = renderer(&wm);
            open_menu(&mut wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            key(&mut wm, "KeyA", u32::from('a'));
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
        }
    }

    /// The switcher's shadow is redrawn with it, a chosen text renderer
    /// stays through a theme font change, and previews stop at their
    /// buffer's edge.
    #[test]
    fn the_switcher_redraws_with_its_shadow_and_crisp_previews() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let first = wm.add_window("Files");
        wm.add_window("Mail");
        let green = ColorU8::from_rgba(10, 200, 10, 255);
        // Wide and short: scaled into a preview, it leaves room below.
        wm.commit_client_buffer(first, solid_buffer(400, 20, green), &[]);
        let mut incremental = renderer(&wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            font: Some("Inter".to_owned()),
            ..hotseat_proto::ThemeConfig::default()
        })));

        let now = Instant::now();
        for code in ["AltLeft", "Tab"] {
            wm.handle_input(
                &InputEvent::KeyDown {
                    keysym: 0,
                    code: code.to_owned(),
                },
                now,
            );
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
        }
        assert_eq!(wm.switcher().map(|switcher| switcher.selected), Some(1));
        assert_matches_full_redraw(&wm, &incremental);

        let (_, tiles) = wm.switcher_layout().expect("switcher");
        let (_, tile) = tiles
            .into_iter()
            .find(|&(id, _)| id == first)
            .expect("tile");
        let below = (tile.x() + 20, tile.bottom() - 12);
        assert_ne!(
            pixel(incremental.frame(), below.0, below.1).demultiply(),
            green
        );
        // Centered in the room under its header.
        let preview_middle =
            tile.y() + TILE_HEADER + (tile.height() - TILE_HEADER - TILE_PADDING) / 2;
        assert_eq!(
            pixel(incremental.frame(), tile.x() + 20, preview_middle).demultiply(),
            green
        );
    }

    /// Renders `wm` as the compositor does at `now`: ticked, then the
    /// damage drawn.
    fn live_frame(renderer: &mut ShellRenderer, wm: &mut WindowManager, now: Instant) {
        wm.tick(now);
        frame_at(renderer, wm, now);
    }

    /// A window opening or minimizing is drawn on its way, fading and
    /// smaller, the same however it is damaged, and crisp at rest.
    #[test]
    fn a_window_eases_in_and_out_and_is_crisp_at_rest() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let mut incremental = renderer(&wm);
        let start = Instant::now();
        live_frame(&mut incremental, &mut wm, start);
        let empty = incremental.frame().clone();
        let red = ColorU8::from_rgba(220, 20, 20, 255);
        let id = wm.add_window("Doc");
        wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
        let client = wm.client_rect(wm.window(id).expect("window"));
        let (x, y) = (client.x() + 40, client.y() + 40);
        let desktop = pixel(&empty, x, y).demultiply();
        let shown = |renderer: &ShellRenderer| pixel(renderer.frame(), x, y).demultiply();

        live_frame(&mut incremental, &mut wm, start);
        assert_eq!(shown(&incremental), desktop, "it starts clear");
        let midway = start + Duration::from_millis(60);
        live_frame(&mut incremental, &mut wm, midway);
        assert!(between(shown(&incremental), desktop, red), "fading in");
        assert_matches_full_redraw(&wm, &incremental);
        let start = start + Duration::from_secs(1);
        live_frame(&mut incremental, &mut wm, start);
        assert_eq!(shown(&incremental), red, "crisp at rest");
        assert_matches_full_redraw(&wm, &incremental);

        wm.minimize_window(id);
        live_frame(&mut incremental, &mut wm, start);
        assert_eq!(shown(&incremental), red, "it sets off from where it was");
        live_frame(&mut incremental, &mut wm, start + Duration::from_millis(60));
        assert!(between(shown(&incremental), desktop, red), "fading out");
        assert_matches_full_redraw(&wm, &incremental);
        live_frame(&mut incremental, &mut wm, start + Duration::from_secs(1));
        assert_eq!(shown(&incremental), desktop, "gone");
        assert_matches_full_redraw(&wm, &incremental);
    }

    /// The Start menu closing sinks as it fades, then leaves the desktop as
    /// it was without it.
    #[test]
    fn the_start_menu_fades_out_and_leaves_nothing_behind() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        wm.set_apps(vec![app("Files", None), app("Notes", None)]);
        let mut incremental = renderer(&wm);
        let start = Instant::now();
        live_frame(&mut incremental, &mut wm, start);
        let closed = incremental.frame().clone();
        open_menu(&mut wm);
        live_frame(&mut incremental, &mut wm, start);
        let start = start + Duration::from_secs(1);
        live_frame(&mut incremental, &mut wm, start);
        let open = incremental.frame().clone();
        let card = wm.launcher_menu_layout().expect("open").card;
        let (x, y) = (card.x() + card.width() / 2, card.y() + 30);

        key(&mut wm, "Escape", 0);
        live_frame(&mut incremental, &mut wm, start);
        live_frame(&mut incremental, &mut wm, start + Duration::from_millis(50));
        let fading = pixel(incremental.frame(), x, y).demultiply();
        assert!(
            between(
                fading,
                pixel(&closed, x, y).demultiply(),
                pixel(&open, x, y).demultiply()
            ),
            "{fading:?}"
        );
        assert_matches_full_redraw(&wm, &incremental);
        live_frame(&mut incremental, &mut wm, start + Duration::from_secs(1));
        for (x, y) in [
            (x, y),
            (card.x() + 2, card.y() + 2),
            (card.right() - 2, card.bottom() - 2),
        ] {
            assert_eq!(pixel(incremental.frame(), x, y), pixel(&closed, x, y));
        }
        assert_matches_full_redraw(&wm, &incremental);
    }

    /// A picture on the desktop shows its icon until its thumbnail is
    /// made, then itself, raised on the wallpaper.
    #[test]
    fn a_picture_on_the_desktop_shows_its_thumbnail_once_made() {
        use crate::shell::{DesktopItem, DesktopKind};
        let dir =
            std::env::temp_dir().join(format!("hotseat-desktop-thumb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut picture = Pixmap::new(60, 40).expect("pixmap");
        picture.fill(tiny_skia::Color::from_rgba8(220, 30, 30, 255));
        let path = dir.join("photo.png");
        std::fs::write(&path, picture.encode_png().expect("encodes")).expect("writes");
        let metadata = std::fs::metadata(&path).expect("stat");
        let modified = metadata.modified().expect("time");
        let seconds = modified
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after")
            .as_secs();

        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Human);
        let mut renderer = renderer(&wm);
        let item = DesktopItem {
            modified: i64::try_from(seconds).expect("fits"),
            size: metadata.len(),
            ..DesktopItem::new("photo.png", DesktopKind::File(Glyph::Image))
        };
        wm.set_desktop(dir.clone(), vec![item]);
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);
        let tile = wm.desktop_tile(0).expect("an icon");
        let icon = crate::shell::wm::DESKTOP_ICON_TOP + crate::shell::wm::DESKTOP_ICON / 2;
        let center = (tile.x() + tile.width() / 2, tile.y() + icon);
        let red = |frame: &Pixmap| {
            let color = pixel(frame, center.0, center.1);
            color.red() > 200 && color.green() < 60 && color.blue() < 60
        };
        assert!(!red(renderer.frame()), "its icon meanwhile");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !renderer.take_thumbnails() {
            assert!(Instant::now() < deadline, "the thumbnail is made");
            let fd = renderer.thumbnails_fd().expect("a worker");
            let mut fds = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            let timeout = rustix::event::Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            let _ = rustix::event::poll(&mut fds, Some(&timeout));
        }
        wm.damage_desktop();
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);
        assert!(red(renderer.frame()), "the picture itself");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Desktop icons draw over the wallpaper in both schemes, and
    /// selecting, hovering, renaming and their menu redraw only what they
    /// damage.
    #[test]
    fn desktop_icons_draw_and_redraw_by_their_damage() {
        use crate::shell::{DesktopItem, DesktopKind};
        let pointer = |x: i32, y: i32| (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Human);
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let bare = incremental.frame().clone();
            let items = vec![
                DesktopItem::new("Projects", DesktopKind::Folder),
                DesktopItem::new(
                    "files.desktop",
                    DesktopKind::Shortcut(Box::new(app("Files", None))),
                ),
                DesktopItem::new("notes.md", DesktopKind::File(Glyph::Text)),
            ];
            wm.set_desktop("/home/seat/Desktop".into(), items);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let tile = wm.desktop_tile(0).expect("an icon");
            let (cx, cy) = (tile.x() + tile.width() / 2, tile.y() + 28);
            assert_ne!(
                pixel(incremental.frame(), cx, cy),
                pixel(&bare, cx, cy),
                "{scheme:?}"
            );

            let second = wm.desktop_tile(2).expect("an icon");
            let (x, y) = pointer(cx, cy);
            let (sx, sy) = pointer(second.x() + 20, second.y() + 20);
            let left = MouseButton::Left;
            let right = MouseButton::Right;
            let steps = [
                InputEvent::PointerDown { x, y, button: left },
                InputEvent::PointerUp { x, y, button: left },
                InputEvent::PointerMove { x: sx, y: sy },
                InputEvent::PointerDown {
                    x: 500,
                    y: 300,
                    button: right,
                },
                InputEvent::PointerUp {
                    x: 500,
                    y: 300,
                    button: right,
                },
                InputEvent::PointerMove { x: 520, y: 320 },
                InputEvent::KeyDown {
                    keysym: 0,
                    code: "Escape".to_owned(),
                },
                InputEvent::PointerDown {
                    x: sx,
                    y: sy,
                    button: left,
                },
                InputEvent::PointerUp {
                    x: sx,
                    y: sy,
                    button: left,
                },
                InputEvent::KeyDown {
                    keysym: 0,
                    code: "F2".to_owned(),
                },
                InputEvent::KeyDown {
                    keysym: u32::from('x'),
                    code: "KeyX".to_owned(),
                },
            ];
            for event in &steps {
                press(&mut wm, event);
                let damage = wm.take_damage();
                incremental.render(&wm, &damage);
            }
            assert!(wm.desktop_rename().is_some(), "renaming");
            assert_matches_full_redraw(&wm, &incremental);
        }
    }

    /// Switching scale while keeping identical physical frame dimensions
    /// (e.g. 800x600@2x -> 1600x1200@1x) still redraws the whole frame and
    /// drops stale wallpaper fades and spares.
    #[test]
    fn rescaling_at_equal_physical_size_redraws_everything() {
        let mut wm = WindowManager::new(800, 600, Theme::Mode(ColorScheme::Light), SeatMode::Human);
        let mut renderer = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        renderer.set_scale(2);
        let start = Instant::now();
        renderer.tick(&wm, start);
        renderer.render(&wm, &[Rect::new_clamped(0, 0, 800, 600)]);
        assert_eq!(
            (renderer.frame().width(), renderer.frame().height()),
            (1600, 1200)
        );

        // Transition to 1600x1200@1x (same 1600x1200 physical buffer).
        wm.resize_viewport(1600, 1200);
        renderer.set_scale(1);
        renderer.tick(&wm, start + Duration::from_millis(16));
        let drawn = renderer.render(&wm, &[]);
        assert_eq!(drawn, vec![Rect::new_clamped(0, 0, 1600, 1200)]);
        assert_matches_full_redraw(&wm, &renderer);
    }

    #[test]
    fn borderless_draws_focused_app_behind_quick_look_panel() {
        let theme = Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            chrome: Some(hotseat_proto::WindowChrome::Borderless),
            ..hotseat_proto::ThemeConfig::default()
        }));
        let mut wm = WindowManager::new(800, 600, theme, SeatMode::Human);
        let app_color = ColorU8::from_rgba(20, 120, 210, 255);
        let panel_color = ColorU8::from_rgba(230, 80, 40, 255);
        let doc = wm.add_window("Doc");
        wm.commit_client_buffer(doc, solid_buffer(800, 600, app_color), &[]);
        let look = wm.add_window("a.png");
        wm.set_app_id(look, crate::preview_app::APP_ID);
        let look_rect = wm.window(look).expect("panel").rect();
        wm.commit_client_buffer(
            look,
            solid_buffer(
                u32::try_from(look_rect.width()).expect("width"),
                u32::try_from(look_rect.height()).expect("height"),
                panel_color,
            ),
            &[],
        );
        // Click outside the panel so the app has focus while the panel stays on top.
        let now = Instant::now();
        wm.handle_input(
            &InputEvent::PointerDown {
                x: 5,
                y: 5,
                button: MouseButton::Left,
            },
            now,
        );
        wm.handle_input(
            &InputEvent::PointerUp {
                x: 5,
                y: 5,
                button: MouseButton::Left,
            },
            now,
        );
        assert_eq!(wm.focused(), Some(doc));

        let mut renderer = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        renderer.render(&wm, &[Rect::new_clamped(0, 0, 800, 600)]);
        let frame = renderer.frame();
        assert_eq!(pixel(frame, 5, 5).demultiply(), app_color);
        assert_eq!(
            pixel(frame, look_rect.x() + 10, look_rect.y() + 10).demultiply(),
            panel_color
        );
    }

    #[test]
    fn reduced_motion_switches_wallpaper_and_accent_in_one_frame() {
        let reduced = |mode: ColorScheme, accent: &str| {
            Theme::Config(Box::new(hotseat_proto::ThemeConfig {
                mode: Some(mode),
                accent: Some(accent.parse().expect("hex")),
                reduced_motion: Some(true),
                ..hotseat_proto::ThemeConfig::default()
            }))
        };
        let mut wm = WindowManager::new(
            320,
            240,
            reduced(ColorScheme::Light, "#2563EB"),
            SeatMode::Human,
        );
        let mut renderer = ShellRenderer::with_text(&wm, TextRenderer::bitmap()).expect("renderer");
        let start = Instant::now();
        renderer.tick(&wm, start);
        renderer.render(&wm, &[Rect::new_clamped(0, 0, 320, 240)]);
        assert!(!renderer.has_active_animations());

        wm.set_theme(reduced(ColorScheme::Dark, "#E11D48"));
        assert!(
            renderer
                .tick(&wm, start + Duration::from_millis(16))
                .is_some(),
            "redraws once for the new wallpaper and accent"
        );
        assert!(!renderer.has_active_animations());
        assert!(renderer.prev_wallpaper.is_none());
        assert_eq!(
            renderer.tick(&wm, start + Duration::from_millis(32)),
            None,
            "idle on the next tick"
        );

        // Turning reduced motion off resumes crossfades, and turning it back on
        // mid-fade immediately drops the crossfade and settles in one redraw.
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            mode: Some(ColorScheme::Light),
            accent: Some("#2563EB".parse().expect("hex")),
            reduced_motion: Some(false),
            ..hotseat_proto::ThemeConfig::default()
        })));
        let t_fade = start + Duration::from_millis(48);
        assert!(renderer.tick(&wm, t_fade).is_some());
        renderer.render(&wm, &[Rect::new_clamped(0, 0, 320, 240)]);
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            mode: Some(ColorScheme::Dark),
            accent: Some("#E11D48".parse().expect("hex")),
            reduced_motion: Some(false),
            ..hotseat_proto::ThemeConfig::default()
        })));
        let t_mid = t_fade + Duration::from_millis(16);
        assert!(renderer.tick(&wm, t_mid).is_some());
        assert!(renderer.has_active_animations(), "crossfade running");

        wm.set_theme(reduced(ColorScheme::Dark, "#E11D48"));
        assert!(
            renderer
                .tick(&wm, t_mid + Duration::from_millis(16))
                .is_some()
        );
        assert!(!renderer.has_active_animations());
        assert!(renderer.prev_wallpaper.is_none());
        assert_eq!(renderer.tick(&wm, t_mid + Duration::from_millis(32)), None);
    }
}
