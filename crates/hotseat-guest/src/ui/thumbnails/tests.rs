use std::fs;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tiny_skia::{Color, Pixmap};

use super::*;

/// A fresh folder for a test's pictures, removed after it.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-thumbs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("mkdir");
        Self(path)
    }

    /// Writes a `width` by `height` PNG of `color` as `name`; its stamp.
    fn picture(
        &self,
        name: &str,
        (width, height): (u32, u32),
        color: Color,
    ) -> (PathBuf, (SystemTime, u64)) {
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        pixmap.fill(color);
        let path = self.0.join(name);
        fs::write(&path, pixmap.encode_png().expect("encodes")).expect("writes");
        let metadata = fs::metadata(&path).expect("stat");
        (path, (metadata.modified().expect("time"), metadata.len()))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Waits for `thumbnails`' worker to make what it was asked.
fn settle(thumbnails: &Thumbnails) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !thumbnails.take_ready() {
        assert!(Instant::now() < deadline, "the worker never answered");
        let fd = thumbnails.wake_fd().expect("a worker");
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        let _ = poll(&mut fds, Some(&timeout));
    }
}

#[test]
fn a_picture_is_made_small_once_on_the_worker_and_then_kept() {
    let dir = Dir::new("kept");
    let (path, stamp) = dir.picture("wide.png", (400, 200), Color::from_rgba8(30, 90, 200, 255));
    let thumbnails = Thumbnails::default();
    assert_eq!(
        thumbnails.get(&path, stamp, 64),
        None,
        "its icon shows meanwhile"
    );
    assert_eq!(thumbnails.get(&path, stamp, 64), None, "asked once");
    settle(&thumbnails);
    let thumb = thumbnails.get(&path, stamp, 64).expect("made");
    assert_eq!((thumb.pixmap().width(), thumb.pixmap().height()), (64, 32));
    assert!(thumb.is_opaque());
    assert!(!thumbnails.take_ready(), "nothing more to make");
    assert!(thumbnails.wake_fd().is_none(), "nor to wait on");
    // A picture changed since, or another size, is made again.
    let changed = (stamp.0, stamp.1 + 1);
    assert_eq!(thumbnails.get(&path, changed, 64), None);
    settle(&thumbnails);
    assert!(thumbnails.get(&path, changed, 64).is_some());
    // What isn't a picture, by its name, is never asked of the worker.
    let text = dir.0.join("notes.txt");
    fs::write(&text, "hello").expect("writes");
    assert_eq!(thumbnails.get(&text, stamp, 64), None);
    assert!(!thumbnails.take_ready());
}

#[test]
fn what_isnt_a_plain_picture_within_the_limits_never_becomes_one() {
    let dir = Dir::new("refused");
    let (picture, _) = dir.picture("fine.png", (8, 8), Color::BLACK);
    assert!(load(&picture, 16).is_some());
    std::os::unix::fs::symlink(&picture, dir.0.join("link.png")).expect("symlink");
    fs::write(dir.0.join("text.png"), "not a picture").expect("writes");
    fs::create_dir(dir.0.join("folder.png")).expect("mkdir");
    // A header naming a picture too large to decode, with no pixels after.
    let mut huge = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    huge.extend_from_slice(&20_000_u32.to_be_bytes());
    huge.extend_from_slice(&20_000_u32.to_be_bytes());
    huge.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    fs::write(dir.0.join("huge.png"), huge).expect("writes");
    let made = std::process::Command::new("mkfifo")
        .arg(dir.0.join("fifo.png"))
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    for name in [
        "link.png",
        "text.png",
        "folder.png",
        "huge.png",
        "fifo.png",
        "gone.png",
    ] {
        assert_eq!(load(&dir.0.join(name), 16), None, "{name}");
    }
}

#[test]
fn an_opaque_picture_is_raised_on_the_desktop_and_a_see_through_one_shows_through() {
    let dir = Dir::new("framed");
    let (opaque, _) = dir.picture("photo.png", (40, 20), Color::from_rgba8(200, 40, 40, 255));
    let (clear, _) = dir.picture("logo.png", (40, 20), Color::from_rgba8(200, 40, 40, 0));
    let drawn = |path: &Path, frame: Frame| {
        let thumb = load(path, 80).expect("made");
        let mut pixmap = Pixmap::new(120, 120).expect("pixmap");
        pixmap.fill(Color::WHITE);
        let square = Rect::new_clamped(10, 10, 40, 40);
        draw(
            &mut pixmap,
            &thumb,
            square,
            (Transform::from_scale(2.0, 2.0), false, 1.0),
            frame,
        );
        (thumb, pixmap)
    };
    let pixel = |pixmap: &Pixmap, (x, y): (u32, u32)| {
        let pixel = pixmap.pixel(x, y).expect("inside");
        (pixel.red(), pixel.green(), pixel.blue())
    };
    // Contained and centered: 40 by 20 in a 40 by 40 square, at 2x.
    let (thumb, raised) = drawn(&opaque, DESKTOP);
    assert!(thumb.is_opaque());
    assert_eq!(pixel(&raised, (60, 60)), (200, 40, 40), "the picture");
    assert_eq!(
        pixel(&raised, (60, 20)),
        (255, 255, 255),
        "above it, nothing"
    );
    assert!(pixel(&raised, (60, 81)).0 < 255, "a shadow under it");
    let (_, row) = drawn(&opaque, ROW);
    assert_eq!(pixel(&row, (60, 81)), (255, 255, 255), "no shadow in a row");
    let (thumb, clear) = drawn(&clear, DESKTOP);
    assert!(!thumb.is_opaque());
    for at in [(60, 60), (60, 81), (21, 41)] {
        assert_eq!(
            pixel(&clear, at),
            (255, 255, 255),
            "no backing, frame or shadow"
        );
    }
}

#[test]
fn confined_thumbnails_refuse_symlinked_parent_and_wrong_owner() {
    let home = Dir::new("confined-home");
    let outside = Dir::new("confined-outside");
    let (secret, stamp) =
        outside.picture("secret.png", (16, 16), Color::from_rgba8(10, 20, 30, 255));
    let desktop = home.0.join("Desktop");
    std::os::unix::fs::symlink(&outside.0, &desktop).expect("symlinked Desktop");

    let confined = Thumbnails::confined(home.0.clone(), None);
    let escaped = desktop.join("secret.png");
    assert_eq!(confined.get(&escaped, stamp, 32), None);
    settle(&confined);
    assert_eq!(
        confined.get(&escaped, stamp, 32),
        None,
        "symlinked parent dir must be refused"
    );

    // Real file inside home works when owner matches, and fails when owner differs.
    let _ = fs::remove_file(&desktop);
    fs::create_dir_all(&desktop).expect("mkdir Desktop");
    let legit = desktop.join("photo.png");
    fs::copy(&secret, &legit).expect("copy");
    let my_uid = rustix::process::getuid().as_raw();
    let wrong_owner = Thumbnails::confined(home.0.clone(), Some(my_uid.wrapping_add(1)));
    assert_eq!(wrong_owner.get(&legit, stamp, 32), None);
    settle(&wrong_owner);
    assert_eq!(
        wrong_owner.get(&legit, stamp, 32),
        None,
        "wrong owner_uid must be refused"
    );

    let right_owner = Thumbnails::confined(home.0.clone(), Some(my_uid));
    assert_eq!(right_owner.get(&legit, stamp, 32), None);
    settle(&right_owner);
    assert!(
        right_owner.get(&legit, stamp, 32).is_some(),
        "owned real file inside home succeeds"
    );
}

#[test]
fn more_visible_images_than_cache_capacity_settle_without_eviction_thrash() {
    let dir = Dir::new("overflow");
    let mut items = Vec::new();
    for i in 0..(MAX_KEPT + 20) {
        let (path, stamp) = dir.picture(&format!("img-{i:03}.png"), (16, 16), Color::BLACK);
        items.push((path, stamp));
    }
    let thumbnails = Thumbnails::default();
    for _ in 0..8 {
        thumbnails.begin_pass();
        for (path, stamp) in &items {
            let _ = thumbnails.get(path, *stamp, 16);
        }
        thumbnails.end_pass();
        if thumbnails.wake_fd().is_none() {
            break;
        }
        while thumbnails.wake_fd().is_some() {
            settle(&thumbnails);
        }
    }
    // Once full, a subsequent draw pass enqueues nothing new and never thrashes.
    thumbnails.begin_pass();
    let mut hits = 0;
    for (path, stamp) in &items {
        if thumbnails.get(path, *stamp, 16).is_some() {
            hits += 1;
        }
    }
    thumbnails.end_pass();
    assert_eq!(hits, MAX_KEPT, "fills cache cleanly up to MAX_KEPT");
    assert!(
        thumbnails.wake_fd().is_none(),
        "overflow items must not enqueue or evict visible siblings"
    );

    // Prepending an uncached image ahead of MAX_KEPT cached visible siblings
    // must NOT cause a 2-cycle ping-pong eviction loop.
    let (front, front_stamp) = dir.picture("000-front.png", (16, 16), Color::BLACK);
    let mut prepended = vec![(front, front_stamp)];
    prepended.extend(items.iter().cloned());
    thumbnails.begin_pass();
    for (path, stamp) in &prepended {
        let _ = thumbnails.get(path, *stamp, 16);
    }
    thumbnails.end_pass();
    assert!(
        thumbnails.wake_fd().is_none(),
        "prepended uncached image must not evict MAX_KEPT visible siblings"
    );

    // Partial-damage repaint touching only an uncached overflow icon (while
    // cached desktop siblings are touched off-rect) must also enqueue nothing.
    let (overflow_path, overflow_stamp) = &items[MAX_KEPT];
    thumbnails.begin_pass();
    assert_eq!(thumbnails.get(overflow_path, *overflow_stamp, 16), None);
    assert!(thumbnails.has_wanted());
    for (path, stamp) in &items {
        thumbnails.touch(path, *stamp, 16);
    }
    thumbnails.end_pass();
    assert!(
        thumbnails.wake_fd().is_none(),
        "partial-damage hover on overflow item must not evict cached siblings"
    );
}

#[test]
fn heavy_svg_thumbnail_is_refused() {
    let dir = Dir::new("heavy-svg");
    let rect = r#"<rect width="10" height="10" fill="red"/>"#;
    let body = rect.repeat(MAX_SVG_NODES + 1);
    let svg =
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">{body}</svg>"#);
    let path = dir.0.join("heavy.svg");
    fs::write(&path, svg).expect("writes");
    assert_eq!(load(&path, 32), None, "over-complex SVG is refused");
}
