//! The host's own time zone, which a Seat shows until a person's viewer
//! says theirs.

use std::ffi::OsStr;
use std::path::Path;

use hotseat_proto::is_time_zone_name;

/// The zone database folder whose path, in `/etc/localtime`'s link, the
/// zone's name follows.
const ZONE_DATABASE: &str = "zoneinfo/";

/// The host's IANA zone name: `TZ`'s when it names a zone, else the one
/// `/etc/localtime` links to. `None` when neither names one.
#[must_use]
pub(crate) fn host_time_zone() -> Option<String> {
    zone_named_by(
        std::env::var_os("TZ").as_deref(),
        std::fs::read_link("/etc/localtime").ok().as_deref(),
    )
}

/// The zone `tz`, a `TZ` value, names, else the one the link `localtime`
/// points into a zone database at, such as
/// `/usr/share/zoneinfo/Europe/Amsterdam`.
fn zone_named_by(tz: Option<&OsStr>, localtime: Option<&Path>) -> Option<String> {
    let from_tz = tz
        .and_then(OsStr::to_str)
        // POSIX lets `TZ` start with `:` before a name of the system's own.
        .map(|tz| tz.strip_prefix(':').unwrap_or(tz))
        .filter(|name| is_time_zone_name(name));
    let from_link = || {
        let link = localtime?.to_str()?;
        let (_, name) = link.rsplit_once(ZONE_DATABASE)?;
        is_time_zone_name(name).then_some(name)
    };
    from_tz.or_else(from_link).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tz_names_the_zone_else_the_localtime_link_does() {
        let link = |path: &'static str| Some(Path::new(path));
        let amsterdam = link("/usr/share/zoneinfo/Europe/Amsterdam");
        assert_eq!(
            zone_named_by(Some(OsStr::new("Asia/Kolkata")), amsterdam),
            Some("Asia/Kolkata".to_owned())
        );
        assert_eq!(
            zone_named_by(Some(OsStr::new(":America/New_York")), None),
            Some("America/New_York".to_owned())
        );
        // A POSIX rule or a path isn't a name: the link's zone is.
        for tz in ["CET-1CEST,M3.5.0,M10.5.0/3", "/etc/zones/x", ""] {
            assert_eq!(
                zone_named_by(Some(OsStr::new(tz)), amsterdam),
                Some("Europe/Amsterdam".to_owned()),
                "{tz}"
            );
        }
        assert_eq!(
            zone_named_by(
                None,
                link("/var/db/timezone/zoneinfo/America/Argentina/Buenos_Aires")
            ),
            Some("America/Argentina/Buenos_Aires".to_owned())
        );
        assert_eq!(
            zone_named_by(None, link("../usr/share/zoneinfo/Etc/GMT+5")),
            Some("Etc/GMT+5".to_owned())
        );
        for refused in [
            "/usr/share/zoneinfo/../../../etc/passwd",
            "/etc/zone",
            "/usr/share/zoneinfo/",
        ] {
            assert_eq!(zone_named_by(None, link(refused)), None, "{refused}");
        }
        assert_eq!(zone_named_by(None, None), None);
    }
}
