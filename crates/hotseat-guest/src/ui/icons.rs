//! Vector icons, drawn at any size from one grid: Hotseat's own apps'
//! icons, the launcher's glyph, and the 16 pixel line glyphs of sidebars
//! and search boxes. App icons share one squircle and one light: a soft
//! fall from top to bottom, a specular rim along the top and a little
//! depth along the foot. Every other app shows its own PNG icon, scaled
//! smoothly, or its initial on such a tile.

use std::borrow::Cow;
use std::sync::{Arc, Weak};

use tiny_skia::{
    ColorU8, FilterQuality, LineCap, LineJoin, Path, PathBuilder, Pixmap, Stroke, Transform,
};

use super::draw::{
    self, BADGE, HEADING, HERO, LabelCache, WHITE, mix, pixmap_height, pixmap_width, rgb,
    with_alpha,
};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::shell::{to_f32, to_i32};

/// The most icons [`IconCache`] keeps, and the most bytes of them; past
/// either it starts over.
const MAX_CACHED_ICONS: usize = 256;
const MAX_CACHED_ICON_BYTES: usize = 4 * 1024 * 1024;
/// The grid app icons are drawn on, scaled to their size.
const GRID: f32 = 40.0;
/// The largest an app's own icon is kept, on its longer side: more than
/// any size it is drawn at, on a 2x screen too.
pub const STORED_ICON: i32 = 128;
/// The side a window's own icon is best at, chosen among those its app
/// gives ([`best_window_icon`]): the largest the shell draws one at, on a
/// 2x screen.
pub const WINDOW_ICON_SIDE: u32 = 48;
/// The largest side of a window's own icon read: larger ones are passed
/// over, so no app makes the compositor convert a huge image.
pub const MAX_WINDOW_ICON_SIDE: u32 = 256;
/// The thinnest stroke an app icon draws, in screen pixels.
const MIN_STROKE: f32 = 1.25;
/// The square a 16 pixel glyph is drawn in, its strokes and all.
const GLYPH_LAYER: i32 = 20;
/// The stroke of the small glyphs.
const SMALL_STROKE: f32 = 1.25;
/// An app tile on the grid: a squircle `TILE_INSET` in from every side,
/// with corners of `TILE_RADIUS`.
const TILE_INSET: f32 = 2.5;
const TILE_RADIUS: f32 = 9.0;
/// The tiles of apps without an icon of their own, by a stable hue.
const HUES: [ColorU8; 6] = [
    rgb(0x25, 0x63, 0xEB),
    rgb(0x0D, 0x94, 0x88),
    rgb(0xE1, 0x1D, 0x48),
    rgb(0x7C, 0x3A, 0xED),
    rgb(0xD9, 0x77, 0x06),
    rgb(0x16, 0xA3, 0x4A),
];
/// How much lighter an initial's tile is at its top, and darker at its
/// foot, than its hue.
const SHEEN: (f32, f32) = (0.12, 0.06);
const BLACK: ColorU8 = rgb(0, 0, 0);
/// Files: the folder's back and tab, the sheet in it, and its front, each
/// from top to bottom.
const FOLDER_BACK: (ColorU8, ColorU8) = (rgb(0x25, 0x63, 0xEB), rgb(0x1D, 0x4E, 0xD8));
const FOLDER_SHEET: ColorU8 = rgb(0xF8, 0xFA, 0xFC);
const FOLDER_FRONT: (ColorU8, ColorU8) = (rgb(0x60, 0xA5, 0xFA), rgb(0x3B, 0x82, 0xF6));
/// How far below the grid's middle the folder sits, in grid units.
const FOLDER_DROP: f32 = 1.5;
/// Settings: the tile and the gear, light and dark, from top to bottom.
const SETTINGS_TILE: [(ColorU8, ColorU8); 2] = [
    (rgb(0xE2, 0xE8, 0xF0), rgb(0xCB, 0xD5, 0xE1)),
    (rgb(0x3E, 0x47, 0x56), rgb(0x29, 0x30, 0x3C)),
];
const GEAR: [(ColorU8, ColorU8); 2] = [
    (rgb(0x47, 0x55, 0x69), rgb(0x33, 0x41, 0x55)),
    (rgb(0xE2, 0xE8, 0xF0), rgb(0xCB, 0xD5, 0xE1)),
];
/// Terminal: the tile from top to bottom, the prompt and the cursor.
const TERMINAL: (ColorU8, ColorU8) = (rgb(0x23, 0x28, 0x33), rgb(0x13, 0x16, 0x1D));
const TERMINAL_PROMPT: ColorU8 = rgb(0x34, 0xD3, 0x99);
const TERMINAL_CURSOR: ColorU8 = rgb(0xF1, 0xF5, 0xF9);
/// Program: a cool steel-slate tile holding a crisp mini application window.
const PROGRAM_TILE: (ColorU8, ColorU8) = (rgb(0x64, 0x74, 0x8B), rgb(0x47, 0x55, 0x69));
const PROGRAM_WINDOW: (ColorU8, ColorU8) = (rgb(0xFF, 0xFF, 0xFF), rgb(0xE2, 0xE8, 0xF0));
const PROGRAM_BAR: (ColorU8, ColorU8) = (rgb(0xE2, 0xE8, 0xF0), rgb(0xCB, 0xD5, 0xE1));
const PROGRAM_DOT: ColorU8 = rgb(0x64, 0x74, 0x8B);
/// Image Viewer: the sky falling to teal from top to bottom, the sun, and
/// the far and near peaks, each from top to bottom.
const PICTURE_SKY: (ColorU8, ColorU8) = (rgb(0x7D, 0xD3, 0xFC), rgb(0x14, 0xB8, 0xA6));
const PICTURE_SUN: (ColorU8, ColorU8) = (rgb(0xFE, 0xF0, 0x8A), rgb(0xF5, 0x9E, 0x0B));
const PICTURE_FAR: ColorU8 = with_alpha(WHITE, 150);
const PICTURE_NEAR: (ColorU8, ColorU8) = (rgb(0xFF, 0xFF, 0xFF), rgb(0xCC, 0xFB, 0xF1));
/// Text Editor: the tile from top to bottom, light and dark, its lines of
/// text, and the pen's body and nib.
const EDITOR_TILE: [(ColorU8, ColorU8); 2] = [
    (rgb(0xFF, 0xFD, 0xF7), rgb(0xE7, 0xE5, 0xDE)),
    (rgb(0x3E, 0x47, 0x56), rgb(0x29, 0x30, 0x3C)),
];
const EDITOR_TEXT: [ColorU8; 2] = [rgb(0x94, 0xA3, 0xB8), rgb(0x94, 0xA3, 0xB8)];
const EDITOR_PEN: [ColorU8; 2] = [rgb(0x25, 0x63, 0xEB), rgb(0x60, 0xA5, 0xFA)];
const EDITOR_NIB: [ColorU8; 2] = [rgb(0x1E, 0x29, 0x3B), rgb(0xE2, 0xE8, 0xF0)];
/// Activity Monitor: the terminal's charcoal tile, a faint baseline and
/// the pulse on it.
const MONITOR_BASELINE: ColorU8 = with_alpha(WHITE, 38);
const MONITOR_PULSE: ColorU8 = rgb(0x2D, 0xD4, 0xBF);

/// Trash: frosted metal, light and dark. The bin from top to bottom, the
/// lid from top to bottom and its handle, the hairline round both, and
/// the ribs down the bin, each a groove beside a glint.
const BIN: [[(f32, ColorU8); 3]; 2] = [
    [
        (0.0, rgb(0xDD, 0xE3, 0xEB)),
        (0.45, rgb(0xB5, 0xC0, 0xCD)),
        (1.0, rgb(0x7D, 0x8B, 0xA0)),
    ],
    [
        (0.0, rgb(0x9C, 0xA8, 0xB9)),
        (0.45, rgb(0x73, 0x80, 0x94)),
        (1.0, rgb(0x46, 0x50, 0x61)),
    ],
];
const BIN_LID: [(ColorU8, ColorU8); 2] = [
    (rgb(0xF8, 0xFA, 0xFC), rgb(0xAB, 0xB7, 0xC6)),
    (rgb(0xB8, 0xC3, 0xD1), rgb(0x76, 0x83, 0x97)),
];
const BIN_HANDLE: [ColorU8; 2] = [rgb(0x94, 0xA3, 0xB8), rgb(0x8A, 0x97, 0xAA)];
const BIN_EDGE: [ColorU8; 2] = [
    ColorU8::from_rgba(0x0F, 0x17, 0x2A, 56),
    ColorU8::from_rgba(0x0F, 0x17, 0x2A, 90),
];
const BIN_RIB: [(ColorU8, ColorU8); 2] = [
    (with_alpha(BLACK, 30), with_alpha(WHITE, 110)),
    (with_alpha(BLACK, 56), with_alpha(WHITE, 46)),
];
/// A full bin's paper from top to bottom, and its folded corners, light
/// and dark.
const BIN_PAPER: [(ColorU8, ColorU8); 2] = [
    (rgb(0xFF, 0xFF, 0xFF), rgb(0xF1, 0xF5, 0xF9)),
    (rgb(0xF1, 0xF5, 0xF9), rgb(0xCB, 0xD5, 0xE1)),
];
const BIN_PAPER_FOLD: [ColorU8; 2] = [rgb(0xD5, 0xDD, 0xE7), rgb(0xA9, 0xB5, 0xC5)];

/// A file: its page's inset from the grid's sides and top, corners and
/// folded corner, in grid units.
const PAGE_INSET: (f32, f32) = (6.0, 2.0);
const PAGE_RADIUS: f32 = 5.0;
const PAGE_FOLD: f32 = 9.0;
/// How far below the page's middle its kind's glyph sits, in grid units.
const PAGE_GLYPH_DROP: f32 = 3.0;
/// A document's app icon: its square's side and center on the grid, in
/// the page's body under the folded corner, clear of the page's edges.
const DOCUMENT_APP_SIDE: f32 = 16.0;
const DOCUMENT_APP_CENTER: (f32, f32) = (20.0, 23.0);
/// The page from top to bottom, its hairline, its folded corner and the
/// glyph of a kind without its own color, light and dark: crisp white
/// paper on light, and an elevated slate page on dark.
const PAPER: [(ColorU8, ColorU8); 2] = [
    (rgb(0xFF, 0xFF, 0xFF), rgb(0xF1, 0xF5, 0xF9)),
    (rgb(0x36, 0x3E, 0x4C), rgb(0x28, 0x2F, 0x3A)),
];
const PAGE_EDGE: [ColorU8; 2] = [with_alpha(BLACK, 38), with_alpha(WHITE, 52)];
const PAGE_FOLD_FILL: [ColorU8; 2] = [rgb(0xE2, 0xE8, 0xF0), rgb(0x4A, 0x54, 0x65)];
const PAGE_MUTED: [ColorU8; 2] = [rgb(0x64, 0x74, 0x8B), rgb(0x94, 0xA3, 0xB8)];
/// Each kind of file's glyph color: rich 600-level tints on light paper,
/// luminous 400-level ones on the dark page, each above 6:1 there.
const IMAGE_TINT: [ColorU8; 2] = [rgb(0x0D, 0x94, 0x88), rgb(0x2D, 0xD4, 0xBF)];
const PDF_TINT: [ColorU8; 2] = [rgb(0xE1, 0x1D, 0x48), rgb(0xFB, 0x71, 0x85)];
const TEXT_TINT: [ColorU8; 2] = [rgb(0x25, 0x63, 0xEB), rgb(0x60, 0xA5, 0xFA)];
const CODE_TINT: [ColorU8; 2] = [rgb(0x7C, 0x3A, 0xED), rgb(0xA7, 0x8B, 0xFA)];
const ARCHIVE_TINT: [ColorU8; 2] = [rgb(0xD9, 0x77, 0x06), rgb(0xFB, 0xBF, 0x24)];
/// Package Installer: cobalt-to-indigo tile and subtle tape tint.
const PACKAGE_TILE: (ColorU8, ColorU8) = (rgb(0x3B, 0x82, 0xF6), rgb(0x1D, 0x4E, 0xD8));
const PACKAGE_TAPE: ColorU8 = with_alpha(rgb(0x1D, 0x4E, 0xD8), 110);
/// Archive Extractor: warm amber tile and deep amber zipper channel.
const ARCHIVE_TILE: (ColorU8, ColorU8) = (rgb(0xFB, 0xBF, 0x24), rgb(0xD9, 0x77, 0x06));
const ARCHIVE_CHANNEL: ColorU8 = with_alpha(rgb(0x78, 0x35, 0x0F), 55);

/// An app's icon: one of Hotseat's own apps', the app's own image, or
/// its initial on a tile; or a file's page.
#[derive(Debug, Clone, PartialEq)]
pub enum AppIcon {
    /// The app's own icon, fitted to the square.
    Image(Arc<Pixmap>),
    /// A folder.
    Files,
    /// A gear.
    Settings,
    /// A prompt on a dark tile.
    Terminal,
    /// A mini application window on a steel-slate tile: an executable binary.
    Program,
    /// Peaks under a sun on a sky falling to teal.
    ImageViewer,
    /// Lines of text and a pen on a light tile.
    TextEditor,
    /// A pulse on a dark tile.
    ActivityMonitor,
    /// An isometric package on a cobalt tile.
    PackageInstaller,
    /// A zipper and pull tab on a warm amber tile.
    ArchiveExtractor,
    /// A bin under its lid; open, with paper standing in it, when `full`.
    Trash {
        /// Whether anything is in it.
        full: bool,
    },
    /// A file: a page with its corner folded and its kind's glyph on it.
    File(Glyph),
    /// A file its default app opens: the same page, that app's icon on it.
    Document(Box<AppIcon>),
    /// `initial` on a tile in [`HUES`]`[hue]`.
    Other {
        /// The name's first letter, in capitals.
        initial: String,
        /// The tile's color, stable for the app.
        hue: u8,
    },
}

impl AppIcon {
    /// The icon of a Start menu app: Hotseat's own app's, the app's own
    /// image, or its initial on a tile whose hue its id picks.
    #[must_use]
    pub fn for_app(app: &AppEntry) -> Self {
        Self::hotseat(&app.id)
            .or_else(|| app.icon.as_ref().map(|icon| Self::Image(Arc::clone(icon))))
            .unwrap_or_else(|| Self::other(&app.name, &app.id))
    }

    /// The icon of a window no Start menu app claims
    /// ([`crate::shell::WindowManager::window_icon`] asks the apps first):
    /// Hotseat's own app's by its `app_id`, or its app id's (falling back
    /// to its title's) initial on a tile whose hue the app id picks, or
    /// the title without one.
    #[must_use]
    pub fn for_window(app_id: &str, title: &str) -> Self {
        let key = if app_id.is_empty() { title } else { app_id };
        let label = app_id_label(app_id).unwrap_or(title);
        Self::hotseat(app_id).unwrap_or_else(|| Self::other(label, key))
    }

    /// Whether `id` names one of Hotseat's own built-in apps, ignoring case.
    #[must_use]
    pub fn is_hotseat(id: &str) -> bool {
        Self::hotseat(id).is_some()
    }

    /// The icon of Hotseat's own app known by `id`, ignoring case.
    fn hotseat(id: &str) -> Option<Self> {
        let is = |names: &[&str]| names.iter().any(|name| id.eq_ignore_ascii_case(name));
        if is(&["hotseat-files", "files"]) {
            Some(Self::Files)
        } else if is(&["hotseat-settings"]) {
            Some(Self::Settings)
        } else if is(&["foot", "footclient"]) {
            Some(Self::Terminal)
        } else if is(&[crate::mime::IMAGE_VIEWER]) {
            Some(Self::ImageViewer)
        } else if is(&[crate::mime::TEXT_EDITOR]) {
            Some(Self::TextEditor)
        } else if is(&[crate::monitor_app::APP_ID]) {
            Some(Self::ActivityMonitor)
        } else if is(&[crate::mime::PACKAGE_INSTALLER]) {
            Some(Self::PackageInstaller)
        } else if is(&[crate::mime::ARCHIVE_EXTRACTOR]) {
            Some(Self::ArchiveExtractor)
        } else {
            None
        }
    }

    fn other(name: &str, key: &str) -> Self {
        let hue = fnv1a(&key.to_lowercase()) % 6;
        let first = name
            .chars()
            .find(|c| c.is_alphanumeric())
            .or_else(|| name.chars().next());
        Self::Other {
            initial: first.into_iter().flat_map(char::to_uppercase).collect(),
            hue: u8::try_from(hue).unwrap_or(0),
        }
    }

    /// Draws the icon filling the square `rect`, on a light or `dark`
    /// surface, at `transform`'s whole-pixel scale and translation.
    pub fn draw(
        &self,
        pixmap: &mut Pixmap,
        labels: &mut LabelCache,
        rect: Rect,
        dark: bool,
        transform: Transform,
    ) {
        self.draw_faded(pixmap, labels, rect, (dark, 1.0), transform);
    }

    /// Draws the icon as [`AppIcon::draw`] does, at `opacity`: painted
    /// once for its size and surface, then copied from `labels`'
    /// [`IconCache`].
    pub fn draw_faded(
        &self,
        pixmap: &mut Pixmap,
        labels: &mut LabelCache,
        rect: Rect,
        (dark, opacity): (bool, f32),
        transform: Transform,
    ) {
        offscreen(pixmap, rect, transform, opacity, |width, height| {
            if let Some(icon) = labels.icons().get(self, (width, height), dark) {
                return Some(icon);
            }
            let mut icon = Pixmap::new(width, height)?;
            self.paint(&mut icon, labels, dark);
            Some(labels.icons().insert(self, (width, height), dark, icon))
        });
    }

    /// Paints the icon filling `pixmap`, a square.
    fn paint(&self, pixmap: &mut Pixmap, labels: &mut LabelCache, dark: bool) {
        let side = pixmap_width(pixmap);
        let screen = labels.scale();
        let scale = to_f32(side) / GRID;
        let grid = Transform::from_scale(scale, scale);
        // A stroke `width` grid units wide, but never thinner than
        // `MIN_STROKE` screen pixels.
        let thinnest = MIN_STROKE * to_f32(screen);
        let stroke = |width: f32| (width * scale).max(thinnest) / scale;
        let mut icon = Icon {
            pixmap,
            grid,
            pixel: 1.0 / scale,
            screen,
        };
        let scheme = usize::from(dark);
        match self {
            Self::Image(image) => {
                if let Some(fitted) = fit(image, side) {
                    let x = (side - pixmap_width(&fitted)) / 2;
                    let y = (side - pixmap_height(&fitted)) / 2;
                    draw::blit(icon.pixmap, &fitted, x, y);
                }
            }
            Self::Files => {
                // A folder: its back and tab, a sheet peeking out of it,
                // and its front, lit along its top edge. Its tab draws the
                // eye up, so it sits a little low to look centered beside
                // the other icons.
                icon.grid = icon.grid.pre_translate(0.0, FOLDER_DROP);
                let (top, bottom) = (6.0, 34.0);
                let back = |icon: &mut Icon<'_>, path| {
                    icon.gradient(path, FOLDER_BACK, (top, bottom));
                };
                back(&mut icon, round_rect(TILE_INSET, top, 14.5, 8.0, 2.5));
                back(&mut icon, round_rect(TILE_INSET, 9.0, 35.0, 25.0, 4.0));
                icon.fill(round_rect(6.0, 11.5, 28.0, 14.0, 1.5), FOLDER_SHEET);
                let front = |inset: f32| {
                    round_rect(
                        TILE_INSET + inset,
                        15.0 + inset,
                        35.0 - 2.0 * inset,
                        19.0 - 2.0 * inset,
                        4.0 - inset,
                    )
                };
                icon.gradient(front(0.0), FOLDER_FRONT, (15.0, bottom));
                let edge = (with_alpha(WHITE, 115), with_alpha(WHITE, 0));
                let pixel = icon.pixel;
                icon.stroke_lit(front(pixel / 2.0), edge, (15.0, 15.0 + 4.0 * pixel));
            }
            Self::Settings => {
                // A machined tile with a gear on it, around a recessed hub.
                let tile = SETTINGS_TILE[scheme];
                icon.tile(tile);
                let border = if dark {
                    with_alpha(WHITE, 26)
                } else {
                    ColorU8::from_rgba(0x0F, 0x17, 0x2A, 31)
                };
                icon.lit(border);
                icon.gradient(gear(), GEAR[scheme], (7.0, 33.0));
                icon.fill(PathBuilder::from_circle(20.0, 20.0, 4.25), tile.1);
                let shade = (
                    ColorU8::from_rgba(0, 0, 0, 72),
                    ColorU8::from_rgba(0, 0, 0, 0),
                );
                let pixel = icon.pixel;
                let hub = PathBuilder::from_circle(20.0, 20.0, 4.25 - pixel / 2.0);
                icon.stroke_lit(hub, shade, (15.75, 20.0));
            }
            Self::Terminal => {
                icon.tile(TERMINAL);
                icon.lit(with_alpha(WHITE, 61));
                let mut chevron = PathBuilder::new();
                chevron.move_to(12.0, 14.0);
                chevron.line_to(18.0, 20.0);
                chevron.line_to(12.0, 26.0);
                icon.stroke(chevron.finish(), stroke(3.0), TERMINAL_PROMPT);
                let cursor = round_rect(21.0, 24.5, 9.0, 3.0, 1.5);
                icon.fill(cursor, TERMINAL_CURSOR);
            }
            Self::Program => icon.program(),
            Self::ImageViewer => icon.picture(),
            Self::TextEditor => icon.editor(scheme, (stroke(2.0), stroke(4.5))),
            Self::ActivityMonitor => icon.monitor((stroke(1.0), stroke(2.25))),
            Self::PackageInstaller => icon.package(stroke(1.6)),
            Self::ArchiveExtractor => icon.archive(),
            Self::Trash { full } => icon.trash(*full, scheme, (stroke(1.75), stroke(0.9))),
            Self::File(kind) => {
                icon.page(scheme);
                icon.kind(*kind, scheme);
            }
            Self::Document(app) => {
                icon.page(scheme);
                icon.app(app, labels, dark);
            }
            Self::Other { initial, hue } => icon.initial(initial, *hue, labels),
        }
    }
}

/// `image` scaled to fit a `side` pixel square, its shape kept: halved
/// while it is at least twice too large, so no pixel is skipped, then
/// smoothly scaled the rest of the way.
#[must_use]
pub fn fit(image: &Pixmap, side: i32) -> Option<Pixmap> {
    let side = side.max(1);
    let mut image = Cow::Borrowed(image);
    while pixmap_width(&image).max(pixmap_height(&image)) >= 2 * side {
        let (width, height) = (image.width() / 2, image.height() / 2);
        image = Cow::Owned(draw::resample(
            &image,
            width,
            height,
            FilterQuality::Bilinear,
        )?);
    }
    let (width, height) = (pixmap_width(&image), pixmap_height(&image));
    let scale = to_f32(side) / to_f32(width.max(height).max(1));
    let scaled = |pixels: i32| u32::try_from(to_i32((to_f32(pixels) * scale).round())).ok();
    draw::resample(
        &image,
        scaled(width)?,
        scaled(height)?,
        FilterQuality::Bicubic,
    )
}

/// Which of the icons a window's app gives, each by its side, to show:
/// the smallest at least [`WINDOW_ICON_SIDE`], else the largest. None
/// larger than [`MAX_WINDOW_ICON_SIDE`] is chosen.
pub fn best_window_icon<T>(icons: impl IntoIterator<Item = (u32, T)>) -> Option<T> {
    icons
        .into_iter()
        .filter(|&(side, _)| (1..=MAX_WINDOW_ICON_SIDE).contains(&side))
        .min_by_key(|&(side, _)| (side < WINDOW_ICON_SIDE, side.abs_diff(WINDOW_ICON_SIDE)))
        .map(|(_, icon)| icon)
}

/// An icon of `width` by `height` pixels, each a `u32` of alpha, red,
/// green and blue from the high byte down, not premultiplied, as X11's
/// `_NET_WM_ICON` holds them: premultiplied, as pixmaps are. `None` when
/// `pixels` doesn't hold them all.
#[must_use]
pub fn argb_icon(width: u32, height: u32, pixels: &[u32]) -> Option<Pixmap> {
    let count = usize::try_from(u64::from(width) * u64::from(height)).ok()?;
    let data = pixels
        .get(..count)?
        .iter()
        .flat_map(|&argb| {
            let [alpha, red, green, blue] = argb.to_be_bytes();
            let color = ColorU8::from_rgba(red, green, blue, alpha).premultiply();
            [color.red(), color.green(), color.blue(), color.alpha()]
        })
        .collect();
    Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(width, height)?)
}

/// `image` made no larger than [`STORED_ICON`] on its longer side, to be
/// kept as an app's icon.
#[must_use]
pub fn shrink(image: Pixmap) -> Option<Pixmap> {
    if pixmap_width(&image).max(pixmap_height(&image)) <= STORED_ICON {
        Some(image)
    } else {
        fit(&image, STORED_ICON)
    }
}

/// Icons painted once at a size, on a light or dark surface, so a
/// redraw of the desktop, the taskbar, the Start menu or a file list only
/// copies them. Kept by a [`LabelCache`], which forgets them with its
/// labels when the scale or the font changes; bounded by
/// [`MAX_CACHED_ICONS`] and [`MAX_CACHED_ICON_BYTES`].
#[derive(Debug, Default)]
pub struct IconCache {
    icons: Vec<CachedIcon>,
    bytes: usize,
}

#[derive(Debug)]
struct CachedIcon {
    key: IconKey,
    size: (u32, u32),
    dark: bool,
    pixmap: Arc<Pixmap>,
}

/// An [`IconCache`] key that holds only weak references to [`AppIcon::Image`]
/// source pixmaps so reloading apps never pins replaced source images in
/// memory past their own lifetime.
#[derive(Debug)]
enum IconKey {
    Image(Weak<Pixmap>),
    Document(Box<Self>),
    Static(AppIcon),
}

impl IconKey {
    fn from_icon(icon: &AppIcon) -> Self {
        match icon {
            AppIcon::Image(image) => Self::Image(Arc::downgrade(image)),
            AppIcon::Document(app) => Self::Document(Box::new(Self::from_icon(app))),
            other => Self::Static(other.clone()),
        }
    }

    fn matches(&self, icon: &AppIcon) -> bool {
        match (self, icon) {
            (Self::Image(weak), AppIcon::Image(other)) => {
                weak.strong_count() > 0 && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(other))
            }
            (Self::Document(app), AppIcon::Document(other)) => app.matches(other),
            (Self::Static(kept), other) => kept == other,
            _ => false,
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Self::Image(weak) => weak.strong_count() > 0,
            Self::Document(app) => app.is_alive(),
            Self::Static(_) => true,
        }
    }
}

impl IconCache {
    /// `icon` as painted at `size` on a `dark` surface, if kept.
    fn get(&self, icon: &AppIcon, size: (u32, u32), dark: bool) -> Option<Arc<Pixmap>> {
        self.icons
            .iter()
            .find(|cached| cached.size == size && cached.dark == dark && cached.key.matches(icon))
            .map(|cached| Arc::clone(&cached.pixmap))
    }

    /// Keeps `pixmap`, `icon` painted at `size` on a `dark` surface,
    /// pruning dropped image sources and starting over when full, and
    /// returns it.
    fn insert(
        &mut self,
        icon: &AppIcon,
        size: (u32, u32),
        dark: bool,
        pixmap: Pixmap,
    ) -> Arc<Pixmap> {
        let pixmap = Arc::new(pixmap);
        let bytes = pixmap.data().len();
        if bytes > MAX_CACHED_ICON_BYTES {
            return pixmap;
        }
        self.prune_dead();
        if self.icons.len() >= MAX_CACHED_ICONS || self.bytes + bytes > MAX_CACHED_ICON_BYTES {
            self.clear();
        }
        self.bytes += bytes;
        self.icons.push(CachedIcon {
            key: IconKey::from_icon(icon),
            size,
            dark,
            pixmap: Arc::clone(&pixmap),
        });
        pixmap
    }

    /// Drops entries whose source [`AppIcon::Image`] is gone.
    fn prune_dead(&mut self) {
        let mut kept_bytes = 0;
        self.icons.retain(|cached| {
            let alive = cached.key.is_alive();
            if alive {
                kept_bytes += cached.pixmap.data().len();
            }
            alive
        });
        self.bytes = kept_bytes;
    }

    /// Forgets every icon.
    pub fn clear(&mut self) {
        self.icons = Vec::new();
        self.bytes = 0;
    }
}

/// Copies the layer `layer` gives for `rect`'s size at `transform`'s
/// whole-pixel scale onto `pixmap` at `rect` mapped by `transform`:
/// curves rasterized at one origin come out the same wherever they are
/// drawn, so a partial redraw matches a full one.
fn offscreen(
    pixmap: &mut Pixmap,
    rect: Rect,
    transform: Transform,
    opacity: f32,
    layer: impl FnOnce(u32, u32) -> Option<Arc<Pixmap>>,
) {
    let scale = to_i32(transform.sx.round()).max(1);
    let shown = rect.scale(scale);
    let (Ok(width), Ok(height)) = (u32::try_from(shown.width()), u32::try_from(shown.height()))
    else {
        return;
    };
    let Some(layer) = layer(width, height) else {
        return;
    };
    let x = shown.x() + to_i32(transform.tx);
    let y = shown.y() + to_i32(transform.ty);
    draw::blit_faded(pixmap, &layer, (x, y), opacity);
}

/// Paths drawn on an icon's grid.
struct Icon<'a> {
    pixmap: &'a mut Pixmap,
    grid: Transform,
    /// One pixel, in grid units.
    pixel: f32,
    /// The screen's scale, which keeps a glyph's screen size.
    screen: i32,
}

impl Icon<'_> {
    fn fill(&mut self, path: Option<Path>, color: ColorU8) {
        if let Some(path) = path {
            draw::fill_path(self.pixmap, &path, color, self.grid);
        }
    }

    /// Fills `path` from `colors.0` at `span.0` down to `colors.1` at
    /// `span.1`, in grid units.
    fn gradient(&mut self, path: Option<Path>, colors: (ColorU8, ColorU8), span: (f32, f32)) {
        if let Some(path) = path
            && let Some(shader) = draw::vertical_gradient(span.0, span.1, colors.0, colors.1)
        {
            draw::paint_path(self.pixmap, &path, shader, None, self.grid);
        }
    }

    /// Strokes `path` one pixel wide, from `colors.0` at `span.0` down to
    /// `colors.1` at `span.1`, in grid units.
    fn stroke_lit(&mut self, path: Option<Path>, colors: (ColorU8, ColorU8), span: (f32, f32)) {
        if let Some(path) = path
            && let Some(shader) = draw::vertical_gradient(span.0, span.1, colors.0, colors.1)
        {
            draw::paint_path(self.pixmap, &path, shader, Some(self.pixel), self.grid);
        }
    }

    /// The app tile, lit from `colors.0` at its top to `colors.1` at its
    /// foot.
    fn tile(&mut self, colors: (ColorU8, ColorU8)) {
        self.gradient(tile(0.0), colors, (TILE_INSET, GRID - TILE_INSET));
    }

    /// The tile's edge, its outermost pixel: `ring` all around, a specular
    /// rim over it along the top, and a little depth along the foot.
    fn lit(&mut self, ring: ColorU8) {
        let edge = tile(self.pixel / 2.0);
        self.rim(edge, ring, (TILE_INSET, GRID - TILE_INSET));
    }

    /// Strokes `edge` one pixel wide in `ring`, a specular rim over it
    /// along its top at `span.0` and a little depth along its foot at
    /// `span.1`.
    fn rim(&mut self, edge: Option<Path>, ring: ColorU8, span: (f32, f32)) {
        if let Some(path) = &edge {
            draw::stroke_path(self.pixmap, path, self.pixel, ring, self.grid);
        }
        let light = draw::vertical_ramp(
            span.0,
            span.1,
            &[
                (0.0, with_alpha(WHITE, 89)),
                (0.35, with_alpha(WHITE, 0)),
                (0.7, ColorU8::from_rgba(0, 0, 0, 0)),
                (1.0, ColorU8::from_rgba(0, 0, 0, 41)),
            ],
        );
        if let (Some(path), Some(light)) = (edge, light) {
            draw::paint_path(self.pixmap, &path, light, Some(self.pixel), self.grid);
        }
    }

    /// A file's page, lifted off what is under it by a soft shadow, lit
    /// along its top and edged with a hairline, its top-right corner
    /// folded, in the `scheme`.
    fn page(&mut self, scheme: usize) {
        let (left, top) = PAGE_INSET;
        let (right, bottom) = (GRID - PAGE_INSET.0, GRID - PAGE_INSET.1);
        let page = |inset: f32, drop: f32| {
            draw::rounded_path(
                (left + inset, top + inset + drop),
                (right - inset, bottom - inset + drop),
                [PAGE_RADIUS - inset; 4],
            )
        };
        let pixel = self.pixel;
        self.fill(page(-pixel / 2.0, 1.5 * pixel), with_alpha(BLACK, 22));
        self.fill(page(0.0, pixel), with_alpha(BLACK, 48));
        self.gradient(page(0.0, 0.0), PAPER[scheme], (top, bottom));
        if let Some(edge) = page(pixel / 2.0, 0.0) {
            draw::stroke_path(self.pixmap, &edge, pixel, PAGE_EDGE[scheme], self.grid);
        }
        let rim = (with_alpha(WHITE, 72), with_alpha(WHITE, 0));
        self.stroke_lit(page(pixel / 2.0, 0.0), rim, (top, top + 4.0 * pixel));
        let mut corner = PathBuilder::new();
        corner.move_to(right - PAGE_FOLD, top);
        corner.line_to(right - PAGE_FOLD, top + PAGE_FOLD - 2.0);
        corner.quad_to(
            right - PAGE_FOLD,
            top + PAGE_FOLD,
            right - PAGE_FOLD + 2.0,
            top + PAGE_FOLD,
        );
        corner.line_to(right, top + PAGE_FOLD);
        corner.close();
        self.fill(corner.finish(), PAGE_FOLD_FILL[scheme]);
    }

    /// Image Viewer's picture: two rounded peaks, the far one paler, under
    /// a warm sun, on the sky.
    fn picture(&mut self) {
        self.tile(PICTURE_SKY);
        self.lit(with_alpha(WHITE, 51));
        self.gradient(
            PathBuilder::from_circle(27.5, 13.0, 4.0),
            PICTURE_SUN,
            (9.0, 17.0),
        );
        let far = [(7.0, 31.0), (16.5, 16.5), (26.0, 31.0)];
        self.fill(rounded_polygon((0.0, 0.0), &far, 2.5), PICTURE_FAR);
        let near = [(14.0, 31.0), (24.0, 19.5), (34.0, 31.0)];
        self.gradient(
            rounded_polygon((0.0, 0.0), &near, 2.5),
            PICTURE_NEAR,
            (19.5, 31.0),
        );
    }

    /// Text Editor's page of text on a light tile, in the `scheme`, its
    /// lines `text` wide and a pen `pen` wide writing across its foot.
    fn editor(&mut self, scheme: usize, (text, pen): (f32, f32)) {
        self.tile(EDITOR_TILE[scheme]);
        self.lit(if scheme == 1 {
            with_alpha(WHITE, 26)
        } else {
            ColorU8::from_rgba(0x0F, 0x17, 0x2A, 31)
        });
        for (y, length) in [(11.5, 20.0), (16.5, 16.0), (21.5, 13.0), (26.5, 8.0)] {
            let mut line = PathBuilder::new();
            line.move_to(10.0, y);
            line.line_to(10.0 + length, y);
            self.stroke(line.finish(), text, EDITOR_TEXT[scheme]);
        }
        let mut body = PathBuilder::new();
        body.move_to(31.5, 17.5);
        body.line_to(24.5, 24.5);
        self.stroke(body.finish(), pen, EDITOR_PEN[scheme]);
        let nib = [(21.6, 24.1), (24.9, 27.4), (19.0, 30.0)];
        self.fill(rounded_polygon((0.0, 0.0), &nib, 0.6), EDITOR_NIB[scheme]);
    }

    /// Activity Monitor's pulse, `pulse` wide, running along a faint
    /// baseline, `baseline` wide, on charcoal.
    fn monitor(&mut self, (baseline, pulse): (f32, f32)) {
        self.tile(TERMINAL);
        self.lit(with_alpha(WHITE, 61));
        let mut line = PathBuilder::new();
        line.move_to(8.5, 21.0);
        line.line_to(31.5, 21.0);
        self.stroke(line.finish(), baseline, MONITOR_BASELINE);
        let mut beat = PathBuilder::new();
        beat.move_to(8.5, 21.0);
        for (x, y) in [
            (14.0, 21.0),
            (16.5, 16.0),
            (19.5, 28.0),
            (23.0, 11.5),
            (26.0, 21.0),
            (31.5, 21.0),
        ] {
            beat.line_to(x, y);
        }
        self.stroke(beat.finish(), pulse, MONITOR_PULSE);
    }

    /// Package Installer's isometric parcel box on a cobalt tile.
    fn package(&mut self, tape: f32) {
        self.tile(PACKAGE_TILE);
        self.lit(with_alpha(WHITE, 61));
        let poly = |pts: &[(f32, f32)]| {
            let mut pb = PathBuilder::new();
            pb.move_to(pts[0].0, pts[0].1);
            for &(x, y) in &pts[1..] {
                pb.line_to(x, y);
            }
            pb.close();
            pb.finish()
        };
        self.fill(
            poly(&[(20.0, 9.5), (30.5, 14.75), (20.0, 20.0), (9.5, 14.75)]),
            with_alpha(WHITE, 238),
        );
        self.fill(
            poly(&[(9.5, 14.75), (20.0, 20.0), (20.0, 31.0), (9.5, 25.75)]),
            with_alpha(WHITE, 196),
        );
        self.fill(
            poly(&[(20.0, 20.0), (30.5, 14.75), (30.5, 25.75), (20.0, 31.0)]),
            with_alpha(WHITE, 148),
        );
        let mut seam = PathBuilder::new();
        seam.move_to(14.75, 12.1);
        seam.line_to(25.25, 17.4);
        self.stroke(seam.finish(), tape, PACKAGE_TAPE);
    }

    /// Archive Extractor's zipper track and pull tab on a warm amber tile.
    fn archive(&mut self) {
        self.tile(ARCHIVE_TILE);
        self.lit(with_alpha(WHITE, 61));
        self.fill(round_rect(17.5, 4.0, 5.0, 20.0, 2.5), ARCHIVE_CHANNEL);
        for (i, y) in [6.5, 10.0, 13.5, 17.0, 20.5].into_iter().enumerate() {
            let x = if i % 2 == 0 { 16.5 } else { 19.7 };
            self.fill(round_rect(x, y, 3.8, 2.2, 0.9), with_alpha(WHITE, 238));
        }
        self.fill(round_rect(16.0, 23.0, 8.0, 10.5, 3.0), WHITE);
        self.fill(round_rect(18.2, 27.3, 3.6, 3.8, 1.4), ARCHIVE_TILE.1);
    }

    /// A bin of frosted metal under its lid, both lit from above, ribbed
    /// down its sides; when `full`, its lid is off and two folded sheets
    /// of paper stand out of its mouth, behind its rim. The handle is
    /// `handle` wide and the ribs `rib`.
    fn trash(&mut self, full: bool, scheme: usize, (handle, rib): (f32, f32)) {
        let pixel = self.pixel;
        if full {
            // Its dark mouth, then the paper standing in it.
            let base = self.grid;
            let mouth = BIN[scheme][2].1;
            self.fill(round_rect(10.0, 10.0, 20.0, 4.0, 2.0), mouth);
            for (center, angle) in [((16.5, 9.0), -8.0), ((23.5, 8.0), 10.0)] {
                self.grid = base.pre_concat(Transform::from_rotate_at(angle, center.0, center.1));
                let sheet = rounded_polygon(center, &PAGE, 1.25);
                self.gradient(sheet.clone(), BIN_PAPER[scheme], (center.1 - 6.75, 12.0));
                if let Some(sheet) = &sheet {
                    draw::stroke_path(self.pixmap, sheet, pixel, PAGE_EDGE[0], self.grid);
                }
                let fold = [(1.25, -6.75), (5.25, -2.75), (1.25, -2.75)];
                self.fill(rounded_polygon(center, &fold, 0.75), BIN_PAPER_FOLD[scheme]);
                for (y, width) in [(-1.25, 6.0), (1.25, 4.5)] {
                    let line = round_rect(center.0 - 3.0, center.1 + y, width, 0.9, 0.45);
                    self.fill(line, BIN_PAPER_FOLD[scheme]);
                }
            }
            self.grid = base;
        }
        let (top, foot) = (12.0, 36.5);
        let corners = [(9.5, top), (30.5, top), (28.0, foot), (12.0, foot)];
        let bin = |inset: f32, drop: f32| {
            let shrunk = [
                (inset, inset),
                (-inset, inset),
                (-inset, -inset),
                (inset, -inset),
            ];
            let mut points = corners;
            for ((x, y), (dx, dy)) in points.iter_mut().zip(shrunk) {
                *x += dx;
                *y += dy + drop;
            }
            rounded_polygon((0.0, 0.0), &points, 3.0 - inset)
        };
        self.fill(bin(0.0, pixel), with_alpha(BLACK, 40));
        if let (Some(body), Some(metal)) =
            (bin(0.0, 0.0), draw::vertical_ramp(top, foot, &BIN[scheme]))
        {
            draw::paint_path(self.pixmap, &body, metal, None, self.grid);
        }
        // Where `share` of the way across the bin is at `y`, as it tapers.
        let across = |share: f32, y: f32| {
            let along = (y - top) / (foot - top);
            let left = corners[0].0 + (corners[3].0 - corners[0].0) * along;
            let right = corners[1].0 + (corners[2].0 - corners[1].0) * along;
            left + (right - left) * share
        };
        // A frosted sheen down its left, fading toward its foot.
        let sheen = [
            (across(0.06, top + 3.0), top + 3.0),
            (across(0.2, top + 3.0), top + 3.0),
            (across(0.2, foot - 3.0), foot - 3.0),
            (across(0.06, foot - 3.0), foot - 3.0),
        ];
        let frost = (with_alpha(WHITE, 72), with_alpha(WHITE, 0));
        self.gradient(rounded_polygon((0.0, 0.0), &sheen, 1.0), frost, (top, foot));
        // The ribs, a groove and a glint beside it, following the taper.
        let (groove, glint) = BIN_RIB[scheme];
        for share in [0.27, 0.5, 0.73] {
            for (offset, color) in [(0.0, groove), (rib, glint)] {
                let mut line = PathBuilder::new();
                line.move_to(across(share, 17.5) + offset, 17.5);
                line.line_to(across(share, 32.0) + offset, 32.0);
                self.stroke(line.finish(), rib, color);
            }
        }
        self.rim(bin(pixel / 2.0, 0.0), BIN_EDGE[scheme], (top, foot));
        if full {
            // The rim round its mouth, over the paper's feet.
            self.bin_bar((8.5, 10.5), (23.0, 3.0), scheme);
        } else {
            // The lid's shade on the bin just under it, the handle, and
            // the lid over the handle's feet.
            let shade = (with_alpha(BLACK, 56), with_alpha(BLACK, 0));
            self.gradient(round_rect(10.0, 13.0, 20.0, 2.5, 1.0), shade, (13.0, 15.5));
            let mut grip = PathBuilder::new();
            grip.move_to(16.0, 10.0);
            grip.line_to(16.0, 8.0);
            grip.quad_to(16.0, 6.5, 17.5, 6.5);
            grip.line_to(22.5, 6.5);
            grip.quad_to(24.0, 6.5, 24.0, 8.0);
            grip.line_to(24.0, 10.0);
            self.stroke(grip.finish(), handle, BIN_HANDLE[scheme]);
            self.bin_bar((7.0, 9.0), (26.0, 4.5), scheme);
        }
    }

    /// A bar of the bin's lid metal, its corners fully round, from
    /// `(left, top)` and `(width, height)` across, lit from above and
    /// edged with the bin's hairline in the `scheme`.
    fn bin_bar(&mut self, (left, top): (f32, f32), (width, height): (f32, f32), scheme: usize) {
        let bar = |inset: f32| {
            let (width, height) = (width - 2.0 * inset, height - 2.0 * inset);
            round_rect(left + inset, top + inset, width, height, height / 2.0)
        };
        let span = (top, top + height);
        self.gradient(bar(0.0), BIN_LID[scheme], span);
        let pixel = self.pixel;
        self.rim(bar(pixel / 2.0), BIN_EDGE[scheme], span);
    }

    /// `kind`'s glyph on the page, in its color in the `scheme`, a little
    /// below the page's middle.
    fn kind(&mut self, kind: Glyph, scheme: usize) {
        let tint = match kind {
            Glyph::Image => IMAGE_TINT[scheme],
            Glyph::Pdf => PDF_TINT[scheme],
            Glyph::Text => TEXT_TINT[scheme],
            Glyph::Code => CODE_TINT[scheme],
            Glyph::Archive => ARCHIVE_TINT[scheme],
            _ => PAGE_MUTED[scheme],
        };
        let side = pixmap_width(self.pixmap);
        let center_y = f32::midpoint(PAGE_INSET.1, GRID - PAGE_INSET.1) + PAGE_GLYPH_DROP;
        let center = (side / 2, to_i32((center_y / self.pixel).round()));
        glyph_at(self.pixmap, kind, center, tint, self.screen);
    }

    /// An executable program: a steel-slate tile holding a crisp mini
    /// application window, distinct from Terminal's prompt.
    fn program(&mut self) {
        self.tile(PROGRAM_TILE);
        self.lit(with_alpha(WHITE, 64));
        // Soft drop shadow behind the mini window so it lifts off the tile.
        self.fill(
            round_rect(9.0, 11.75, 22.0, 19.0, 3.25),
            with_alpha(BLACK, 48),
        );
        self.gradient(
            round_rect(9.0, 10.5, 22.0, 19.0, 3.25),
            PROGRAM_WINDOW,
            (10.5, 29.5),
        );
        self.gradient(
            draw::rounded_path((9.0, 10.5), (31.0, 16.5), [3.25, 3.25, 0.0, 0.0]),
            PROGRAM_BAR,
            (10.5, 16.5),
        );
        self.fill(
            round_rect(9.0, 16.25, 22.0, 0.75, 0.0),
            with_alpha(BLACK, 24),
        );
        for cx in [12.5, 15.5, 18.5] {
            self.fill(PathBuilder::from_circle(cx, 13.5, 0.9), PROGRAM_DOT);
        }
    }

    /// `initial` on a tile of its `hue`, in a style for the icon's size on
    /// the screen, optically centered by its ink bounds so side bearings
    /// and descender room never pull the letter off center.
    fn initial(&mut self, initial: &str, hue: u8, labels: &mut LabelCache) {
        let hue = HUES.get(usize::from(hue)).copied().unwrap_or(HUES[0]);
        self.tile((mix(hue, WHITE, SHEEN.0), mix(hue, BLACK, SHEEN.1)));
        self.lit(with_alpha(WHITE, 0));
        let side = pixmap_width(self.pixmap);
        let logical = side / self.screen.max(1);
        let style = if logical >= 36 {
            HERO
        } else if logical >= 24 {
            HEADING
        } else {
            BADGE
        };
        if let Some(label) = labels.get(initial, style, WHITE, logical) {
            let center = to_f32(side) / 2.0;
            let (x, y) = if let Some((ink_x, ink_y)) = label.ink_center() {
                (
                    to_i32((center - ink_x).round()),
                    to_i32((center - ink_y).round()),
                )
            } else {
                let pixmap = label.pixmap();
                (
                    (side - pixmap_width(pixmap)) / 2,
                    (side - pixmap_height(pixmap)) / 2,
                )
            };
            draw::blit(self.pixmap, label.pixmap(), x, y);
        }
    }

    /// `app`'s icon alone in the page's body, under its folded corner, on
    /// whole pixels so it stays crisp.
    fn app(&mut self, app: &AppIcon, labels: &mut LabelCache, dark: bool) {
        let pixels = |units: f32| to_i32((units / self.pixel).round());
        let side = pixels(DOCUMENT_APP_SIDE).max(1);
        let Some(mut layer) = u32::try_from(side)
            .ok()
            .and_then(|side| Pixmap::new(side, side))
        else {
            return;
        };
        app.paint(&mut layer, labels, dark);
        let (x, y) = DOCUMENT_APP_CENTER;
        let half = DOCUMENT_APP_SIDE / 2.0;
        draw::blit(self.pixmap, &layer, pixels(x - half), pixels(y - half));
    }

    /// Strokes `path` `width` grid units wide, with round caps and joins.
    fn stroke(&mut self, path: Option<Path>, width: f32, color: ColorU8) {
        if let Some(path) = path {
            let stroke = Stroke {
                width,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            let paint = draw::solid(color);
            self.pixmap
                .stroke_path(&path, &paint, &stroke, self.grid, None);
        }
    }
}

fn round_rect(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Option<Path> {
    draw::rounded_path((x, y), (x + width, y + height), [radius; 4])
}

/// The app tile's squircle, shrunk by `inset` grid units.
fn tile(inset: f32) -> Option<Path> {
    let (from, to) = (TILE_INSET + inset, GRID - TILE_INSET - inset);
    draw::rounded_path((from, from), (to, to), [TILE_RADIUS - inset; 4])
}

/// A gear of eight teeth, solid: its hub is drawn over it.
fn gear() -> Option<Path> {
    let mut path = PathBuilder::new();
    let point = |radius: f32, degrees: f32| {
        let angle = degrees.to_radians();
        (20.0 + radius * angle.cos(), 20.0 + radius * angle.sin())
    };
    for tooth in 0_u8..8 {
        let at = f32::from(tooth) * 45.0 + 22.5;
        for (index, (radius, offset)) in [(9.75, -12.0), (12.75, -8.0), (12.75, 8.0), (9.75, 12.0)]
            .into_iter()
            .enumerate()
        {
            let (x, y) = point(radius, at + offset);
            if tooth == 0 && index == 0 {
                path.move_to(x, y);
            } else {
                path.line_to(x, y);
            }
        }
    }
    path.close();
    path.finish()
}

/// The human-readable name segment of a Wayland/X11 `app_id`: strips an
/// optional `.desktop` suffix and takes the last `.`-separated segment
/// containing an alphanumeric character (so `org.example.Reader` yields
/// `"Reader"` rather than `"org"`). `None` when `app_id` has none.
fn app_id_label(app_id: &str) -> Option<&str> {
    let stripped = app_id.strip_suffix(".desktop").unwrap_or(app_id).trim();
    stripped
        .rsplit('.')
        .find(|part| part.chars().any(char::is_alphanumeric))
}

/// The 32-bit FNV-1a hash of `text`: a stable pick for an app's hue.
fn fnv1a(text: &str) -> u32 {
    text.bytes().fold(0x811C_9DC5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// The launcher's glyph: a 3 by 3 grid of dots 2.8 pixels across, 5
/// pixels apart, centered exactly in `button`, so its margins are equal
/// on every side.
pub fn launcher_glyph(pixmap: &mut Pixmap, button: Rect, color: ColorU8, t: Transform) {
    let middle = (to_f32(button.width()) / 2.0, to_f32(button.height()) / 2.0);
    let scale = t.sx.round().max(1.0);
    offscreen(pixmap, button, t, 1.0, |width, height| {
        let mut layer = Pixmap::new(width, height)?;
        for row in [-5.0, 0.0, 5.0] {
            for column in [-5.0, 0.0, 5.0] {
                let center = (middle.0 + column, middle.1 + row);
                let at = Transform::from_scale(scale, scale);
                draw::fill_circle(&mut layer, center, 1.4, color, at);
            }
        }
        Some(Arc::new(layer))
    });
}

/// A line glyph: 16 pixels in 1.5 pixel strokes, or, for the small ones
/// that lead a control's label, 14 pixels in 1.25 pixel strokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    /// A magnifier.
    Search,
    /// A circle, half filled: light and dark.
    Appearance,
    /// A monitor on a stand.
    Desktop,
    /// An `i` in a circle.
    About,
    /// A picture: a frame with a hill and the sun.
    Image,
    /// A small sun: light.
    Sun,
    /// A small crescent moon: dark.
    Moon,
    /// A folder, tinted inside.
    Folder,
    /// A folder's outline with a plus in it.
    NewFolder,
    /// A page with its corner folded.
    File,
    /// A page of text.
    Text,
    /// A page of code: `<` and `>`.
    Code,
    /// A page with a filled band: a document to print.
    Pdf,
    /// A page with a zipper and its pull.
    Archive,
    /// A house.
    Home,
    /// A page of text before another: the Documents folder.
    Documents,
    /// An arrow down into a tray.
    Download,
    /// An arrow up: the folder above.
    Up,
    /// A chevron pointing its way.
    Chevron(Direction),
    /// A small chevron, as between breadcrumbs or beside a sorted column.
    SmallChevron(Direction),
    /// An eye: what is hidden, shown.
    Eye,
    /// A cross.
    Close,
    /// A bin under its lid.
    Trash,
    /// Four rounded tiles: the apps installed.
    Apps,
    /// A speaker with a cross: no sound.
    VolumeMuted,
    /// A speaker with one wave: quiet.
    VolumeLow,
    /// A speaker with two waves: loud.
    VolumeHigh,
    /// A viewfinder's corners round a shutter dot: a screenshot.
    Screenshot,
    /// A gear: settings.
    Settings,
    /// A pulse line: the system's activity.
    Activity,
    /// A tick: done.
    Check,
    /// A small `i`: a note.
    Info,
    /// An exclamation mark: something failed.
    Alert,
}

/// The way a chevron points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Back, or to the left.
    Left,
    /// Forward, or to the right.
    Right,
    /// Up: ascending.
    Up,
    /// Down: descending.
    Down,
}

impl Direction {
    /// `point`, drawn pointing right, turned to point this way.
    const fn turn(self, (x, y): (f32, f32)) -> (f32, f32) {
        match self {
            Self::Right => (x, y),
            Self::Left => (-x, y),
            Self::Down => (y, x),
            Self::Up => (y, -x),
        }
    }
}

/// The 16 pixel glyphs' stroke.
const STROKE: f32 = 1.5;
/// A page's outline, its top-right corner cut.
const PAGE: [(f32, f32); 5] = [
    (-5.25, -6.75),
    (1.25, -6.75),
    (5.25, -2.75),
    (5.25, 6.75),
    (-5.25, 6.75),
];

/// Draws `kind` centered at `center`, in screen pixels of a pixmap at
/// `scale`.
pub fn glyph(pixmap: &mut Pixmap, kind: Glyph, center: (i32, i32), color: ColorU8, scale: i32) {
    let scale = scale.max(1);
    glyph_at(
        pixmap,
        kind,
        (center.0 * scale, center.1 * scale),
        color,
        scale,
    );
}

/// Draws `kind` at `scale`, centered at `center` in the pixmap's own
/// pixels.
fn glyph_at(pixmap: &mut Pixmap, kind: Glyph, center: (i32, i32), color: ColorU8, scale: i32) {
    let scale = scale.max(1);
    let side = GLYPH_LAYER * scale;
    let layer = Rect::new_clamped(center.0 - side / 2, center.1 - side / 2, side, side);
    let Some(mut drawn) = u32::try_from(side)
        .ok()
        .and_then(|side| Pixmap::new(side, side))
    else {
        return;
    };
    let half = GLYPH_LAYER / 2;
    let at = Transform::from_scale(to_f32(scale), to_f32(scale));
    paint_glyph(&mut drawn, kind, (half, half), color, at);
    draw::blit(pixmap, &drawn, layer.x(), layer.y());
}

fn paint_glyph(pixmap: &mut Pixmap, kind: Glyph, center: (i32, i32), color: ColorU8, t: Transform) {
    let (x, y) = (to_f32(center.0), to_f32(center.1));
    match kind {
        Glyph::Search => {
            draw::stroke_circle(pixmap, (x - 1.0, y - 1.0), 4.85, STROKE, color, t);
            lines(
                pixmap,
                (x, y),
                &[&[(2.55, 2.55), (5.75, 5.75)]],
                STROKE,
                color,
                t,
            );
        }
        Glyph::Appearance => appearance_glyph(pixmap, (x, y), color, t),
        Glyph::Desktop => {
            if let Some(screen) =
                draw::rounded_path((x - 6.5, y - 5.75), (x + 6.5, y + 2.75), [2.25; 4])
            {
                stroke_round(pixmap, &screen, STROKE, color, t);
            }
            let stand: [&[(f32, f32)]; 2] =
                [&[(0.0, 2.75), (0.0, 5.75)], &[(-3.25, 5.75), (3.25, 5.75)]];
            lines(pixmap, (x, y), &stand, STROKE, color, t);
        }
        Glyph::About => {
            draw::stroke_circle(pixmap, (x, y), 6.5, STROKE, color, t);
            draw::fill_circle(pixmap, (x, y - 3.0), 1.0, color, t);
            lines(
                pixmap,
                (x, y),
                &[&[(0.0, -0.5), (0.0, 3.5)]],
                STROKE,
                color,
                t,
            );
        }
        Glyph::Image => image_glyph(pixmap, (x, y), color, t),
        Glyph::Sun => sun_glyph(pixmap, (x, y), color, t),
        Glyph::Moon => {
            if let Some(path) = moon_path((x, y)) {
                draw::stroke_path(pixmap, &path, SMALL_STROKE, color, t);
            }
        }
        Glyph::Folder
        | Glyph::NewFolder
        | Glyph::File
        | Glyph::Text
        | Glyph::Code
        | Glyph::Pdf
        | Glyph::Archive
        | Glyph::Home
        | Glyph::Documents
        | Glyph::Download
        | Glyph::Up
        | Glyph::Chevron(_)
        | Glyph::SmallChevron(_)
        | Glyph::Eye
        | Glyph::Close
        | Glyph::Trash => paint_line_glyph(pixmap, kind, (x, y), color, t),
        Glyph::Apps => apps_glyph(pixmap, (x, y), color, t),
        Glyph::VolumeMuted | Glyph::VolumeLow | Glyph::VolumeHigh => {
            volume_glyph(pixmap, kind, (x, y), color, t);
        }
        Glyph::Screenshot => screenshot_glyph(pixmap, (x, y), color, t),
        Glyph::Settings => gear_glyph(pixmap, (x, y), color, t),
        Glyph::Activity => {
            let pulse = [
                (-6.75, 0.5),
                (-3.5, 0.5),
                (-1.5, -4.75),
                (1.5, 5.25),
                (3.5, 0.5),
                (6.75, 0.5),
            ];
            lines(pixmap, (x, y), &[&pulse], STROKE, color, t);
        }
        Glyph::Check => {
            let tick = [(-3.75, 0.25), (-1.0, 3.0), (4.0, -2.75)];
            lines(pixmap, (x, y), &[&tick], STROKE + 0.25, color, t);
        }
        Glyph::Info => {
            draw::fill_circle(pixmap, (x, y - 3.75), 1.125, color, t);
            let stem: [(f32, f32); 2] = [(0.0, -0.75), (0.0, 4.0)];
            lines(pixmap, (x, y), &[&stem], STROKE + 0.25, color, t);
        }
        Glyph::Alert => {
            let stem: [(f32, f32); 2] = [(0.0, -4.25), (0.0, 1.0)];
            lines(pixmap, (x, y), &[&stem], STROKE + 0.25, color, t);
            draw::fill_circle(pixmap, (x, y + 4.0), 1.125, color, t);
        }
    }
}

/// A ring, its left half filled: light and dark side by side.
fn appearance_glyph(pixmap: &mut Pixmap, (x, y): (f32, f32), color: ColorU8, t: Transform) {
    draw::stroke_circle(pixmap, (x, y), 6.5, STROKE, color, t);
    let mut half = PathBuilder::new();
    half.move_to(x, y - 6.5);
    half.cubic_to(x - 3.6, y - 6.5, x - 6.5, y - 3.6, x - 6.5, y);
    half.cubic_to(x - 6.5, y + 3.6, x - 3.6, y + 6.5, x, y + 6.5);
    half.close();
    if let Some(path) = half.finish() {
        draw::fill_path(pixmap, &path, color, t);
    }
}

/// A small disc ringed by eight short rays.
fn sun_glyph(pixmap: &mut Pixmap, (x, y): (f32, f32), color: ColorU8, t: Transform) {
    draw::stroke_circle(pixmap, (x, y), 2.75, SMALL_STROKE, color, t);
    for step in 0_u8..8 {
        let angle = f32::from(step) * std::f32::consts::FRAC_PI_4;
        let (sin, cos) = angle.sin_cos();
        let ray = [
            (x + 5.0 * cos, y + 5.0 * sin),
            (x + 6.5 * cos, y + 6.5 * sin),
        ];
        draw::line(pixmap, ray, SMALL_STROKE, color, t);
    }
}

/// A gear of eight rounded teeth round a hub.
fn gear_glyph(pixmap: &mut Pixmap, center: (f32, f32), color: ColorU8, t: Transform) {
    let (outer, inner) = (6.75, 4.75);
    let polar = |radius: f32, degrees: f32| {
        let (sin, cos) = degrees.to_radians().sin_cos();
        (radius * cos, radius * sin)
    };
    let teeth: Vec<(f32, f32)> = (0_u8..8)
        .flat_map(|tooth| {
            let middle = f32::from(tooth) * 45.0;
            [
                polar(inner, middle - 15.0),
                polar(outer, middle - 9.0),
                polar(outer, middle + 9.0),
                polar(inner, middle + 15.0),
            ]
        })
        .collect();
    if let Some(gear) = rounded_polygon(center, &teeth, 0.75) {
        stroke_round(pixmap, &gear, STROKE, color, t);
    }
    draw::stroke_circle(pixmap, center, 2.25, STROKE, color, t);
}

/// A frame's four corners around a dot, a region taken.
fn screenshot_glyph(pixmap: &mut Pixmap, center: (f32, f32), color: ColorU8, t: Transform) {
    // Each corner's two arms, meeting softly.
    let (half_width, half_height, arm) = (6.5, 5.5, 3.25);
    for (side, end) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        let corner = [
            (side * half_width, end * (half_height - arm)),
            (side * half_width, end * half_height),
            (side * (half_width - arm), end * half_height),
        ];
        lines(pixmap, center, &[&corner], STROKE, color, t);
    }
    draw::fill_circle(pixmap, center, 1.75, color, t);
}

/// A speaker's cone, and by `kind` a cross beside it, or one or two waves.
fn volume_glyph(
    pixmap: &mut Pixmap,
    kind: Glyph,
    (x, y): (f32, f32),
    color: ColorU8,
    t: Transform,
) {
    // Shifted left so the cone and what is beside it center together.
    let x = x - 1.0;
    let cone = [
        (-5.5, -2.25),
        (-3.0, -2.25),
        (0.5, -5.5),
        (0.5, 5.5),
        (-3.0, 2.25),
        (-5.5, 2.25),
    ];
    if let Some(cone) = rounded_polygon((x, y), &cone, 1.0) {
        stroke_round(pixmap, &cone, STROKE, color, t);
    }
    let waves: &[f32] = match kind {
        Glyph::VolumeLow => &[3.5],
        Glyph::VolumeHigh => &[3.5, 6.75],
        _ => {
            let cross: [&[(f32, f32)]; 2] = [
                &[(3.25, -2.25), (7.75, 2.25)],
                &[(7.75, -2.25), (3.25, 2.25)],
            ];
            lines(pixmap, (x, y), &cross, STROKE, color, t);
            &[]
        }
    };
    for &radius in waves {
        let mut wave = PathBuilder::new();
        for step in 0_u8..=12 {
            let angle = (-48.0 + 8.0 * f32::from(step)).to_radians();
            let point = (x + 0.75 + radius * angle.cos(), y + radius * angle.sin());
            if step == 0 {
                wave.move_to(point.0, point.1);
            } else {
                wave.line_to(point.0, point.1);
            }
        }
        if let Some(wave) = wave.finish() {
            stroke_round(pixmap, &wave, STROKE, color, t);
        }
    }
}

/// Paints one of the glyphs drawn as round-capped lines through points
/// around `center`.
fn paint_line_glyph(
    pixmap: &mut Pixmap,
    kind: Glyph,
    (x, y): (f32, f32),
    color: ColorU8,
    t: Transform,
) {
    match kind {
        Glyph::Folder => {
            if let Some(folder) = folder_path((x, y)) {
                let tint = with_alpha(color, color.alpha() / 6);
                draw::fill_path(pixmap, &folder, tint, t);
                stroke_round(pixmap, &folder, STROKE, color, t);
            }
        }
        Glyph::NewFolder => {
            if let Some(folder) = folder_path((x, y)) {
                stroke_round(pixmap, &folder, STROKE, color, t);
            }
            // Centered optically on the folder's body, below its tab.
            let plus: [&[(f32, f32)]; 2] =
                [&[(-2.25, 0.75), (2.25, 0.75)], &[(0.0, -1.5), (0.0, 3.0)]];
            lines(pixmap, (x, y), &plus, STROKE, color, t);
        }
        Glyph::File | Glyph::Text | Glyph::Code | Glyph::Pdf | Glyph::Archive => {
            page(pixmap, kind, (x, y), color, t);
        }
        Glyph::Documents => {
            // The page behind shows along the front one's left and top.
            let behind: [&[(f32, f32)]; 1] = [&[(-6.25, 3.75), (-6.25, -7.0), (0.75, -7.0)]];
            lines(pixmap, (x, y), &behind, STROKE, color, t);
            page(pixmap, Glyph::Text, (x + 1.25, y + 1.25), color, t);
        }
        Glyph::Home => {
            if let Some(path) = home_path((x, y)) {
                stroke_round(pixmap, &path, STROKE, color, t);
            }
            lines(
                pixmap,
                (x, y),
                &[&[(-2.0, 2.75), (2.0, 2.75)]],
                STROKE,
                color,
                t,
            );
        }
        Glyph::Download => {
            lines(
                pixmap,
                (x, y),
                &[&[(0.0, -6.25), (0.0, 2.0)]],
                STROKE,
                color,
                t,
            );
            if let Some(head) = soft_chevron((x, y + 2.0), Direction::Down, 3.25) {
                stroke_round(pixmap, &head, STROKE, color, t);
            }
            if let Some(tray) = download_tray_path((x, y)) {
                stroke_round(pixmap, &tray, STROKE, color, t);
            }
        }
        Glyph::Up => {
            lines(
                pixmap,
                (x, y),
                &[&[(0.0, 5.5), (0.0, -5.25)]],
                STROKE,
                color,
                t,
            );
            if let Some(head) = soft_chevron((x, y - 5.25), Direction::Up, 3.75) {
                stroke_round(pixmap, &head, STROKE, color, t);
            }
        }
        Glyph::Chevron(direction) => {
            let (dx, dy) = direction.turn((2.0, 0.0));
            if let Some(path) = soft_chevron((x + dx, y + dy), direction, 4.25) {
                stroke_round(pixmap, &path, STROKE, color, t);
            }
        }
        Glyph::SmallChevron(direction) => {
            let points = [(-1.5, -3.0), (1.5, 0.0), (-1.5, 3.0)].map(|at| direction.turn(at));
            lines(pixmap, (x, y), &[&points], SMALL_STROKE, color, t);
        }
        Glyph::Eye => {
            if let Some(eye) = eye_path((x, y)) {
                stroke_round(pixmap, &eye, STROKE, color, t);
            }
            draw::stroke_circle(pixmap, (x, y), 2.25, STROKE, color, t);
        }
        Glyph::Close => {
            let cross: [&[(f32, f32)]; 2] =
                [&[(-3.5, -3.5), (3.5, 3.5)], &[(3.5, -3.5), (-3.5, 3.5)]];
            lines(pixmap, (x, y), &cross, STROKE, color, t);
        }
        Glyph::Trash => {
            if let Some(bin) = trash_path((x, y)) {
                stroke_round(pixmap, &bin, STROKE, color, t);
            }
        }
        _ => {}
    }
}

/// The apps glyph: four rounded tiles, two by two.
fn apps_glyph(pixmap: &mut Pixmap, (x, y): (f32, f32), color: ColorU8, t: Transform) {
    for (left, top) in [(-6.25, -6.25), (1.25, -6.25), (-6.25, 1.25), (1.25, 1.25)] {
        if let Some(tile) = round_rect(x + left, y + top, 5.0, 5.0, 1.4) {
            stroke_round(pixmap, &tile, STROKE, color, t);
        }
    }
}

/// A picture glyph: a rounded frame, a sun, and rolling hills.
fn image_glyph(pixmap: &mut Pixmap, (x, y): (f32, f32), color: ColorU8, t: Transform) {
    if let Some(frame) = draw::rounded_path((x - 6.5, y - 5.5), (x + 6.5, y + 5.5), [2.5; 4]) {
        stroke_round(pixmap, &frame, STROKE, color, t);
    }
    draw::fill_circle(pixmap, (x - 2.5, y - 1.75), 1.25, color, t);
    let mut hill = PathBuilder::new();
    hill.move_to(x - 5.75, y + 4.0);
    hill.cubic_to(x - 3.5, y + 0.5, x - 1.5, y + 0.25, x + 0.5, y + 2.25);
    hill.cubic_to(x + 2.0, y + 0.5, x + 3.75, y + 0.5, x + 5.75, y + 3.0);
    if let Some(path) = hill.finish() {
        stroke_round(pixmap, &path, STROKE, color, t);
    }
}

/// A crescent moon: three quarters of a disc, then the bite's half circle
/// back across it.
fn moon_path((x, y): (f32, f32)) -> Option<Path> {
    let mut moon = PathBuilder::new();
    let (radius, bite) = (5.75, 4.07);
    let bite_center = (x + 2.875, y - 2.875);
    moon.move_to(x + radius, y);
    for step in 1_u8..=36 {
        let angle = f32::from(step) / 36.0 * 1.5 * std::f32::consts::PI;
        moon.line_to(x + radius * angle.cos(), y + radius * angle.sin());
    }
    for step in 1_u8..=24 {
        let angle = (225.0 - 180.0 * f32::from(step) / 24.0).to_radians();
        moon.line_to(
            bite_center.0 + bite * angle.cos(),
            bite_center.1 + bite * angle.sin(),
        );
    }
    moon.close();
    moon.finish()
}

/// A continuous house silhouette with a curved roof peak and rounded corners.
fn home_path((x, y): (f32, f32)) -> Option<Path> {
    let mut house = PathBuilder::new();
    house.move_to(x - 6.0, y + 0.25);
    house.line_to(x - 6.0, y + 3.75);
    house.cubic_to(x - 6.0, y + 5.4, x - 4.9, y + 6.25, x - 3.25, y + 6.25);
    house.line_to(x + 3.25, y + 6.25);
    house.cubic_to(x + 4.9, y + 6.25, x + 6.0, y + 5.4, x + 6.0, y + 3.75);
    house.line_to(x + 6.0, y + 0.25);
    house.cubic_to(x + 6.0, y - 1.0, x + 5.5, y - 1.8, x + 4.4, y - 2.75);
    house.line_to(x + 1.35, y - 5.35);
    house.cubic_to(x + 0.55, y - 6.05, x - 0.55, y - 6.05, x - 1.35, y - 5.35);
    house.line_to(x - 4.4, y - 2.75);
    house.cubic_to(x - 5.5, y - 1.8, x - 6.0, y - 1.0, x - 6.0, y + 0.25);
    house.close();
    house.finish()
}

/// An open download tray with rounded bottom corners.
fn download_tray_path((x, y): (f32, f32)) -> Option<Path> {
    let mut tray = PathBuilder::new();
    tray.move_to(x - 6.25, y + 2.25);
    tray.line_to(x - 6.25, y + 3.5);
    tray.cubic_to(x - 6.25, y + 5.25, x - 5.0, y + 6.25, x - 3.25, y + 6.25);
    tray.line_to(x + 3.25, y + 6.25);
    tray.cubic_to(x + 5.0, y + 6.25, x + 6.25, y + 5.25, x + 6.25, y + 3.5);
    tray.line_to(x + 6.25, y + 2.25);
    tray.finish()
}

/// A symmetric almond outline for the eye glyph.
fn eye_path((x, y): (f32, f32)) -> Option<Path> {
    let mut eye = PathBuilder::new();
    eye.move_to(x - 6.75, y);
    eye.cubic_to(x - 5.25, y - 3.3, x - 2.6, y - 4.6, x, y - 4.6);
    eye.cubic_to(x + 2.6, y - 4.6, x + 5.25, y - 3.3, x + 6.75, y);
    eye.cubic_to(x + 5.25, y + 3.3, x + 2.6, y + 4.6, x, y + 4.6);
    eye.cubic_to(x - 2.6, y + 4.6, x - 5.25, y + 3.3, x - 6.75, y);
    eye.close();
    eye.finish()
}

/// Hugeicons' delete-02, stroke rounded: a bin narrowing to its rounded
/// foot, the rim across its top, the lid's handle over it and two slats
/// down the bin, from its 24 unit grid scaled to 16 pixels around
/// `center`, the rim a twelfth of a pixel low so its stroke's edges fall
/// on whole pixels, as the other glyphs' lines do.
fn trash_path((x, y): (f32, f32)) -> Option<Path> {
    let mut bin = PathBuilder::new();
    bin.move_to(19.5, 5.5);
    bin.line_to(18.8803, 15.5251);
    bin.cubic_to(18.7219, 18.0864, 18.6428, 19.3671, 18.0008, 20.2879);
    bin.cubic_to(17.6833, 20.7431, 17.2747, 21.1273, 16.8007, 21.416);
    bin.cubic_to(15.8421, 22.0, 14.559, 22.0, 11.9927, 22.0);
    bin.cubic_to(9.42312, 22.0, 8.1383, 22.0, 7.17905, 21.4149);
    bin.cubic_to(6.7048, 21.1257, 6.296, 20.7408, 5.97868, 20.2848);
    bin.cubic_to(5.33688, 19.3626, 5.25945, 18.0801, 5.10461, 15.5152);
    bin.line_to(4.5, 5.5);
    bin.move_to(3.0, 5.5);
    bin.line_to(21.0, 5.5);
    bin.move_to(16.0557, 5.5);
    bin.line_to(15.3731, 4.09173);
    bin.cubic_to(14.9196, 3.15626, 14.6928, 2.68852, 14.3017, 2.39681);
    bin.cubic_to(14.215, 2.3321, 14.1231, 2.27454, 14.027, 2.2247);
    bin.cubic_to(13.5939, 2.0, 13.0741, 2.0, 12.0345, 2.0);
    bin.cubic_to(10.9688, 2.0, 10.436, 2.0, 9.99568, 2.23412);
    bin.cubic_to(9.8981, 2.28601, 9.80498, 2.3459, 9.71729, 2.41317);
    bin.cubic_to(9.32164, 2.7167, 9.10063, 3.20155, 8.65861, 4.17126);
    bin.line_to(8.05292, 5.5);
    for slat in [9.5, 14.5] {
        bin.move_to(slat, 16.5);
        bin.line_to(slat, 10.5);
    }
    let scale = 16.0 / 24.0;
    let (left, top) = (x - 12.0 * scale, y - 4.25 - 5.5 * scale);
    bin.finish()?
        .transform(Transform::from_row(scale, 0.0, 0.0, scale, left, top))
}

/// A rounded folder silhouette with a curved tab shoulder.
fn folder_path((x, y): (f32, f32)) -> Option<Path> {
    let mut path = PathBuilder::new();
    path.move_to(x - 6.5, y - 3.75);
    path.cubic_to(x - 6.5, y - 5.0, x - 5.6, y - 5.75, x - 4.35, y - 5.75);
    path.line_to(x - 2.6, y - 5.75);
    path.cubic_to(x - 1.25, y - 5.75, x - 1.0, y - 3.75, x + 0.35, y - 3.75);
    path.line_to(x + 4.25, y - 3.75);
    path.cubic_to(x + 5.6, y - 3.75, x + 6.5, y - 2.85, x + 6.5, y - 1.5);
    path.line_to(x + 6.5, y + 3.5);
    path.cubic_to(x + 6.5, y + 4.85, x + 5.6, y + 5.75, x + 4.25, y + 5.75);
    path.line_to(x - 4.25, y + 5.75);
    path.cubic_to(x - 5.6, y + 5.75, x - 6.5, y + 4.85, x - 6.5, y + 3.5);
    path.close();
    path.finish()
}

/// A chevron with a curved apex at `tip` and wings reaching `arm` pixels
/// back and out in `direction`.
fn soft_chevron(tip: (f32, f32), direction: Direction, arm: f32) -> Option<Path> {
    let curve = arm * 0.28;
    // Place the quadratic control point half of `curve` past `tip` along
    // `direction` so the curve's midpoint `B(0.5)` lands exactly on `tip`.
    let (lead_x, lead_y) = direction.turn((curve * 0.5, 0.0));
    let (cx, cy) = (tip.0 + lead_x, tip.1 + lead_y);
    let offset = |point: (f32, f32)| {
        let (dx, dy) = direction.turn(point);
        (cx + dx, cy + dy)
    };
    let (start_x, start_y) = offset((-arm, -arm));
    let (in_x, in_y) = offset((-curve, -curve));
    let (out_x, out_y) = offset((-curve, curve));
    let (end_x, end_y) = offset((-arm, arm));
    let mut path = PathBuilder::new();
    path.move_to(start_x, start_y);
    path.line_to(in_x, in_y);
    path.quad_to(cx, cy, out_x, out_y);
    path.line_to(end_x, end_y);
    path.finish()
}

/// A page glyph: the page, and what marks its `kind`.
fn page(pixmap: &mut Pixmap, kind: Glyph, (x, y): (f32, f32), color: ColorU8, t: Transform) {
    if let Some(outline) = rounded_polygon((x, y), &PAGE, 1.75) {
        stroke_round(pixmap, &outline, STROKE, color, t);
    }
    let mut fold = PathBuilder::new();
    fold.move_to(x + 1.25, y - 6.35);
    fold.line_to(x + 1.25, y - 3.75);
    fold.quad_to(x + 1.25, y - 2.75, x + 2.25, y - 2.75);
    fold.line_to(x + 4.85, y - 2.75);
    if let Some(fold) = fold.finish() {
        stroke_round(pixmap, &fold, STROKE, color, t);
    }
    let fill =
        |pixmap: &mut Pixmap, (left, top): (f32, f32), (right, bottom): (f32, f32), radius| {
            if let Some(path) =
                draw::rounded_path((x + left, y + top), (x + right, y + bottom), [radius; 4])
            {
                draw::fill_path(pixmap, &path, color, t);
            }
        };
    match kind {
        Glyph::Text => {
            let rules: [&[(f32, f32)]; 2] =
                [&[(-2.5, 0.75), (2.5, 0.75)], &[(-2.5, 3.5), (2.5, 3.5)]];
            lines(pixmap, (x, y), &rules, SMALL_STROKE, color, t);
        }
        Glyph::Code => {
            let brackets: [&[(f32, f32)]; 2] = [
                &[(-1.0, 0.0), (-3.0, 2.0), (-1.0, 4.0)],
                &[(1.0, 0.0), (3.0, 2.0), (1.0, 4.0)],
            ];
            lines(pixmap, (x, y), &brackets, SMALL_STROKE, color, t);
        }
        Glyph::Pdf => fill(pixmap, (-3.0, 1.0), (3.0, 4.25), 1.0),
        Glyph::Archive => {
            for (left, top) in [(-3.0, -5.75), (-1.5, -4.25), (-3.0, -2.75), (-1.5, -1.25)] {
                fill(pixmap, (left, top), (left + 1.5, top + 1.5), 0.0);
            }
            if let Some(pull) =
                draw::rounded_path((x - 3.25, y + 0.75), (x + 0.25, y + 4.5), [1.0; 4])
            {
                stroke_round(pixmap, &pull, SMALL_STROKE, color, t);
            }
        }
        _ => {}
    }
}

/// The open path through `points` around `center`.
fn polyline((x, y): (f32, f32), points: &[(f32, f32)]) -> Option<Path> {
    let (&(first_x, first_y), rest) = points.split_first()?;
    let mut path = PathBuilder::new();
    path.move_to(x + first_x, y + first_y);
    for &(point_x, point_y) in rest {
        path.line_to(x + point_x, y + point_y);
    }
    path.finish()
}

/// A closed path through `points` around `center`, each corner rounded
/// `radius` pixels back along both its sides (at most half of a side).
fn rounded_polygon((x, y): (f32, f32), points: &[(f32, f32)], radius: f32) -> Option<Path> {
    let count = points.len();
    let mut path = PathBuilder::new();
    for (index, &(corner_x, corner_y)) in points.iter().enumerate() {
        let toward = |(to_x, to_y): (f32, f32)| {
            let (dx, dy) = (to_x - corner_x, to_y - corner_y);
            let share = (radius / dx.hypot(dy)).min(0.5);
            (x + corner_x + dx * share, y + corner_y + dy * share)
        };
        let (from_x, from_y) = toward(points[(index + count - 1) % count]);
        let (to_x, to_y) = toward(points[(index + 1) % count]);
        if index == 0 {
            path.move_to(from_x, from_y);
        } else {
            path.line_to(from_x, from_y);
        }
        path.quad_to(x + corner_x, y + corner_y, to_x, to_y);
    }
    path.close();
    path.finish()
}

/// Strokes each open line through its points around `center`.
fn lines(
    pixmap: &mut Pixmap,
    center: (f32, f32),
    strokes: &[&[(f32, f32)]],
    width: f32,
    color: ColorU8,
    t: Transform,
) {
    for points in strokes {
        if let Some(path) = polyline(center, points) {
            stroke_round(pixmap, &path, width, color, t);
        }
    }
}

/// Strokes `path` `width` pixels wide with round caps and joins, so line
/// glyphs end and turn softly.
fn stroke_round(pixmap: &mut Pixmap, path: &Path, width: f32, color: ColorU8, t: Transform) {
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(path, &draw::solid(color), &stroke, t, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::TextRenderer;

    fn entry(id: &str, name: &str, is_browser: bool) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            comment: None,
            program: id.into(),
            args: Vec::new(),
            is_browser,
            icon: None,
            icon_name: None,
            ..AppEntry::default()
        }
    }

    /// A `side` pixel image: blue, with a red square in its top-left
    /// quarter.
    fn image(side: u32) -> Arc<Pixmap> {
        let mut image = Pixmap::new(side, side).expect("pixmap");
        image.fill(tiny_skia::Color::from_rgba8(0x1A, 0x73, 0xE8, 0xFF));
        let half = i32::try_from(side / 2).expect("fits");
        let quarter = Rect::new_clamped(0, 0, half, half);
        draw::fill_rect(
            &mut image,
            quarter,
            rgb(0xE0, 0x30, 0x30),
            Transform::identity(),
        );
        Arc::new(image)
    }

    #[test]
    fn hotseats_apps_match_ignoring_case_and_others_keep_a_stable_hue() {
        assert_eq!(AppIcon::for_window("Hotseat-Files", "Home"), AppIcon::Files);
        assert_eq!(AppIcon::for_window("FOOT", "~"), AppIcon::Terminal);
        assert_eq!(
            AppIcon::for_window("hotseat-image", "photo.png"),
            AppIcon::ImageViewer
        );
        assert_eq!(
            AppIcon::for_app(&entry("hotseat-editor", "Text Editor", false)),
            AppIcon::TextEditor
        );
        assert_eq!(
            AppIcon::for_window("Hotseat-Monitor", "Activity Monitor"),
            AppIcon::ActivityMonitor
        );
        assert_eq!(
            AppIcon::for_app(&entry("Hotseat-Settings", "Settings", false)),
            AppIcon::Settings
        );
        // Other apps are drawn by nobody but themselves.
        assert!(matches!(
            AppIcon::for_window("chromium", "Docs"),
            AppIcon::Other { .. }
        ));
        assert!(matches!(
            AppIcon::for_app(&entry("hotseat-browser", "Web Browser", true)),
            AppIcon::Other { .. }
        ));

        let gimp = AppIcon::for_app(&entry("gimp", "GIMP", false));
        let AppIcon::Other { initial, hue } = &gimp else {
            panic!("{gimp:?} is a tile");
        };
        assert_eq!(initial, "G");
        assert!(*hue < 6);
        // The same app, however its id is cased, keeps its hue; a window
        // without an app id picks one by its title.
        assert_eq!(AppIcon::for_app(&entry("GIMP", "gimp", false)), gimp);
        assert_eq!(AppIcon::for_window("Gimp", "GNU Image"), gimp);
        assert_eq!(AppIcon::for_window("", "Gimp"), gimp);
        let hues: std::collections::HashSet<u8> = ["a", "b", "c", "d", "e", "f", "g", "h"]
            .into_iter()
            .filter_map(|id| match AppIcon::for_window(id, id) {
                AppIcon::Other { hue, .. } => Some(hue),
                _ => None,
            })
            .collect();
        assert!(hues.len() > 1, "apps get different hues: {hues:?}");
    }

    /// An icon drawn again comes from the cache, pixel for pixel as a
    /// fresh paint draws it, faded or not; another size, surface or app
    /// image is painted anew, and a new scale forgets them all.
    #[test]
    fn cached_icons_draw_the_same_pixels_as_fresh_ones() {
        let image = Arc::new(Pixmap::new(24, 24).expect("image"));
        let icons = [
            AppIcon::Files,
            AppIcon::Trash { full: true },
            AppIcon::for_window("", "Notes"),
            AppIcon::Image(Arc::clone(&image)),
            AppIcon::Document(Box::new(AppIcon::Settings)),
        ];
        let draw = |labels: &mut LabelCache, icon: &AppIcon, dark: bool, opacity: f32| {
            let mut pixmap = Pixmap::new(48, 48).expect("pixmap");
            let rect = Rect::new_clamped(4, 6, 32, 32);
            let at = Transform::from_translate(3.0, 2.0);
            icon.draw_faded(&mut pixmap, labels, rect, (dark, opacity), at);
            pixmap
        };
        let mut cached = LabelCache::new(TextRenderer::bitmap());
        for icon in &icons {
            for (dark, opacity) in [(false, 1.0), (true, 1.0), (true, 0.5)] {
                let fresh = draw(
                    &mut LabelCache::new(TextRenderer::bitmap()),
                    icon,
                    dark,
                    opacity,
                );
                assert_eq!(draw(&mut cached, icon, dark, opacity), fresh, "{icon:?}");
                assert_eq!(
                    draw(&mut cached, icon, dark, opacity),
                    fresh,
                    "{icon:?} again"
                );
            }
        }
        // Once per icon and surface; the same image by identity only.
        assert_eq!(cached.icons().icons.len(), icons.len() * 2);
        let copy = AppIcon::Image(Arc::new(Pixmap::clone(&image)));
        draw(&mut cached, &copy, false, 1.0);
        assert_eq!(cached.icons().icons.len(), icons.len() * 2 + 1);

        cached.set_scale(2);
        assert_eq!(cached.icons().icons.len(), 0);
    }

    /// Every icon draws at every size, lit from above: lighter at its top
    /// than at its foot, in light and dark.
    #[test]
    fn icons_draw_at_every_size_lit_from_above() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        for side in [16, 20, 28, 40] {
            for icon in [
                AppIcon::Files,
                AppIcon::Settings,
                AppIcon::Terminal,
                AppIcon::Program,
                AppIcon::ImageViewer,
                AppIcon::TextEditor,
                AppIcon::ActivityMonitor,
                AppIcon::PackageInstaller,
                AppIcon::ArchiveExtractor,
                AppIcon::Trash { full: false },
                AppIcon::Trash { full: true },
                AppIcon::for_window("", "Notes"),
            ] {
                let mut pixmap = Pixmap::new(40, 40).expect("pixmap");
                let rect = Rect::new_clamped(0, 0, side, side);
                icon.draw(&mut pixmap, &mut labels, rect, true, Transform::identity());
                assert!(
                    pixmap.pixels().iter().any(|pixel| pixel.alpha() == 255),
                    "{icon:?} at {side} draws something"
                );
            }
        }
        let luma = |pixmap: &Pixmap, (x, y): (u32, u32)| {
            let pixel = pixmap.pixel(x, y).expect("pixel").demultiply();
            u32::from(pixel.red()) * 3 + u32::from(pixel.green()) * 6 + u32::from(pixel.blue())
        };
        for dark in [false, true] {
            for (icon, top, foot) in [
                (AppIcon::Files, (20, 17), (20, 33)),
                (AppIcon::Settings, (20, 5), (20, 35)),
                (AppIcon::Terminal, (20, 5), (20, 35)),
                (AppIcon::Program, (20, 5), (20, 35)),
                (AppIcon::ImageViewer, (20, 5), (20, 35)),
                (AppIcon::TextEditor, (20, 5), (20, 35)),
                (AppIcon::ActivityMonitor, (20, 5), (20, 35)),
                (AppIcon::PackageInstaller, (8, 8), (8, 32)),
                (AppIcon::ArchiveExtractor, (8, 8), (8, 32)),
                (AppIcon::Trash { full: false }, (18, 15), (18, 35)),
                (AppIcon::Trash { full: true }, (18, 15), (18, 35)),
                (AppIcon::for_window("", "Notes"), (8, 8), (8, 32)),
            ] {
                let mut pixmap = Pixmap::new(40, 40).expect("pixmap");
                let rect = Rect::new_clamped(0, 0, 40, 40);
                icon.draw(&mut pixmap, &mut labels, rect, dark, Transform::identity());
                assert!(
                    luma(&pixmap, top) > luma(&pixmap, foot),
                    "{icon:?} in {dark}: lit from above"
                );
            }
        }
    }

    #[test]
    fn a_full_trash_shows_paper_over_its_rim_and_an_empty_one_none() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let draw = |full: bool, labels: &mut LabelCache| {
            let mut pixmap = Pixmap::new(40, 40).expect("pixmap");
            let rect = Rect::new_clamped(0, 0, 40, 40);
            AppIcon::Trash { full }.draw(&mut pixmap, labels, rect, false, Transform::identity());
            pixmap
        };
        let (empty, full) = (draw(false, &mut labels), draw(true, &mut labels));
        // Above the empty bin's handle, where a full bin's paper stands.
        let at = |pixmap: &Pixmap| pixmap.pixel(20, 4).expect("pixel");
        assert_eq!(at(&empty).alpha(), 0, "nothing over an empty bin's handle");
        assert_eq!(at(&full).alpha(), 255, "a full one's paper");
    }

    #[test]
    fn an_apps_own_image_wins_over_its_tile_but_not_over_hotseats_icons() {
        let own = image(48);
        let app = AppEntry {
            icon: Some(Arc::clone(&own)),
            ..entry("org.gimp.GIMP", "GIMP", false)
        };
        assert_eq!(AppIcon::for_app(&app), AppIcon::Image(own));
        let files = AppEntry {
            icon: Some(image(48)),
            ..entry("hotseat-files", "Files", false)
        };
        assert_eq!(AppIcon::for_app(&files), AppIcon::Files);
    }

    /// An app's image fills the square, scaled smoothly with its shape
    /// kept, at every size it is drawn.
    #[test]
    fn images_are_fitted_to_the_square_and_centered() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let red = rgb(0xE0, 0x30, 0x30);
        let blue = rgb(0x1A, 0x73, 0xE8);
        for (source, side) in [(256, 16), (64, 20), (48, 40), (32, 40), (512, 28)] {
            let mut pixmap = Pixmap::new(40, 40).expect("pixmap");
            let rect = Rect::new_clamped(0, 0, side, side);
            let icon = AppIcon::Image(image(source));
            icon.draw(&mut pixmap, &mut labels, rect, false, Transform::identity());
            let at = |x: i32, y: i32| {
                let (x, y) = (u32::try_from(x).expect("x"), u32::try_from(y).expect("y"));
                pixmap.pixel(x, y).expect("pixel").demultiply()
            };
            let quarter = side / 4;
            assert_eq!(at(quarter, quarter), red, "{source} at {side}");
            assert_eq!(
                at(side - 1 - quarter, side - 1 - quarter),
                blue,
                "{source} at {side}"
            );
            let past = pixmap.pixel(side.unsigned_abs(), side.unsigned_abs());
            assert!(
                past.is_none_or(|pixel| pixel.alpha() == 0),
                "nothing past the square"
            );
        }
        // A wide image is centered, its shape kept.
        let mut wide = Pixmap::new(64, 32).expect("pixmap");
        wide.fill(tiny_skia::Color::from_rgba8(0x1A, 0x73, 0xE8, 0xFF));
        let mut pixmap = Pixmap::new(40, 40).expect("pixmap");
        let rect = Rect::new_clamped(0, 0, 40, 40);
        AppIcon::Image(Arc::new(wide)).draw(
            &mut pixmap,
            &mut labels,
            rect,
            false,
            Transform::identity(),
        );
        let alpha = |y: u32| pixmap.pixel(20, y).expect("pixel").alpha();
        assert_eq!(
            (alpha(9), alpha(10), alpha(29), alpha(30)),
            (0, 255, 255, 0)
        );
    }

    /// The toolbar's glyphs are drawn in thin strokes: the eye is mirrored
    /// left to right around an iris that is a ring with a clear middle, and
    /// the new folder's plus is solid at the middle of the folder's body,
    /// its arms alike.
    #[test]
    fn toolbar_glyphs_are_thin_strokes_centered_and_mirrored() {
        let white = rgb(0xFF, 0xFF, 0xFF);
        let draw = |kind| {
            let mut pixmap = Pixmap::new(20, 20).expect("pixmap");
            glyph(&mut pixmap, kind, (10, 10), white, 1);
            pixmap
        };
        let alpha = |pixmap: &Pixmap, x: u32, y: u32| pixmap.pixel(x, y).expect("pixel").alpha();
        let eye = draw(Glyph::Eye);
        assert_eq!(alpha(&eye, 10, 10), 0, "the iris is hollow");
        assert!(alpha(&eye, 12, 10) > 128, "the iris ring is drawn");
        let folder = draw(Glyph::NewFolder);
        assert_eq!(alpha(&folder, 10, 10), 255, "the plus's middle is solid");
        assert_eq!(alpha(&folder, 8, 10), alpha(&folder, 11, 10), "its arms");
        for y in 0..20 {
            // The glyph's center is the corner between pixels 9 and 10.
            for x in 0..10 {
                let (left, right) = (alpha(&eye, x, y), alpha(&eye, 19 - x, y));
                assert!(
                    left.abs_diff(right) <= 32,
                    "mirrored at {x},{y}: {left} {right}"
                );
            }
        }
    }

    /// A document shows its app's icon alone in its page's body, in light
    /// and dark, at the desktop's size and larger: the app is drawn there
    /// on whole pixels, the page and its folded corner are as a plain
    /// file's around it, no kind's glyph competes with it, and nothing
    /// reaches the square's edges to be cut off.
    #[test]
    fn a_documents_app_icon_sits_alone_in_its_pages_body_unclipped() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let red = rgb(0xE0, 0x30, 0x30);
        for dark in [false, true] {
            for side in [40, 44, 64] {
                let draw = |icon: &AppIcon, labels: &mut LabelCache| {
                    let mut pixmap = Pixmap::new(72, 72).expect("pixmap");
                    let rect = Rect::new_clamped(0, 0, side, side);
                    icon.draw(&mut pixmap, labels, rect, dark, Transform::identity());
                    pixmap
                };
                let at = |pixmap: &Pixmap, x: f32, y: f32| {
                    let scale = to_f32(side) / GRID;
                    let (x, y) = (to_i32(x * scale), to_i32(y * scale));
                    let (x, y) = (u32::try_from(x).expect("x"), u32::try_from(y).expect("y"));
                    pixmap.pixel(x, y).expect("pixel")
                };
                let plain = draw(&AppIcon::File(Glyph::Text), &mut labels);
                let blank = draw(&AppIcon::File(Glyph::File), &mut labels);
                for app in [AppIcon::Image(image(48)), AppIcon::for_window("", "Notes")] {
                    let document = draw(&AppIcon::Document(Box::new(app.clone())), &mut labels);
                    let (x, y) = DOCUMENT_APP_CENTER;
                    assert_eq!(at(&document, x, y).alpha(), 255, "{app:?} {dark} {side}");
                    assert_ne!(at(&document, x, y), at(&plain, x, y), "the app shows");
                    if matches!(app, AppIcon::Image(_)) {
                        // The image's red quarter, in the app's top left.
                        let quarter = DOCUMENT_APP_SIDE / 4.0;
                        let pixel = at(&document, x - quarter, y - quarter).demultiply();
                        assert_eq!(pixel, red, "{dark} {side}");
                    }
                    // The page, its fold and its foot are a plain page's.
                    for (x, y) in [(20.0, 6.0), (30.0, 6.0), (20.0, 35.0), (8.0, 23.0)] {
                        assert_eq!(at(&document, x, y), at(&blank, x, y), "{x},{y} {side}");
                    }
                    let edge = side.unsigned_abs() - 1;
                    for along in 0..side.unsigned_abs() {
                        for (x, y) in [(edge, along), (along, edge)] {
                            let alpha = document.pixel(x, y).expect("pixel").alpha();
                            assert!(alpha < 64, "clipped at {x},{y} ({alpha}) {dark} {side}");
                        }
                    }
                    let past = document.pixel(side.unsigned_abs(), side.unsigned_abs() / 2);
                    assert_eq!(
                        past.map(tiny_skia::PremultipliedColorU8::alpha),
                        Some(0),
                        "nothing past it"
                    );
                }
            }
        }
    }

    #[test]
    fn a_large_icon_is_kept_small_and_a_small_one_as_it_is() {
        let large = shrink(Pixmap::clone(&image(256))).expect("shrinks");
        assert_eq!((large.width(), large.height()), (128, 128));
        let small = shrink(Pixmap::clone(&image(32))).expect("kept");
        assert_eq!(small, *image(32));
    }

    #[test]
    fn icon_cache_uses_weak_image_keys_and_prunes_dropped_sources() {
        let mut cache = IconCache::default();
        let src = image(64);
        let icon = AppIcon::Image(Arc::clone(&src));
        let doc = AppIcon::Document(Box::new(AppIcon::Image(Arc::clone(&src))));
        let drawn = |side| Pixmap::new(side, side).expect("pixmap");

        let first = cache.insert(&icon, (32, 32), false, drawn(32));
        let second = cache.insert(&doc, (32, 32), false, drawn(32));
        // Only our local handles keep `src` alive; the cache holds weak keys.
        drop(icon);
        drop(doc);
        assert_eq!(Arc::strong_count(&src), 1);
        assert!(Arc::ptr_eq(
            &cache
                .get(&AppIcon::Image(Arc::clone(&src)), (32, 32), false)
                .expect("cached image"),
            &first
        ));
        assert!(Arc::ptr_eq(
            &cache
                .get(
                    &AppIcon::Document(Box::new(AppIcon::Image(Arc::clone(&src)))),
                    (32, 32),
                    false
                )
                .expect("cached doc"),
            &second
        ));

        // Dropping the source frees it and lets the next insert prune dead entries.
        let weak = Arc::downgrade(&src);
        drop(src);
        assert_eq!(weak.strong_count(), 0);
        let _ = cache.insert(&AppIcon::Files, (32, 32), false, drawn(32));
        assert_eq!(cache.icons.len(), 1);
        assert_eq!(cache.bytes, 32 * 32 * 4);
    }

    #[test]
    fn fallback_window_icon_uses_stable_app_id_initial_and_centers_its_ink() {
        // Switching tabs/titles does not mutate the fallback initial or hue.
        let tab_a = AppIcon::for_window("org.example.Reader", "Alpha Page");
        let tab_b = AppIcon::for_window("org.example.Reader", "Zeta Page");
        assert_eq!(tab_a, tab_b);
        let AppIcon::Other { initial, .. } = &tab_a else {
            panic!("{tab_a:?} should be a fallback tile");
        };
        assert_eq!(initial, "R");

        // Optical centering places the white initial's ink center within 1px
        // of the icon square's center at both 1x and 2x.
        for scale in [1, 2] {
            let mut labels = LabelCache::new(TextRenderer::bitmap());
            labels.set_scale(scale);
            for logical in [24, 32, 48] {
                let side = u32::try_from(logical * scale).expect("side");
                let mut pixmap = Pixmap::new(side, side).expect("pixmap");
                let icon = AppIcon::Other {
                    initial: "Y".to_owned(),
                    hue: 4,
                };
                icon.draw(
                    &mut pixmap,
                    &mut labels,
                    Rect::new_clamped(0, 0, logical, logical),
                    false,
                    Transform::from_scale(to_f32(scale), to_f32(scale)),
                );
                // Find the bounding box of opaque white glyph pixels (ignoring
                // low-alpha outer edge pixels from the tile's top specular rim).
                let width = pixmap_width(&pixmap);
                let (mut left, mut top, mut right, mut bottom) =
                    (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                for (index, pixel) in (0..).zip(pixmap.pixels()) {
                    if pixel.alpha() < 200 {
                        continue;
                    }
                    let color = pixel.demultiply();
                    if color.red() > 240 && color.green() > 240 && color.blue() > 240 {
                        let (x, y) = (index % width, index / width);
                        (left, top) = (left.min(x), top.min(y));
                        (right, bottom) = (right.max(x), bottom.max(y));
                    }
                }
                assert!(
                    left <= right && top <= bottom,
                    "drew white initial at {logical}@{scale}x"
                );
                let cx = to_f32(left + right + 1) / 2.0;
                let cy = to_f32(top + bottom + 1) / 2.0;
                let mid = to_f32(logical * scale) / 2.0;
                assert!(
                    (cx - mid).abs() <= 1.0 && (cy - mid).abs() <= 1.0,
                    "initial ink center ({cx}, {cy}) far from ({mid}, {mid}) at {logical}@{scale}x"
                );
            }
        }
    }
}
