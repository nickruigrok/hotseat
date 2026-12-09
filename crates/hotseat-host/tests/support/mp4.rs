//! A strict ISO BMFF reader for tests: every box fills its parent exactly,
//! each track's tables agree with each other, and every sample lies inside
//! the `mdat`.

/// Boxes that hold only other boxes.
const CONTAINERS: [&str; 7] = ["moov", "trak", "edts", "mdia", "minf", "dinf", "stbl"];

/// A parsed file.
pub(crate) struct Mp4<'a> {
    top: Vec<(String, &'a [u8])>,
    /// Where the `mdat`'s payload lies in the file.
    mdat: std::ops::Range<usize>,
    /// How long the movie plays, in milliseconds.
    duration_ms: u64,
}

/// One `avc1` sample entry.
pub(crate) struct Avc {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) profile: u8,
    pub(crate) compatibility: u8,
    pub(crate) level: u8,
    pub(crate) sps: Vec<u8>,
    pub(crate) pps: Vec<u8>,
}

/// `dOps`: channels, pre-skip, input rate, gain and mapping family.
pub(crate) type Opus = (u8, u16, u32, i16, u8);

/// An `elst` entry: its duration in movie ticks (ms), and where in the
/// media it plays from, in the track's ticks, or `None` for an empty edit.
pub(crate) type Edit = (u64, Option<u64>);

/// One track, its tables expanded per sample.
pub(crate) struct Track {
    pub(crate) timescale: u32,
    pub(crate) durations: Vec<u32>,
    pub(crate) syncs: Option<Vec<u32>>,
    pub(crate) avc: Option<Avc>,
    /// `dOps`: channels, pre-skip, input rate, gain and mapping family.
    pub(crate) opus: Option<Opus>,
    /// Its edit list, if it has one.
    pub(crate) edits: Option<Vec<Edit>>,
    /// How long it plays in the movie, in milliseconds.
    pub(crate) presented_ms: u64,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
}

fn kind(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("a box type is ASCII")
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(data[at..at + 2].try_into().expect("two bytes"))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(data[at..at + 8].try_into().expect("eight bytes"))
}

/// The boxes in `data`, which they must fill exactly, with each one's
/// offset in `data`.
fn split(data: &[u8]) -> Vec<(String, usize, &[u8])> {
    let mut boxes = Vec::new();
    let mut at = 0;
    while at < data.len() {
        assert!(data.len() - at >= 8, "a box header is cut");
        let size = u32_at(data, at);
        let (header, size) = match size {
            1 => (16, usize::try_from(u64_at(data, at + 8)).expect("fits")),
            0 => (8, data.len() - at),
            size => (8, size as usize),
        };
        assert!(size >= header, "a box smaller than its header");
        assert!(at + size <= data.len(), "a box runs past its parent");
        boxes.push((
            kind(&data[at + 4..at + 8]),
            at + header,
            &data[at + header..at + size],
        ));
        at += size;
    }
    boxes
}

/// A full box's version and its body after the version and flags.
fn full(body: &[u8]) -> (u8, &[u8]) {
    (body[0], &body[4..])
}

/// A movie, track or media header's version and its body after the
/// version and flags, `v0_len` bytes long in version 0 and 12 more in
/// version 1, where its three time fields are 64 bits (ISO/IEC 14496-12,
/// 8.2.2, 8.3.2, 8.4.2).
fn header(body: &[u8], v0_len: usize) -> (u8, &[u8]) {
    let (version, body) = full(body);
    let len = match version {
        0 => v0_len,
        1 => v0_len + 12,
        _ => panic!("a header of version {version}"),
    };
    assert_eq!(body.len(), len, "a version {version} header's length");
    (version, body)
}

/// A version 0 or 1 header's duration `at` bytes into its version 0
/// layout, where its creation and modification times are 32 bits, not 64.
/// Version 0's all ones would mean the duration is unknown.
fn header_time(version: u8, body: &[u8], at: usize) -> u64 {
    if version == 1 {
        u64_at(body, at + 8)
    } else {
        let duration = u32_at(body, at);
        assert!(duration < u32::MAX, "a version 0 duration of all ones");
        u64::from(duration)
    }
}

fn child<'a>(boxes: &[(String, usize, &'a [u8])], name: &str) -> &'a [u8] {
    let mut found = boxes.iter().filter(|(kind, ..)| kind == name);
    let (_, _, body) = found.next().unwrap_or_else(|| panic!("no {name} box"));
    assert!(found.next().is_none(), "two {name} boxes");
    body
}

fn maybe<'a>(boxes: &[(String, usize, &'a [u8])], name: &str) -> Option<&'a [u8]> {
    boxes
        .iter()
        .find(|(kind, ..)| kind == name)
        .map(|(_, _, body)| *body)
}

/// Walks every container, so every box in the file is checked to fit.
fn check_tree(boxes: &[(String, usize, &[u8])]) {
    for (kind, _, body) in boxes {
        if CONTAINERS.contains(&kind.as_str()) {
            check_tree(&split(body));
        }
    }
}

impl<'a> Mp4<'a> {
    pub(crate) fn parse(file: &'a [u8]) -> Self {
        let boxes = split(file);
        check_tree(&boxes);
        let (_, mdat_at, mdat) = boxes
            .iter()
            .find(|(kind, ..)| kind == "mdat")
            .expect("an mdat");
        let ftyp = child(&boxes, "ftyp");
        assert_eq!(&ftyp[..4], b"isom");
        let (version, mvhd) = header(child(&split(child(&boxes, "moov")), "mvhd"), 96);
        let timescale = if version == 1 {
            u32_at(mvhd, 16)
        } else {
            u32_at(mvhd, 8)
        };
        assert_eq!(timescale, 1000);
        let duration_ms = header_time(version, mvhd, 12);
        Self {
            duration_ms,
            mdat: *mdat_at..*mdat_at + mdat.len(),
            top: boxes
                .into_iter()
                .map(|(kind, _, body)| (kind, body))
                .collect(),
        }
    }

    /// How long the movie plays, in milliseconds: its longest track.
    pub(crate) fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// The top-level boxes, in order.
    pub(crate) fn top_level(&self) -> Vec<&str> {
        self.top.iter().map(|(kind, _)| kind.as_str()).collect()
    }

    /// The one track whose handler is `handler`, such as `vide` or `soun`.
    pub(crate) fn track(&self, handler: &str) -> Track {
        let (_, moov) = self
            .top
            .iter()
            .find(|(kind, _)| kind == "moov")
            .expect("a moov");
        let mut tracks = split(moov)
            .into_iter()
            .filter(|(kind, ..)| kind == "trak")
            .map(|(_, _, trak)| self.read_track(trak))
            .filter(|(kind, _)| kind == handler);
        let (_, track) = tracks
            .next()
            .unwrap_or_else(|| panic!("no {handler} track"));
        assert!(tracks.next().is_none(), "two {handler} tracks");
        track
    }

    fn read_track(&self, trak: &[u8]) -> (String, Track) {
        let trak = split(trak);
        let mdia = split(child(&trak, "mdia"));
        let (version, mdhd) = header(child(&mdia, "mdhd"), 20);
        let timescale = if version == 1 {
            u32_at(mdhd, 16)
        } else {
            u32_at(mdhd, 8)
        };
        let (_, hdlr) = full(child(&mdia, "hdlr"));
        let handler = kind(&hdlr[4..8]);
        let minf = split(child(&mdia, "minf"));
        let dinf = split(child(&minf, "dinf"));
        let (_, dref) = full(child(&dinf, "dref"));
        assert_eq!(u32_at(dref, 0), 1);
        let stbl = split(child(&minf, "stbl"));

        let (entries, avc, opus) = sample_entries(&stbl);

        let (_, time_table) = full(child(&stbl, "stts"));
        let mut durations = Vec::new();
        for run in 0..u32_at(time_table, 0) as usize {
            let count = u32_at(time_table, 4 + run * 8);
            let delta = u32_at(time_table, 8 + run * 8);
            assert!(delta > 0, "a sample lasts no time");
            durations.extend(std::iter::repeat_n(delta, count as usize));
        }
        let syncs = maybe(&stbl, "stss").map(|stss| {
            let (_, stss) = full(stss);
            (0..u32_at(stss, 0) as usize)
                .map(|index| u32_at(stss, 4 + index * 4))
                .collect::<Vec<_>>()
        });
        let (_, stsz) = full(child(&stbl, "stsz"));
        assert_eq!(u32_at(stsz, 0), 0, "sizes per sample");
        let sizes: Vec<u32> = (0..u32_at(stsz, 4) as usize)
            .map(|index| u32_at(stsz, 8 + index * 4))
            .collect();
        assert_eq!(sizes.len(), durations.len(), "stsz and stts agree");
        if let Some(syncs) = &syncs {
            assert!(syncs.windows(2).all(|pair| pair[0] < pair[1]));
            assert!(
                syncs
                    .iter()
                    .all(|&sync| sync >= 1 && sync as usize <= sizes.len())
            );
        }

        let offsets = self.sample_offsets(&stbl, &sizes, entries);

        let media_ticks: u64 = durations.iter().map(|&duration| u64::from(duration)).sum();
        assert_eq!(
            header_time(version, mdhd, 12),
            media_ticks,
            "mdhd and stts agree"
        );
        let edits = maybe(&trak, "edts").map(|edts| read_edits(&split(edts), media_ticks));
        let (tkhd_version, tkhd) = header(child(&trak, "tkhd"), 80);
        let presented_ms = header_time(tkhd_version, tkhd, 16);
        let expected = edits.as_ref().map_or(
            u128::from(media_ticks) * 1000 / u128::from(timescale),
            |edits| {
                edits
                    .iter()
                    .map(|&(duration, _)| u128::from(duration))
                    .sum()
            },
        );
        assert_eq!(
            u128::from(presented_ms),
            expected,
            "tkhd and the media agree"
        );
        (
            handler,
            Track {
                timescale,
                durations,
                syncs,
                avc,
                opus,
                edits,
                presented_ms,
                sizes,
                offsets,
            },
        )
    }

    /// Where each sample starts, from the chunk offsets and `stsc`, every
    /// one inside the `mdat`.
    fn sample_offsets(
        &self,
        stbl: &[(String, usize, &[u8])],
        sizes: &[u32],
        entries: usize,
    ) -> Vec<u64> {
        let chunks: Vec<u64> = if let Some(stco) = maybe(stbl, "stco") {
            let (_, stco) = full(stco);
            (0..u32_at(stco, 0) as usize)
                .map(|index| u64::from(u32_at(stco, 4 + index * 4)))
                .collect()
        } else {
            let (_, co64) = full(child(stbl, "co64"));
            (0..u32_at(co64, 0) as usize)
                .map(|index| u64_at(co64, 4 + index * 8))
                .collect()
        };
        let (_, stsc) = full(child(stbl, "stsc"));
        let runs: Vec<(u32, u32, u32)> = (0..u32_at(stsc, 0) as usize)
            .map(|index| {
                (
                    u32_at(stsc, 4 + index * 12),
                    u32_at(stsc, 8 + index * 12),
                    u32_at(stsc, 12 + index * 12),
                )
            })
            .collect();
        assert_eq!(runs.first().map(|run| run.0), Some(1));
        let mut offsets = Vec::new();
        for (index, &chunk) in chunks.iter().enumerate() {
            let number = u32::try_from(index + 1).expect("fits");
            let &(_, per_chunk, entry) = runs
                .iter()
                .rev()
                .find(|run| run.0 <= number)
                .expect("a run");
            assert!(entry >= 1 && entry as usize <= entries);
            let mut at = chunk;
            for _ in 0..per_chunk {
                let size = sizes[offsets.len()];
                offsets.push(at);
                at += u64::from(size);
            }
        }
        assert_eq!(offsets.len(), sizes.len(), "stsc and stsz agree");
        for (&offset, &size) in offsets.iter().zip(sizes) {
            let start = usize::try_from(offset).expect("fits");
            assert!(
                start >= self.mdat.start && start + size as usize <= self.mdat.end,
                "a sample outside the mdat"
            );
        }
        offsets
    }
}

/// An `elst`'s entries, each at rate 1 and an empty one's media time -1,
/// every media edit within the track's `media` ticks.
fn read_edits(edts: &[(String, usize, &[u8])], media: u64) -> Vec<Edit> {
    let (version, elst) = full(child(edts, "elst"));
    let count = u32_at(elst, 0) as usize;
    let size = if version == 1 { 20 } else { 12 };
    assert_eq!(elst.len(), 4 + count * size, "the entries fill the elst");
    assert!(count > 0, "an empty edit list");
    (0..count)
        .map(|index| {
            let at = 4 + index * size;
            let (duration, time, rate) = if version == 1 {
                (
                    u64_at(elst, at),
                    i64::from_be_bytes(elst[at + 8..at + 16].try_into().expect("eight bytes")),
                    u32_at(elst, at + 16),
                )
            } else {
                (
                    u64::from(u32_at(elst, at)),
                    i64::from(i32::from_be_bytes(
                        elst[at + 4..at + 8].try_into().expect("four bytes"),
                    )),
                    u32_at(elst, at + 8),
                )
            };
            assert_eq!(rate, 0x0001_0000, "plays at rate 1");
            assert!(duration > 0, "an edit lasts no time");
            let time = (time != -1).then(|| u64::try_from(time).expect("a media time"));
            if let Some(time) = time {
                assert!(time < media, "an edit past the media");
            }
            (duration, time)
        })
        .collect()
}

/// The `stsd`'s sample entries: how many, and the first `avc1` and `Opus`.
fn sample_entries(stbl: &[(String, usize, &[u8])]) -> (usize, Option<Avc>, Option<Opus>) {
    let (_, descriptions) = full(child(stbl, "stsd"));
    let entries = split(&descriptions[4..]);
    assert_eq!(entries.len(), u32_at(descriptions, 0) as usize);
    let mut avc = None;
    let mut opus = None;
    for (kind, _, entry) in &entries {
        match kind.as_str() {
            "avc1" => {
                assert_eq!(u16_at(entry, 6), 1, "data reference");
                let children = split(&entry[78..]);
                let avcc = child(&children, "avcC");
                assert_eq!(avcc[0], 1);
                assert_eq!(avcc[4], 0xff, "four-byte lengths");
                assert_eq!(avcc[5], 0xe1, "one SPS");
                let sps_len = usize::from(u16_at(avcc, 6));
                let sps = avcc[8..8 + sps_len].to_vec();
                assert_eq!(avcc[8 + sps_len], 1, "one PPS");
                let pps_len = usize::from(u16_at(avcc, 9 + sps_len));
                let pps = avcc[11 + sps_len..11 + sps_len + pps_len].to_vec();
                assert_eq!(&avcc[1..4], &sps[1..4]);
                avc.get_or_insert(Avc {
                    width: u16_at(entry, 24),
                    height: u16_at(entry, 26),
                    profile: avcc[1],
                    compatibility: avcc[2],
                    level: avcc[3],
                    sps,
                    pps,
                });
            }
            "Opus" => {
                assert_eq!(u16_at(entry, 6), 1, "data reference");
                assert_eq!(u16_at(entry, 16), 2, "stereo");
                assert_eq!(u32_at(entry, 24) >> 16, 48_000);
                let children = split(&entry[28..]);
                let dops = child(&children, "dOps");
                assert_eq!(dops.len(), 11);
                assert_eq!(dops[0], 0, "version");
                opus = Some((
                    dops[1],
                    u16_at(dops, 2),
                    u32_at(dops, 4),
                    i16::from_be_bytes([dops[8], dops[9]]),
                    dops[10],
                ));
            }
            other => panic!("an unexpected sample entry {other}"),
        }
    }
    (entries.len(), avc, opus)
}

impl Track {
    /// Each sample's bytes in `file`, as its tables place them.
    pub(crate) fn samples<'a>(&self, file: &'a [u8]) -> Vec<&'a [u8]> {
        self.offsets
            .iter()
            .zip(&self.sizes)
            .map(|(&offset, &size)| {
                let start = usize::try_from(offset).expect("fits");
                &file[start..start + size as usize]
            })
            .collect()
    }
}

/// The NAL units of one AVCC sample, whose four-byte lengths must cover it
/// exactly.
pub(crate) fn avcc_units(sample: &[u8]) -> Vec<Vec<u8>> {
    let mut units = Vec::new();
    let mut at = 0;
    while at < sample.len() {
        assert!(sample.len() - at >= 4, "a cut length");
        let len = u32_at(sample, at) as usize;
        assert!(len > 0, "an empty NAL unit");
        assert!(at + 4 + len <= sample.len(), "a NAL unit past its sample");
        units.push(sample[at + 4..at + 4 + len].to_vec());
        at += 4 + len;
    }
    units
}
