//! `wl_shm` pools and buffers: pixels an app shares with the compositor
//! through a file.
//!
//! The compositor copies a buffer's pixels out with `pread` when the app
//! commits it, rather than mapping the pool. An app may shrink its file
//! under a mapping at any time, and reading the mapping then faults with
//! `SIGBUS`, which would take PID 1 and the whole Seat down. A read past the
//! file's end only comes back short, and the app is disconnected with a
//! protocol error. The copy also means the shell never sees pixels the app
//! is still drawing, and the buffer is released at once.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tiny_skia::Pixmap;
use wayland_server::protocol::wl_shm;

/// The largest buffer side accepted, which bounds what a commit copies.
pub(super) const MAX_BUFFER_SIDE: i32 = 8192;
/// The most pixels one buffer may hold: a 4096 by 4096 screen, 64 MiB.
pub(super) const MAX_BUFFER_PIXELS: u64 = 4096 * 4096;
/// The most bytes one read of a buffer takes into memory. A buffer is read
/// in chunks of whole rows, so a huge stride (rows far apart in a sparse
/// file) never allocates more than this, or one row.
pub(super) const MAX_READ_CHUNK: usize = 256 * 1024;

const BYTES_PER_PIXEL: u64 = 4;

/// A `wl_shm` request the protocol refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShmError {
    /// The `wl_shm` error.
    pub(super) code: wl_shm::Error,
    /// Why, for the app's log.
    pub(super) message: String,
}

impl ShmError {
    fn new(code: wl_shm::Error, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// A buffer's pixel layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PixelFormat {
    /// Premultiplied BGRA bytes in memory.
    Argb8888,
    /// BGR bytes and one ignored byte: opaque.
    Xrgb8888,
}

impl PixelFormat {
    /// The format `wl_shm` names, if the compositor reads it.
    pub(super) fn from_wire(format: wl_shm::Format) -> Option<Self> {
        match format {
            wl_shm::Format::Argb8888 => Some(Self::Argb8888),
            wl_shm::Format::Xrgb8888 => Some(Self::Xrgb8888),
            _ => None,
        }
    }
}

/// An app's shared-memory pool.
#[derive(Debug)]
pub(super) struct Pool {
    file: File,
    /// The size the app declared; it only grows.
    size: AtomicU64,
}

impl Pool {
    /// A pool of `size` bytes in `fd`, which must be a regular file at
    /// least that long.
    pub(super) fn new(fd: OwnedFd, size: i32) -> Result<Self, ShmError> {
        let size = u64::try_from(size)
            .ok()
            .filter(|&size| size > 0)
            .ok_or_else(|| {
                ShmError::new(wl_shm::Error::InvalidStride, "pool size must be positive")
            })?;
        let file = File::from(fd);
        let metadata = file
            .metadata()
            .map_err(|error| ShmError::new(wl_shm::Error::InvalidFd, error.to_string()))?;
        if !metadata.is_file() || metadata.len() < size {
            return Err(ShmError::new(
                wl_shm::Error::InvalidFd,
                "the pool must be a regular file at least as long as its size",
            ));
        }
        Ok(Self {
            file,
            size: AtomicU64::new(size),
        })
    }

    /// Grows the pool to `size` bytes.
    pub(super) fn resize(&self, size: i32) -> Result<(), ShmError> {
        let size = u64::try_from(size).unwrap_or(0);
        if size < self.size.load(Ordering::Acquire) {
            return Err(ShmError::new(
                wl_shm::Error::InvalidStride,
                "a pool can only grow",
            ));
        }
        self.size.store(size, Ordering::Release);
        Ok(())
    }
}

/// Where a buffer's pixels are in its pool, checked against the pool.
#[derive(Debug)]
pub(super) struct BufferSpec {
    pool: Arc<Pool>,
    offset: u64,
    width: u32,
    height: u32,
    stride: u64,
    format: PixelFormat,
}

impl BufferSpec {
    /// Whether every pixel of the buffer is opaque, as its format says.
    pub(super) fn is_opaque(&self) -> bool {
        self.format == PixelFormat::Xrgb8888
    }

    /// A buffer of `width` by `height` pixels, `stride` bytes per row, at
    /// `offset` in `pool`.
    pub(super) fn new(
        pool: Arc<Pool>,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: PixelFormat,
    ) -> Result<Self, ShmError> {
        let invalid = |message: &str| ShmError::new(wl_shm::Error::InvalidStride, message);
        if !(1..=MAX_BUFFER_SIDE).contains(&width) || !(1..=MAX_BUFFER_SIDE).contains(&height) {
            return Err(invalid("buffer sides must be 1 to 8192 pixels"));
        }
        if u64::from(width.unsigned_abs()) * u64::from(height.unsigned_abs()) > MAX_BUFFER_PIXELS {
            return Err(invalid("a buffer may hold at most 4096 by 4096 pixels"));
        }
        let (Ok(offset), Ok(width), Ok(height), Ok(stride)) = (
            u64::try_from(offset),
            u32::try_from(width),
            u32::try_from(height),
            u64::try_from(stride),
        ) else {
            return Err(invalid("offset and stride must not be negative"));
        };
        let row = u64::from(width) * BYTES_PER_PIXEL;
        if stride < row {
            return Err(invalid("stride is shorter than a row"));
        }
        let end = stride
            .checked_mul(u64::from(height) - 1)
            .and_then(|rows| rows.checked_add(row))
            .and_then(|span| span.checked_add(offset));
        if end.is_none_or(|end| end > pool.size.load(Ordering::Acquire)) {
            return Err(invalid("the buffer reaches past the end of its pool"));
        }
        Ok(Self {
            pool,
            offset,
            width,
            height,
            stride,
            format,
        })
    }

    /// Width in pixels.
    pub(super) const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub(super) const fn height(&self) -> u32 {
        self.height
    }

    /// Copies `rows` of the buffer into `into`, a pixmap of the buffer's
    /// size, as premultiplied RGBA. `scratch` is reused between reads and
    /// never grows past [`MAX_READ_CHUNK`] or one row, whatever the stride.
    ///
    /// # Errors
    ///
    /// When the file is shorter than the pool the app declared.
    pub(super) fn read_rows(
        &self,
        rows: Range<u32>,
        into: &mut Pixmap,
        scratch: &mut Vec<u8>,
    ) -> io::Result<()> {
        let rows = rows.start.min(self.height)..rows.end.min(self.height);
        if rows.is_empty() || (into.width(), into.height()) != (self.width, self.height) {
            return Ok(());
        }
        let row_bytes = usize::try_from(u64::from(self.width) * BYTES_PER_PIXEL)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let stride = usize::try_from(self.stride).map_err(|_| io::ErrorKind::InvalidInput)?;
        // Rows per read: as many as fit the chunk, and at least one.
        let per_read = MAX_READ_CHUNK.saturating_sub(row_bytes) / stride + 1;
        let opaque = self.format == PixelFormat::Xrgb8888;
        let data = into.data_mut();
        let mut row = rows.start;
        while row < rows.end {
            let count = per_read.min(usize::try_from(rows.end - row).unwrap_or(usize::MAX));
            let span = stride * (count - 1) + row_bytes;
            scratch.clear();
            scratch.resize(span, 0);
            self.pool
                .file
                .read_exact_at(scratch, self.offset + self.stride * u64::from(row))?;
            let first = usize::try_from(row).map_err(|_| io::ErrorKind::InvalidInput)?;
            for index in 0..count {
                let source = &scratch[index * stride..index * stride + row_bytes];
                let start = (first + index) * row_bytes;
                let Some(target) = data.get_mut(start..start + row_bytes) else {
                    return Ok(());
                };
                convert_row(source, target, opaque);
            }
            row = row.saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
        }
        Ok(())
    }
}

/// Little-endian ARGB (`B G R A` bytes, premultiplied) to premultiplied
/// RGBA, with no channel above its alpha so the pixel stays valid. An
/// opaque row, which almost every app draws, is a plain swizzle: a loop
/// with no branch or clamp, which the compiler vectorizes.
fn convert_row(source: &[u8], target: &mut [u8], opaque: bool) {
    let pixels = source
        .as_chunks::<4>()
        .0
        .iter()
        .zip(target.as_chunks_mut::<4>().0);
    if opaque {
        for (from, to) in pixels {
            *to = [from[2], from[1], from[0], 255];
        }
    } else {
        for (from, to) in pixels {
            let alpha = from[3];
            *to = [
                from[2].min(alpha),
                from[1].min(alpha),
                from[0].min(alpha),
                alpha,
            ];
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn pool_file(bytes: &[u8]) -> OwnedFd {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "hotseat-shm-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");
        std::fs::remove_file(&path).expect("unlink");
        file.write_all(bytes).expect("write");
        OwnedFd::from(file)
    }

    #[test]
    fn buffers_are_read_as_premultiplied_rgba() {
        // Two 2x1 rows with an 12-byte stride: BGRA in memory.
        let bytes = [
            10, 20, 30, 255, 1, 2, 3, 2, 0, 0, 0, 0, // row 0 and padding
            40, 50, 60, 0, 7, 8, 9, 128, 0, 0, 0, 0, // row 1 and padding
        ];
        let pool = Arc::new(Pool::new(pool_file(&bytes), 24).expect("pool"));
        let argb =
            BufferSpec::new(Arc::clone(&pool), 0, 2, 2, 12, PixelFormat::Argb8888).expect("buffer");
        let mut pixmap = Pixmap::new(2, 2).expect("pixmap");
        let mut scratch = Vec::new();
        argb.read_rows(0..2, &mut pixmap, &mut scratch)
            .expect("reads");
        assert_eq!(
            pixmap.data(),
            [30, 20, 10, 255, 2, 2, 1, 2, 0, 0, 0, 0, 9, 8, 7, 128]
        );

        let xrgb = BufferSpec::new(pool, 12, 2, 1, 12, PixelFormat::Xrgb8888).expect("buffer");
        let mut pixmap = Pixmap::new(2, 1).expect("pixmap");
        xrgb.read_rows(0..1, &mut pixmap, &mut scratch)
            .expect("reads");
        assert_eq!(pixmap.data(), [60, 50, 40, 255, 9, 8, 7, 255]);
    }

    #[test]
    fn rows_convert_at_the_edges_of_each_channel() {
        // B G R A: black, white, the extremes, and channels at, below and
        // above their alpha.
        let source = [
            0, 0, 0, 0, //
            255, 255, 255, 255, //
            0, 128, 255, 0, //
            255, 0, 1, 1, //
            100, 200, 50, 100, //
        ];
        let mut target = [9; 20];

        // An opaque row ignores the fourth byte and keeps every channel.
        convert_row(&source, &mut target, true);
        assert_eq!(
            target,
            [
                0, 0, 0, 255, //
                255, 255, 255, 255, //
                255, 128, 0, 255, //
                1, 0, 255, 255, //
                50, 200, 100, 255, //
            ]
        );

        // One with alpha keeps it and holds each channel at or below it.
        convert_row(&source, &mut target, false);
        assert_eq!(
            target,
            [
                0, 0, 0, 0, //
                255, 255, 255, 255, //
                0, 0, 0, 0, //
                1, 0, 1, 1, //
                50, 100, 100, 100, //
            ]
        );

        // A trailing partial pixel and a short target are left alone.
        let mut short = [9; 6];
        convert_row(&source[..7], &mut short, true);
        assert_eq!(short, [0, 0, 0, 255, 9, 9]);
    }

    #[test]
    fn out_of_bounds_buffers_are_refused() {
        let pool = Arc::new(Pool::new(pool_file(&[0; 64]), 64).expect("pool"));
        let refused = [
            (0, 0, 1, 4),
            (0, 1, 0, 4),
            (0, 1, 1, 3),
            (-1, 1, 1, 4),
            (0, 1, 1, -4),
            (60, 2, 1, 8),
            (0, 4, 5, 16),
            (0, MAX_BUFFER_SIDE + 1, 1, (MAX_BUFFER_SIDE + 1) * 4),
            (i32::MAX, 1, 1, 4),
            (0, 1, MAX_BUFFER_SIDE, i32::MAX),
            // Each side fits, but not the pixels together.
            (0, MAX_BUFFER_SIDE, 4097, MAX_BUFFER_SIDE * 4),
        ];
        for (offset, width, height, stride) in refused {
            let error = BufferSpec::new(
                Arc::clone(&pool),
                offset,
                width,
                height,
                stride,
                PixelFormat::Argb8888,
            )
            .expect_err("refused");
            assert_eq!(error.code, wl_shm::Error::InvalidStride);
        }
        assert!(BufferSpec::new(pool, 0, 4, 4, 16, PixelFormat::Argb8888).is_ok());
    }

    #[test]
    fn pools_must_fit_their_file_and_only_grow() {
        assert_eq!(
            Pool::new(pool_file(&[0; 8]), 16)
                .expect_err("too short")
                .code,
            wl_shm::Error::InvalidFd
        );
        assert_eq!(
            Pool::new(pool_file(&[0; 8]), 0).expect_err("empty").code,
            wl_shm::Error::InvalidStride
        );
        let pool = Pool::new(pool_file(&[0; 8]), 8).expect("pool");
        assert!(pool.resize(4).is_err());
        assert!(pool.resize(16).is_ok());
    }

    #[test]
    fn a_huge_stride_reads_row_by_row_without_a_huge_buffer() {
        // One pixel per row, rows 256 KiB apart: the pool spans 2 GiB of a
        // sparse file, which must not become 2 GiB of memory.
        let (width, height, stride) = (1, MAX_BUFFER_SIDE, 256 * 1024);
        let len = stride * (height - 1) + 4;
        let fd = pool_file(&[]);
        let file = File::from(fd.try_clone().expect("dup"));
        file.set_len(u64::try_from(len).expect("len"))
            .expect("sparse");
        let last = u64::try_from(stride * (height - 1)).expect("offset");
        file.write_all_at(&[1, 2, 3, 255], last).expect("last row");
        let pool = Arc::new(Pool::new(fd, len).expect("pool"));
        let buffer =
            BufferSpec::new(pool, 0, width, height, stride, PixelFormat::Argb8888).expect("buffer");
        let mut pixmap = Pixmap::new(1, 8192).expect("pixmap");
        let mut scratch = Vec::new();
        buffer
            .read_rows(0..8192, &mut pixmap, &mut scratch)
            .expect("reads");
        assert!(
            scratch.capacity() <= MAX_READ_CHUNK,
            "{}",
            scratch.capacity()
        );
        assert_eq!(pixmap.data()[..4], [0, 0, 0, 0]);
        assert_eq!(pixmap.data()[pixmap.data().len() - 4..], [3, 2, 1, 255]);
    }

    #[test]
    fn rows_in_many_chunks_land_where_they_belong() {
        // 2048-pixel rows, tightly packed: several reads of whole rows.
        let (width, height) = (2048_i32, 96_i32);
        let row = usize::try_from(width * 4).expect("row");
        let mut bytes = vec![0; row * usize::try_from(height).expect("height")];
        for (index, pixel) in bytes.chunks_exact_mut(row).enumerate() {
            pixel[..4].copy_from_slice(&[u8::try_from(index).expect("row index"), 0, 0, 255]);
        }
        let pool = Arc::new(
            Pool::new(pool_file(&bytes), i32::try_from(bytes.len()).expect("len")).expect("pool"),
        );
        let buffer = BufferSpec::new(pool, 0, width, height, width * 4, PixelFormat::Argb8888)
            .expect("buffer");
        let mut pixmap = Pixmap::new(2048, 96).expect("pixmap");
        let mut scratch = Vec::new();
        buffer
            .read_rows(0..96, &mut pixmap, &mut scratch)
            .expect("reads");
        for index in 0..96 {
            let at = index * row;
            assert_eq!(
                pixmap.data()[at..at + 4],
                [0, 0, u8::try_from(index).expect("row index"), 255]
            );
        }
    }

    #[test]
    fn a_file_shrunk_under_its_pool_fails_the_read_instead_of_faulting() {
        let fd = pool_file(&[0; 64]);
        let file = File::from(fd.try_clone().expect("dup"));
        let pool = Arc::new(Pool::new(fd, 64).expect("pool"));
        let buffer = BufferSpec::new(pool, 0, 4, 4, 16, PixelFormat::Argb8888).expect("buffer");
        file.set_len(8).expect("shrink");
        let mut pixmap = Pixmap::new(4, 4).expect("pixmap");
        assert!(
            buffer
                .read_rows(0..4, &mut pixmap, &mut Vec::new())
                .is_err()
        );
    }
}
