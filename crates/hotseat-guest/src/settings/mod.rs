//! The built-in Settings app (`hotseat-guest settings`): the desktop's
//! appearance, taskbar and windows, and what the Seat runs, changed live
//! through the desktop's shell socket ([`crate::shell_ipc`]).

mod view;

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use hotseat_proto::{MAX_WALLPAPER_BYTES, Wallpaper, WallpaperImage};
use rustix::fs::{Mode, OFlags};
use thiserror::Error;

pub use view::{Section, SettingsView};

use crate::shell_ipc::{self, ShellClient, ShellRequest};
use crate::ui::wallpaper;
use crate::ui::window::{self, WindowError};

/// The window's size when it opens: every page but an open image picker
/// fits without scrolling.
pub const WINDOW_SIZE: (u32, u32) = (920, 640);
/// The most entries of the files folder looked at for images.
const MAX_SCANNED: usize = 4096;
/// The most images offered as wallpapers.
const MAX_IMAGES: usize = 24;

/// Why Settings couldn't run.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// There is no `XDG_RUNTIME_DIR` to find the desktop in.
    #[error("XDG_RUNTIME_DIR isn't set")]
    NoRuntimeDir,
    /// The desktop's shell socket didn't answer.
    #[error("the desktop didn't answer: {0}")]
    Shell(#[from] io::Error),
    /// The window couldn't open or failed.
    #[error(transparent)]
    Window(#[from] WindowError),
}

/// Opens the Settings window and runs it until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run() -> Result<(), SettingsError> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or(SettingsError::NoRuntimeDir)?;
    let mut client = ShellClient::connect(&shell_ipc::socket_path(Path::new(&runtime_dir)))?;
    let info = client.request(&ShellRequest::GetInfo)?;
    let user = std::env::var("USER").unwrap_or_else(|_| "seat".to_owned());
    let view = SettingsView::new(info, user).with_client(client);
    window::run(view, WINDOW_SIZE)?;
    Ok(())
}

/// The PNG and WebP images directly in `dir` a person can pick as a
/// wallpaper, by name: regular files only, never through a link, and at
/// most [`MAX_IMAGES`] of them.
#[must_use]
pub fn wallpaper_images(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut images: Vec<PathBuf> = entries
        .take(MAX_SCANNED)
        .filter_map(Result::ok)
        // The entry's own type: a link is a link, not what it points at.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("png") || extension.eq_ignore_ascii_case("webp")
            })
        })
        .collect();
    images.sort();
    images.truncate(MAX_IMAGES);
    images
}

/// The image at `path` as a wallpaper, read without following a link or
/// waiting on anything but a regular file; `None` when it isn't a PNG or
/// WebP image of at most [`MAX_WALLPAPER_BYTES`] that the desktop can
/// draw.
#[must_use]
pub fn read_wallpaper(path: &Path) -> Option<Wallpaper> {
    let file = File::from(
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(u64::try_from(MAX_WALLPAPER_BYTES).ok()? + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let image = WallpaperImage::new(bytes).ok()?;
    wallpaper::decodes(image.bytes()).then_some(Wallpaper::Image(image))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_webp_files_in_the_folder_are_offered_and_read() {
        let dir = std::env::temp_dir().join(format!("hotseat-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("nested.webp")).expect("dir");
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&[20, 160, 90].repeat(4), 2, 2, image_webp::ColorType::Rgb8)
            .expect("encodes");
        let mut png_src = tiny_skia::Pixmap::new(2, 2).expect("pixmap");
        png_src.fill(tiny_skia::Color::from_rgba8(20, 120, 220, 255));
        let png = png_src.encode_png().expect("png");
        let mut corrupt = b"RIFF\0\0\0\0WEBP".to_vec();
        corrupt.resize(32, 0);
        std::fs::write(dir.join("b.WEBP"), &webp).expect("image");
        std::fs::write(dir.join("a.webp"), &webp).expect("image");
        std::fs::write(dir.join("c.png"), &png).expect("png");
        std::fs::write(dir.join("corrupt.webp"), &corrupt).expect("corrupt");
        std::fs::write(dir.join("notes.txt"), "text").expect("text");
        std::fs::write(dir.join("fake.webp"), "not an image").expect("fake");
        let fifo = dir.join("pipe.webp");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo")
                .success()
        );
        std::os::unix::fs::symlink(dir.join("a.webp"), dir.join("link.webp")).expect("link");

        let images = wallpaper_images(&dir);
        let names: Vec<_> = images
            .iter()
            .filter_map(|path| path.file_name()?.to_str())
            .collect();
        assert_eq!(
            names,
            ["a.webp", "b.WEBP", "c.png", "corrupt.webp", "fake.webp"]
        );
        assert!(matches!(
            read_wallpaper(&dir.join("a.webp")),
            Some(Wallpaper::Image(_))
        ));
        assert!(matches!(
            read_wallpaper(&dir.join("c.png")),
            Some(Wallpaper::Image(_))
        ));
        assert_eq!(read_wallpaper(&dir.join("fake.webp")), None);
        assert_eq!(
            read_wallpaper(&dir.join("corrupt.webp")),
            None,
            "doesn't draw"
        );
        assert_eq!(read_wallpaper(&fifo), None, "isn't waited on");
        assert_eq!(read_wallpaper(&dir.join("link.webp")), None);
        assert_eq!(
            wallpaper_images(&dir.join("missing")),
            Vec::<PathBuf>::new()
        );
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }
}
