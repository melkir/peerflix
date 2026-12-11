//! Helpers the rest share.

/// Formats a size in bytes as 1.5 KiB, 2.0 GiB and so on.
pub fn human_bytes(n: u64) -> String {
    let exp = n.checked_ilog2().unwrap_or(0) / 10;
    if exp == 0 {
        return format!("{n} B");
    }
    let unit = char::from(b"KMGTPE"[exp as usize - 1]);
    format!("{:.1} {unit}iB", n as f64 / (1u64 << (10 * exp)) as f64)
}

/// Parses s if it's ASCII digits alone, which `str::parse` also takes with a
/// leading +.
pub fn parse_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| s.parse().ok()).flatten()
}

/// Formats a Unix time as a UTC YYYY-MM-DD date, after Howard Hinnant's
/// civil_from_days.
pub fn unix_date(secs: u64) -> String {
    let z = secs / 86_400 + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Builds a magnet link for an info hash, with public trackers.
pub fn magnet(hash: &str, name: &str) -> String {
    const TRACKERS: [&str; 5] = [
        "udp://tracker.opentrackr.org:1337/announce",
        "udp://open.stealth.si:80/announce",
        "udp://tracker.torrent.eu.org:451/announce",
        "udp://tracker.dler.org:6969/announce",
        "udp://open.dstud.io:6969/announce",
    ];
    let mut url =
        reqwest::Url::parse(&format!("magnet:?xt=urn:btih:{hash}")).expect("magnets parse");
    url.query_pairs_mut()
        .append_pair("dn", name)
        .extend_pairs(TRACKERS.map(|tr| ("tr", tr)));
    url.into()
}

/// Raises the soft limit on open files: peer connections alone come close
/// to macOS's default of 256. macOS refuses more than kern.maxfilesperproc
/// even when the hard limit is unlimited, so OPEN_MAX is the fallback.
pub fn raise_open_file_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write the struct given.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) != 0 {
            return;
        }
        for want in [lim.rlim_max, 10240] {
            let new = libc::rlimit {
                rlim_cur: want,
                rlim_max: lim.rlim_max,
            };
            if want <= lim.rlim_cur || libc::setrlimit(libc::RLIMIT_NOFILE, &raw const new) == 0 {
                return;
            }
        }
    }
}

/// Sends SIGTERM to a child by its tokio pid, None once it has exited, so a
/// reused pid is never signalled. Unlike kill_on_drop's SIGKILL, it lets fzf
/// restore the terminal and iina-cli close its IINA.
pub fn terminate(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|p| libc::pid_t::try_from(p).ok()) {
        // SAFETY: kill only sends a signal, to a positive pid.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (n, want) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1536, "1.5 KiB"),
            (5 << 30, "5.0 GiB"),
        ] {
            assert_eq!(human_bytes(n), want);
        }
    }

    #[test]
    fn digits() {
        assert_eq!(parse_digits::<u32>("007"), Some(7));
        for s in ["", "+1", "-1", " 1", "4294967296"] {
            assert_eq!(parse_digits::<u32>(s), None, "{s:?}");
        }
    }

    #[test]
    fn dates() {
        for (secs, want) in [
            (0, "1970-01-01"),
            (951_782_400, "2000-02-29"),
            (1_790_612_897, "2026-09-28"),
        ] {
            assert_eq!(unix_date(secs), want);
        }
    }

    #[test]
    fn magnets() {
        let m = magnet("AB", "Sintel");
        assert!(m.starts_with("magnet:?xt=urn:btih:AB&dn=Sintel&tr="), "{m}");
    }
}
