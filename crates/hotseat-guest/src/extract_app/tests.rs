use std::fs;
use std::path::PathBuf;

use hotseat_proto::ColorScheme;

use super::*;
use crate::ui::shell_link::test_info;

/// The window over a stand-in for the extracting thread: what it tells,
/// the pipe it wakes the window through, and its flag to stop.
fn watched() -> (
    Extractor,
    mpsc::Sender<Progress>,
    io::PipeWriter,
    Arc<AtomicBool>,
) {
    let (wake, writer) = io::pipe().expect("pipe");
    let (send, progress) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = Worker {
        wake,
        progress,
        cancel: Arc::clone(&cancel),
    };
    let link = ShellLink::offline(test_info(ColorScheme::Light));
    let view = Extractor::new(link, "code-stable-arm64.tar.gz".to_owned()).watching(worker);
    (view, send, writer, cancel)
}

fn requests(view: &mut Extractor) -> Vec<Request> {
    std::iter::from_fn(|| view.take_request()).collect()
}

#[test]
fn the_window_shows_how_much_is_read_and_glides_only_while_that_is_unknown() {
    let (mut view, send, mut writer, _cancel) = watched();
    assert_eq!(view.status(), "Extracting\u{2026}");
    assert!(view.animating(), "the size isn't known yet");

    send.send(Progress {
        read_bytes: 142_000_000,
        total_bytes: 363_000_000,
    })
    .expect("sends");
    writer.write_all(&[0]).expect("wakes");
    assert!(view.on_watch());

    assert_eq!(view.status(), "142 MB of 363 MB");
    assert!(
        view.fraction()
            .is_some_and(|fraction| (fraction - 0.391).abs() < 0.001)
    );
    assert!(!view.animating(), "it sleeps until more is read");
    assert_eq!(requests(&mut view), []);

    // Overlapping archive entries never show more read than the file's size.
    send.send(Progress {
        read_bytes: 500_000_000,
        total_bytes: 363_000_000,
    })
    .expect("sends");
    writer.write_all(&[0]).expect("wakes");
    assert!(view.on_watch());
    assert_eq!(view.status(), "363 MB of 363 MB");
}

#[test]
fn reduced_motion_keeps_indeterminate_progress_still() {
    let (wake, _writer) = io::pipe().expect("pipe");
    let (_send, progress) = mpsc::channel();
    let worker = Worker {
        wake,
        progress,
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let mut info = test_info(ColorScheme::Light);
    info.theme = hotseat_proto::Theme::Config(Box::new(hotseat_proto::ThemeConfig {
        reduced_motion: Some(true),
        ..hotseat_proto::ThemeConfig::default()
    }));
    let view =
        Extractor::new(ShellLink::offline(info), "archive.tar.gz".to_owned()).watching(worker);
    assert!(view.fraction().is_none());
    assert!(!view.animating());
}

#[test]
fn cancelling_stops_the_thread_and_closes_once_it_has_cleaned_up() {
    for cancel_by in ["escape", "ctrl+w", "close button", "cancel button"] {
        let (mut view, _send, writer, cancel) = watched();
        match cancel_by {
            "escape" => assert!(view.on_key(KEY_ESC, true, 0)),
            "ctrl+w" => assert!(view.on_key(KEY_W, true, CONTROL)),
            "close button" => assert!(!view.on_close(), "stays until the thread is done"),
            "cancel button" => {
                let (width, height) = WINDOW_SIZE;
                let mut pixmap = Pixmap::new(width, height).expect("pixmap");
                let mut labels = LabelCache::new(crate::shell::TextRenderer::bitmap());
                view.render(&mut pixmap, &mut labels, width, height);
                let x = i32::try_from(width).expect("w") - PADDING - MIN_BUTTON / 2;
                let y = i32::try_from(height).expect("h") / 2 - 12;
                view.on_pointer(PointerEvent::Motion { x, y });
                assert!(view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 }));
                assert!(view.on_pointer(PointerEvent::Release { x, y }));
            }
            _ => unreachable!(),
        }

        assert!(cancel.load(Ordering::Relaxed), "{cancel_by}");
        assert_eq!(view.status(), "Cancelling\u{2026}", "{cancel_by}");
        assert!(
            !requests(&mut view).contains(&Request::Close),
            "{cancel_by}"
        );

        // The thread ends once it has removed what it extracted.
        drop(writer);
        assert!(!view.on_watch(), "{cancel_by}: closing needs no redraw");
        assert!(requests(&mut view).contains(&Request::Close), "{cancel_by}");
        assert!(view.watch_fds().is_empty());
    }
}

#[test]
fn wait_returns_false_on_timeout_and_true_on_eof() {
    let (mut wake, writer) = io::pipe().expect("pipe");
    assert!(!wait(&mut wake, Instant::now() + Duration::from_millis(10)));
    drop(writer);
    assert!(wait(&mut wake, Instant::now() + Duration::from_secs(2)));
}

#[test]
fn a_quick_archive_extracts_without_a_window_and_a_failure_is_returned() {
    let dir = std::env::temp_dir().join(format!("hotseat-extract-app-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(b"hello").expect("compresses");
    let archive = dir.join("note.txt.gz");
    fs::write(&archive, gz.finish().expect("gzip")).expect("writes");
    let damaged = dir.join("broken.tar.gz");
    fs::write(&damaged, b"not gzip").expect("writes");

    run(&archive).expect("extracts");
    let failed = run(&damaged);

    assert_eq!(
        fs::read_to_string(dir.join("note.txt")).expect("reads"),
        "hello"
    );
    assert!(matches!(failed, Err(ExtractError::Damaged)), "{failed:?}");
    let mut names: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("lists")
        .map(|entry| PathBuf::from(entry.expect("entry").file_name()))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            PathBuf::from("broken.tar.gz"),
            PathBuf::from("note.txt"),
            PathBuf::from("note.txt.gz")
        ]
    );
    fs::remove_dir_all(&dir).ok();
}
