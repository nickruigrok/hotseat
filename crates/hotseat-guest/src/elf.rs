//! What an ELF file is, by its header: a program to run, or a shared
//! library that only other programs load. Files labels each, and a double
//! click runs only a program.
//!
//! An `ET_EXEC` file is a program. An `ET_DYN` file is a program when it
//! names an interpreter (`PT_INTERP`, a position-independent executable)
//! or its dynamic section flags it `DF_1_PIE` (a static one); otherwise it
//! is a shared library. Both byte orders and both classes are read, every
//! offset is bounds-checked, and at most [`MAX_PROGRAM_HEADERS`] program
//! headers and [`MAX_DYNAMIC_ENTRIES`] dynamic entries are read.

use std::fs::File;
use std::os::unix::fs::FileExt;

/// The first bytes of every ELF file.
const MAGIC: [u8; 4] = *b"\x7fELF";
/// `e_type`s.
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
/// `p_type`s.
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
/// `d_tag`s, and the flag that marks a position-independent executable.
const DT_NULL: u64 = 0;
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DF_1_PIE: u64 = 0x0800_0000;

/// The most program headers read: an interpreter, when there is one, comes
/// before every loaded segment.
const MAX_PROGRAM_HEADERS: u16 = 64;
/// The most dynamic entries read for `DT_FLAGS_1`.
const MAX_DYNAMIC_ENTRIES: u64 = 512;
/// The largest program header entry read: the 64-bit one is 56 bytes.
const MAX_PROGRAM_HEADER_SIZE: u16 = 256;

/// What an ELF file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElfKind {
    /// A program to run: `ET_EXEC`, or a position-independent executable.
    Program,
    /// A shared library: `ET_DYN` with no interpreter and no `DF_1_PIE`.
    SharedLibrary,
    /// Anything else: an object file, a core dump, or a header that
    /// doesn't hold together.
    Other,
}

/// What the ELF file `file` is, read at its offsets; `None` when it isn't
/// one.
pub(crate) fn kind_of(file: &File) -> Option<ElfKind> {
    classify(|offset, buf| file.read_exact_at(buf, offset).is_ok())
}

/// What the ELF image `bytes` is; `None` when it isn't one.
#[cfg(test)]
pub(crate) fn kind_of_bytes(bytes: &[u8]) -> Option<ElfKind> {
    classify(|offset, buf| {
        let Some(slice) = usize::try_from(offset)
            .ok()
            .and_then(|start| bytes.get(start..start.checked_add(buf.len())?))
        else {
            return false;
        };
        buf.copy_from_slice(slice);
        true
    })
}

/// The class and byte order an ELF header says its fields are in.
#[derive(Debug, Clone, Copy)]
struct Layout {
    wide: bool,
    big_endian: bool,
}

impl Layout {
    fn u16(self, bytes: &[u8], at: usize) -> Option<u16> {
        let bytes: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
        Some(if self.big_endian {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    fn u32(self, bytes: &[u8], at: usize) -> Option<u32> {
        let bytes: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn u64(self, bytes: &[u8], at: usize) -> Option<u64> {
        let bytes: [u8; 8] = bytes.get(at..at + 8)?.try_into().ok()?;
        Some(if self.big_endian {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }

    /// A word: 8 bytes wide, else 4.
    fn word(self, bytes: &[u8], at: usize) -> Option<u64> {
        if self.wide {
            self.u64(bytes, at)
        } else {
            self.u32(bytes, at).map(u64::from)
        }
    }
}

/// What an ELF file is, its bytes read through `read`, which fills a
/// buffer from an offset or says it can't.
fn classify(mut read: impl FnMut(u64, &mut [u8]) -> bool) -> Option<ElfKind> {
    let mut header = [0; 64];
    if !read(0, &mut header[..4]) || header[..4] != MAGIC {
        return None;
    }
    // An ELF file cut short is one, but not one to run.
    if !read(4, &mut header[4..52]) {
        return Some(ElfKind::Other);
    }
    let layout = Layout {
        wide: match header[4] {
            1 => false,
            2 => true,
            _ => return Some(ElfKind::Other),
        },
        big_endian: match header[5] {
            1 => false,
            2 => true,
            _ => return Some(ElfKind::Other),
        },
    };
    if layout.wide && !read(52, &mut header[52..]) {
        return Some(ElfKind::Other);
    }
    match layout.u16(&header, 16) {
        Some(ET_EXEC) => return Some(ElfKind::Program),
        Some(ET_DYN) => {}
        _ => return Some(ElfKind::Other),
    }
    let (phoff, phentsize, phnum) = if layout.wide {
        (
            layout.u64(&header, 32),
            layout.u16(&header, 54),
            layout.u16(&header, 56),
        )
    } else {
        (
            layout.u32(&header, 28).map(u64::from),
            layout.u16(&header, 42),
            layout.u16(&header, 44),
        )
    };
    let (Some(phoff), Some(phentsize), Some(phnum)) = (phoff, phentsize, phnum) else {
        return Some(ElfKind::Other);
    };
    let entry_size = if layout.wide { 56 } else { 32 };
    if !(entry_size..=MAX_PROGRAM_HEADER_SIZE).contains(&phentsize) {
        return Some(ElfKind::Other);
    }
    let mut table = vec![0; usize::from(phentsize) * usize::from(phnum.min(MAX_PROGRAM_HEADERS))];
    if !read(phoff, &mut table) {
        return Some(ElfKind::Other);
    }
    let mut dynamic = None;
    for entry in table.chunks_exact(usize::from(phentsize)) {
        match layout.u32(entry, 0) {
            Some(PT_INTERP) => return Some(ElfKind::Program),
            Some(PT_DYNAMIC) => {
                let (offset, size) = if layout.wide {
                    (layout.u64(entry, 8), layout.u64(entry, 32))
                } else {
                    (
                        layout.u32(entry, 4).map(u64::from),
                        layout.u32(entry, 16).map(u64::from),
                    )
                };
                dynamic = offset.zip(size);
            }
            _ => {}
        }
    }
    let pie = dynamic.is_some_and(|(offset, size)| flags_pie(&mut read, layout, offset, size));
    Some(if pie {
        ElfKind::Program
    } else {
        ElfKind::SharedLibrary
    })
}

/// Whether the dynamic section of `size` bytes at `offset` flags a
/// position-independent executable.
fn flags_pie(
    read: &mut impl FnMut(u64, &mut [u8]) -> bool,
    layout: Layout,
    offset: u64,
    size: u64,
) -> bool {
    let entry: u64 = if layout.wide { 16 } else { 8 };
    let count = (size / entry).min(MAX_DYNAMIC_ENTRIES);
    let Ok(length) = usize::try_from(count * entry) else {
        return false;
    };
    let mut section = vec![0; length];
    if !read(offset, &mut section) {
        return false;
    }
    let half = usize::try_from(entry / 2).unwrap_or(4);
    for pair in section.chunks_exact(2 * half) {
        let (Some(tag), Some(value)) = (layout.word(pair, 0), layout.word(pair, half)) else {
            return false;
        };
        match tag {
            DT_NULL => return false,
            DT_FLAGS_1 => return value & DF_1_PIE != 0,
            _ => {}
        }
    }
    false
}

/// Synthetic ELF images, for tests.
#[cfg(test)]
pub(crate) mod testing {
    /// An ELF image of `e_type`, 64-bit unless `!wide`, big-endian when
    /// `big_endian`, its program headers of `p_types` right after its
    /// header; a `PT_DYNAMIC` one points at a dynamic section holding
    /// `DT_FLAGS_1` of `flags_1`.
    pub(crate) fn image(
        wide: bool,
        big_endian: bool,
        e_type: u16,
        p_types: &[u32],
        flags_1: u64,
    ) -> Vec<u8> {
        let put = |out: &mut Vec<u8>, value: u64, width: usize| {
            let bytes = value.to_be_bytes();
            let bytes = &bytes[8 - width..];
            if big_endian {
                out.extend_from_slice(bytes);
            } else {
                out.extend(bytes.iter().rev());
            }
        };
        let word = if wide { 8 } else { 4 };
        let (header_size, entry_size) = if wide { (64, 56) } else { (52, 32) };
        let table = header_size;
        let dynamic = table + entry_size * p_types.len();
        let mut out = b"\x7fELF".to_vec();
        out.extend_from_slice(&[if wide { 2 } else { 1 }, if big_endian { 2 } else { 1 }, 1]);
        out.resize(16, 0);
        put(&mut out, u64::from(e_type), 2);
        put(&mut out, 0xb7, 2);
        put(&mut out, 1, 4);
        put(&mut out, 0, word); // e_entry
        put(&mut out, table as u64, word); // e_phoff
        put(&mut out, 0, word); // e_shoff
        put(&mut out, 0, 4); // e_flags
        put(&mut out, header_size as u64, 2);
        put(&mut out, entry_size as u64, 2);
        put(&mut out, p_types.len() as u64, 2);
        out.resize(header_size, 0);
        for &p_type in p_types {
            let start = out.len();
            put(&mut out, u64::from(p_type), 4);
            if wide {
                put(&mut out, 0, 4); // p_flags
            }
            put(&mut out, dynamic as u64, word); // p_offset
            put(&mut out, 0, word); // p_vaddr
            put(&mut out, 0, word); // p_paddr
            put(&mut out, 4 * word as u64, word); // p_filesz
            out.resize(start + entry_size, 0);
        }
        put(&mut out, 0x6fff_fffb, word);
        put(&mut out, flags_1, word);
        put(&mut out, 0, word);
        put(&mut out, 0, word);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::image;
    use super::*;

    #[test]
    fn a_program_is_known_from_a_library_in_every_class_and_byte_order() {
        for wide in [false, true] {
            for big_endian in [false, true] {
                let kind = |e_type, p_types: &[u32], flags_1| {
                    kind_of_bytes(&image(wide, big_endian, e_type, p_types, flags_1))
                };
                let case = format!("wide {wide}, big-endian {big_endian}");
                assert_eq!(kind(ET_EXEC, &[], 0), Some(ElfKind::Program), "{case}");
                assert_eq!(
                    kind(ET_DYN, &[6, PT_INTERP, 1], 0),
                    Some(ElfKind::Program),
                    "PIE, {case}"
                );
                assert_eq!(
                    kind(ET_DYN, &[1, PT_DYNAMIC], DF_1_PIE),
                    Some(ElfKind::Program),
                    "static PIE, {case}"
                );
                assert_eq!(
                    kind(ET_DYN, &[1, PT_DYNAMIC], 0x1),
                    Some(ElfKind::SharedLibrary),
                    "library, {case}"
                );
                assert_eq!(kind(ET_DYN, &[], 0), Some(ElfKind::SharedLibrary), "{case}");
                assert_eq!(kind(1, &[], 0), Some(ElfKind::Other), "object, {case}");
            }
        }
    }

    #[test]
    fn short_corrupt_and_foreign_files_are_never_programs() {
        assert_eq!(kind_of_bytes(b""), None);
        assert_eq!(kind_of_bytes(b"\x7fEL"), None);
        assert_eq!(kind_of_bytes(b"#!/bin/sh\necho hi\n"), None);
        let pie = image(true, false, ET_DYN, &[PT_INTERP], 0);
        // Cut inside the header, and inside the program headers.
        assert_eq!(kind_of_bytes(&pie[..40]), Some(ElfKind::Other));
        assert_eq!(kind_of_bytes(&pie[..80]), Some(ElfKind::Other));
        // An unknown class or byte order.
        let mut odd = pie.clone();
        odd[4] = 9;
        assert_eq!(kind_of_bytes(&odd), Some(ElfKind::Other));
        let mut odd = pie.clone();
        odd[5] = 0;
        assert_eq!(kind_of_bytes(&odd), Some(ElfKind::Other));
        // A program header entry too small, or one claiming to be huge.
        let mut odd = pie.clone();
        odd[54] = 8;
        assert_eq!(kind_of_bytes(&odd), Some(ElfKind::Other));
        let mut odd = pie.clone();
        odd[54..56].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(kind_of_bytes(&odd), Some(ElfKind::Other));
        // A table far past the file's end.
        let mut odd = pie;
        odd[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(kind_of_bytes(&odd), Some(ElfKind::Other));
        // A dynamic section past the file's end is a library's.
        let mut library = image(true, false, ET_DYN, &[PT_DYNAMIC], DF_1_PIE);
        library.truncate(library.len() - 8);
        assert_eq!(kind_of_bytes(&library), Some(ElfKind::SharedLibrary));
    }
}
