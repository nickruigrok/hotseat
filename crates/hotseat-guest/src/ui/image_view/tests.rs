use std::path::PathBuf;

use hotseat_proto::Theme;
use image::{DynamicImage, Rgba, RgbaImage};

use super::*;
use crate::shell::{ShellStyle, TextRenderer};
use crate::ui::draw::LabelCache;

/// A fresh folder, deleted when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-image-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dir");
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).expect("writes");
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A 6 by 4 picture, half see-through.
fn sample() -> RgbaImage {
    RgbaImage::from_fn(6, 4, |x, y| {
        let alpha = if x < 3 { 255 } else { 128 };
        Rgba([
            u8::try_from(x * 40).unwrap_or(0),
            90,
            u8::try_from(y * 60).unwrap_or(0),
            alpha,
        ])
    })
}

/// `image` encoded as `format`.
fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).expect("encodes");
    bytes.into_inner()
}

/// A view of `picture` drawn into a viewport of `size` at the window's
/// top-left, at 1x.
fn shown(picture: Result<Picture, ImageError>, size: (i32, i32)) -> ImageView {
    let mut view = ImageView::new(picture);
    draw(&mut view, size);
    view
}

fn draw(view: &mut ImageView, (width, height): (i32, i32)) -> Pixmap {
    let mut pixmap = Pixmap::new(
        u32::try_from(width).expect("width"),
        u32::try_from(height).expect("height"),
    )
    .expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    let palette = ShellStyle::resolve(&Theme::default()).palette;
    let mut hits: Vec<(Rect, ())> = Vec::new();
    let rect = Rect::new_clamped(0, 0, width, height);
    let mut ui = Ui::new(
        &mut pixmap,
        &mut labels,
        palette,
        (0, 0),
        rect,
        None,
        &mut hits,
    );
    view.render(&mut ui, rect);
    pixmap
}

/// A solid raster picture of `width` by `height`.
fn solid(width: u32, height: u32) -> Picture {
    let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
        width,
        height,
        Rgba([200, 30, 30, 255]),
    ));
    decode(encoded(&image, ImageFormat::Png), None).expect("decodes")
}

#[test]
fn every_format_decodes_to_its_size_and_name() {
    let image = DynamicImage::ImageRgba8(sample());
    let rgb = DynamicImage::ImageRgb8(image.to_rgb8());
    let cases = [
        (ImageFormat::Png, image.clone(), "PNG"),
        (ImageFormat::Jpeg, rgb.clone(), "JPEG"),
        (ImageFormat::WebP, image.clone(), "WebP"),
        (ImageFormat::Gif, image.clone(), "GIF"),
        (ImageFormat::Bmp, image.clone(), "BMP"),
        (ImageFormat::Ico, image.clone(), "ICO"),
        (ImageFormat::Tga, image.clone(), "TGA"),
        (ImageFormat::Pnm, rgb.clone(), "PNM"),
        (ImageFormat::Qoi, image.clone(), "QOI"),
        (
            ImageFormat::Hdr,
            DynamicImage::ImageRgb32F(image.to_rgb32f()),
            "HDR",
        ),
        (
            ImageFormat::Farbfeld,
            DynamicImage::ImageRgba16(image.to_rgba16()),
            "Farbfeld",
        ),
    ];
    for (format, source, name) in cases {
        let bytes = encoded(&source, format);
        // TGA has no signature: its name says what it is.
        let picture = decode(bytes, Some(format)).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(picture.size(), (6, 4), "{name}");
        assert_eq!(picture.format(), name);
        assert_eq!(
            (picture.pixmap().width(), picture.pixmap().height()),
            (6, 4)
        );
    }
    let png = decode(encoded(&image, ImageFormat::Png), None).expect("decodes");
    assert!(!png.opaque, "see-through pixels are kept");
    let pixel = png.pixmap().pixel(4, 0).expect("a pixel");
    assert_eq!(pixel.alpha(), 128);
    assert!(pixel.red() <= pixel.alpha(), "premultiplied");
    assert!(
        decode(encoded(&rgb, ImageFormat::Png), None)
            .expect("decodes")
            .opaque
    );
}

#[test]
fn a_file_is_known_by_its_type_and_read_from_disk() {
    let dir = Dir::new("load");
    let image = DynamicImage::ImageRgba8(sample());
    let png = dir.file("Shot.PNG", &encoded(&image, ImageFormat::Png));
    let tga = dir.file("old.tga", &encoded(&image, ImageFormat::Tga));
    let fake = dir.file("fake.png", b"not an image at all");
    let text = dir.file("notes.txt", b"plain words");
    for path in [&png, &tga] {
        assert!(is_image(path));
        assert_eq!(load(path).expect("loads").size(), (6, 4));
    }
    for name in [
        "a.jpg", "a.jpeg", "a.webp", "a.gif", "a.bmp", "a.ico", "a.pnm", "a.ppm", "a.pgm", "a.pbm",
        "a.pam", "a.qoi", "a.hdr", "a.dds", "a.ff", "a.svg",
    ] {
        assert!(is_image(Path::new(name)), "{name}");
    }
    for name in ["a.tiff", "a.avif", "a.heic", "notes.txt", "README"] {
        assert!(!is_image(Path::new(name)), "{name}");
    }
    assert_eq!(load(&fake), Err(ImageError::Corrupt));
    assert_eq!(load(&text), Err(ImageError::Unsupported));
    assert_eq!(
        load(&dir.0.join("missing.png")),
        Err(ImageError::Unreadable)
    );
    std::os::unix::fs::symlink(&png, dir.0.join("link.png")).expect("link");
    assert_eq!(
        load(&dir.0.join("link.png")),
        Err(ImageError::Unreadable),
        "never through a link"
    );
}

#[test]
fn every_image_type_with_an_extension_is_one_the_viewer_decodes_or_names() {
    for mime in MIME_TYPES {
        assert!(mime::is_valid(mime), "{mime}");
    }
    // Each type decoded but the icon's alias has an extension that names it.
    for mime in MIME_TYPES.iter().filter(|&&mime| mime != "image/x-icon") {
        assert!(
            [
                "png", "jpg", "webp", "gif", "bmp", "ico", "tga", "pnm", "pbm", "pgm", "ppm",
                "pam", "qoi", "hdr", "dds", "ff", "svg"
            ]
            .iter()
            .any(
                |extension| mime::mime_type_for(Path::new(&format!("a.{extension}"))).as_deref()
                    == Some(*mime)
            ),
            "{mime}"
        );
    }
}

#[test]
fn an_svg_is_drawn_sharp_and_reads_nothing_it_names() {
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="24" height="12">
        <rect width="24" height="12" fill="#3b82f6"/>
        <image width="24" height="12" xlink:href="/etc/hostname"/>
    </svg>"##;
    let picture = decode_svg(svg).expect("draws");
    assert_eq!(picture.size(), (24, 12));
    assert_eq!(picture.format(), "SVG");
    assert_eq!(
        (picture.pixmap().width(), picture.pixmap().height()),
        (2048, 1024)
    );
    assert!(picture.opaque);

    // An SVG larger than 2048px keeps its intrinsic size & aspect ratio while
    // bounding its rasterized pixmap to 2048px on the long side.
    let large = br##"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="2000">
        <rect width="4000" height="2000" fill="#10b981"/>
    </svg>"##;
    let large = decode_svg(large).expect("draws large svg");
    assert_eq!(large.size(), (4000, 2000));
    assert_eq!(
        (large.pixmap().width(), large.pixmap().height()),
        (2048, 1024)
    );

    assert_eq!(decode_svg(b"<svg"), Err(ImageError::Corrupt));
    assert_eq!(decode_svg(b"not xml"), Err(ImageError::Corrupt));
}

#[test]
fn a_picture_over_the_limits_is_refused_before_it_is_decoded() {
    // Headers alone claim the sizes: nothing that large is ever allocated.
    let header = |width: u32, height: u32| format!("P5\n{width} {height}\n255\n").into_bytes();
    let too_many = header(16_000, 5_000);
    assert_eq!(
        decode(too_many, None),
        Err(ImageError::TooLarge),
        "80M pixels"
    );
    let too_wide = header(MAX_SIDE + 1, 2);
    assert_eq!(decode(too_wide, None), Err(ImageError::TooLarge), "a side");
    let huge = header(1 << 20, 1 << 20);
    assert_eq!(decode(huge, None), Err(ImageError::TooLarge));
    let mut fits = header(4, 2);
    fits.extend([0_u8; 8]);
    assert_eq!(decode(fits, None).expect("decodes").size(), (4, 2));

    let dir = Dir::new("limits");
    let big = dir.0.join("big.png");
    let file = std::fs::File::create(&big).expect("creates");
    file.set_len(MAX_FILE_BYTES + 1).expect("sparse");
    assert_eq!(load(&big), Err(ImageError::TooLarge), "the file's size");
}

#[test]
fn a_picture_fits_without_enlarging_unless_drawn_from_shapes() {
    let view = shown(Ok(solid(400, 200)), (200, 200));
    assert!((view.scale() - 0.5).abs() < 1e-6, "fits the width");
    assert_eq!(view.zoom(), Zoom::Fit);
    assert_eq!(view.zoom_label(), "50%");
    assert!(!view.pans());

    let tiny = shown(Ok(solid(10, 10)), (200, 200));
    assert!((tiny.scale() - 1.0).abs() < 1e-6, "an icon isn't blown up");

    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="20"/>"#;
    let vector = shown(decode_svg(svg), (200, 200));
    assert!((vector.scale() - 10.0).abs() < 1e-6, "shapes fill the room");
}

#[test]
fn zoom_steps_stay_within_bounds_and_keep_the_point_under_the_pointer() {
    let mut view = shown(Ok(solid(400, 200)), (200, 200));
    view.zoom_in();
    assert!((view.scale() - 0.625).abs() < 1e-6);
    view.zoom_out();
    view.zoom_out();
    assert!((view.scale() - 0.4).abs() < 1e-6);
    view.actual_size();
    assert_eq!(view.zoom(), Zoom::Scale(1.0));
    assert!(view.pans());
    for _ in 0..40 {
        view.zoom_in();
    }
    assert!((view.scale() - MAX_ZOOM).abs() < 1e-6);
    for _ in 0..60 {
        view.zoom_out();
    }
    assert!((view.scale() - MIN_ZOOM).abs() < 1e-6);
    assert!(view.key(KEY_0, 0));
    assert_eq!(view.zoom(), Zoom::Fit);
    assert!(view.key(KEY_1, 0));
    assert_eq!(view.zoom(), Zoom::Scale(1.0));
    assert!(view.key(KEY_EQUAL, 0) && view.key(KEY_MINUS, 0));
    assert!(!view.key(KEY_EQUAL, CONTROL), "chords are the app's");

    // At 100%, the picture's point under the pointer stays under it.
    let mut view = shown(Ok(solid(400, 200)), (200, 200));
    view.actual_size();
    let pointer = (150, 100);
    let before = view.pan;
    assert!(
        view.on_scroll(pointer.0, pointer.1, (0.0, -48.0), true),
        "Ctrl+scroll zooms"
    );
    let ratio = view.scale();
    assert!(ratio > 1.0);
    // Image x under the pointer: (pointer - center - pan) / scale.
    let at = |pan: f32, scale: f32| (to_f32(pointer.0) - 100.0 - pan) / scale;
    assert!((at(before.0, 1.0) - at(view.pan.0, ratio)).abs() < 0.01);
    assert!(
        !view.on_scroll(500, 500, (0.0, -48.0), true),
        "outside the viewport"
    );

    // Ctrl + pure horizontal scroll does not break Zoom::Fit or trigger a redraw.
    let mut fit_view = shown(Ok(solid(400, 200)), (200, 200));
    assert_eq!(fit_view.zoom(), Zoom::Fit);
    assert!(!fit_view.on_scroll(100, 100, (24.0, 0.0), true));
    assert_eq!(fit_view.zoom(), Zoom::Fit);
}

#[test]
fn a_picture_larger_than_its_viewport_pans_by_drag_and_scroll_within_its_edges() {
    let mut view = shown(Ok(solid(400, 200)), (200, 200));
    assert!(
        !view.on_pointer(PointerEvent::Press {
            x: 100,
            y: 100,
            modifiers: 0
        }),
        "fits: nothing to grab"
    );
    view.actual_size();
    view.on_pointer(PointerEvent::Motion { x: 100, y: 100 });
    assert_eq!(view.cursor(), Some("grab"));
    assert!(view.on_pointer(PointerEvent::Press {
        x: 100,
        y: 100,
        modifiers: 0
    }));
    assert_eq!(view.cursor(), Some("grabbing"));
    assert!(view.on_pointer(PointerEvent::Motion { x: 60, y: 140 }));
    assert_eq!(view.pan, (-40.0, 0.0), "the height fits: it stays centered");
    view.on_pointer(PointerEvent::Motion { x: -900, y: 100 });
    assert_eq!(view.pan, (-100.0, 0.0), "no gap past its right edge");
    assert!(view.on_pointer(PointerEvent::Release { x: 0, y: 0 }));
    assert_eq!(view.cursor(), None, "let go outside");
    view.on_pointer(PointerEvent::Motion { x: 10, y: 10 });
    assert_eq!(view.cursor(), Some("grab"));

    let mut tall = shown(Ok(solid(100, 400)), (200, 200));
    tall.actual_size();
    assert!(tall.on_scroll(100, 100, (0.0, 50.0), false));
    assert_eq!(tall.pan, (0.0, -50.0), "scrolling down shows what is below");
    assert!(!shown(Ok(solid(10, 10)), (200, 200)).on_scroll(100, 100, (0.0, 50.0), false));

    // Two fingers pan across and down at once, within its edges.
    let mut large = shown(Ok(solid(400, 400)), (200, 200));
    large.actual_size();
    assert!(large.on_scroll(100, 100, (30.0, 40.0), false));
    assert_eq!(
        large.pan,
        (-30.0, -40.0),
        "scrolling right shows what is right"
    );
    assert!(large.on_scroll(100, 100, (1_000.0, 0.0), false));
    assert_eq!(large.pan, (-100.0, -40.0));
    assert!(
        !large.on_scroll(100, 100, (10.0, 0.0), false),
        "at its edge"
    );
    // With Ctrl held, a scroll down zooms rather than pans.
    assert!(large.on_scroll(100, 100, (0.0, -48.0), true));
    assert!(large.scale() > 1.0);
}

#[test]
fn a_see_through_picture_shows_the_checkerboard_and_an_error_says_why() {
    let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(100, 100, Rgba([0, 0, 0, 0])));
    let mut view = ImageView::new(decode(encoded(&image, ImageFormat::Png), None));
    let pixmap = draw(&mut view, (100, 100));
    let colors: std::collections::HashSet<_> = pixmap
        .pixels()
        .iter()
        .map(|pixel| (pixel.red(), pixel.alpha()))
        .collect();
    assert_eq!(colors.len(), 2, "two greys, fully opaque: {colors:?}");

    let mut broken = ImageView::new(Err(ImageError::Corrupt));
    let pixmap = draw(&mut broken, (300, 60));
    assert!(
        pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0),
        "says why"
    );
    assert_eq!(broken.error(), Some(ImageError::Corrupt));
    broken.zoom_in();
    assert_eq!(broken.zoom(), Zoom::Fit, "nothing to zoom");
}
