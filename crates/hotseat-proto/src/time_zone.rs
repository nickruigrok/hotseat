//! Time zones as they cross a boundary: an IANA name, such as
//! `Europe/Amsterdam`, which the guest looks up in its own zone database,
//! and an offset from UTC for when it can't.

/// The longest zone name taken, in bytes.
pub const MAX_TIME_ZONE_NAME_LEN: usize = 64;

/// The farthest a zone's offset is from UTC, in minutes either way: 14
/// hours, more than any zone's.
pub const MAX_TIME_ZONE_OFFSET_MINUTES: i16 = 14 * 60;

/// Whether `name` is an IANA zone name, safe to look up as a path under a
/// zone database: at most [`MAX_TIME_ZONE_NAME_LEN`] bytes of ASCII
/// letters, digits, `.`, `_`, `+`, `-` and `/`, in segments that are
/// neither empty, `.` nor `..`, such as `America/Argentina/Buenos_Aires`
/// or `Etc/GMT+5`.
#[must_use]
pub fn is_time_zone_name(name: &str) -> bool {
    name.len() <= MAX_TIME_ZONE_NAME_LEN
        && name.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
        })
}

/// Whether `minutes` east of UTC is an offset some zone could have.
#[must_use]
pub fn is_time_zone_offset(minutes: i16) -> bool {
    (-MAX_TIME_ZONE_OFFSET_MINUTES..=MAX_TIME_ZONE_OFFSET_MINUTES).contains(&minutes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_names_are_iana_paths_and_nothing_that_leaves_the_database() {
        for name in [
            "UTC",
            "Europe/Amsterdam",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
            "Etc/GMT-14",
            "America/Port-au-Prince",
        ] {
            assert!(is_time_zone_name(name), "{name}");
        }
        for name in [
            "",
            "/etc/passwd",
            "Europe/",
            "Europe//Amsterdam",
            "../secrets",
            "Europe/../../etc",
            "./UTC",
            "Europe/Amster dam",
            "Europe\\Amsterdam",
            "Europe/Zürich",
            &"A".repeat(MAX_TIME_ZONE_NAME_LEN + 1),
        ] {
            assert!(!is_time_zone_name(name), "{name}");
        }
    }

    #[test]
    fn offsets_stay_within_fourteen_hours() {
        assert!(is_time_zone_offset(0));
        assert!(is_time_zone_offset(840));
        assert!(is_time_zone_offset(-840));
        assert!(!is_time_zone_offset(841));
        assert!(!is_time_zone_offset(i16::MIN));
    }
}
