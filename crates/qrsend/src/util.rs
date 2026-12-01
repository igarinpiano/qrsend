use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", UNITS[unit])
    }
}

pub fn human_duration(secs: f64) -> String {
    if !secs.is_finite() {
        return "?".into();
    }
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Characters a terminal acts on instead of showing: control characters
/// (which move the cursor, retitle the window, rewrite the clipboard…) and
/// the ones that reorder text (and can make a name read as another).
fn acts_on(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// A name or other short text from a transfer or a device ID, safe to print
/// to a terminal: what a terminal would act on is shown as an escape.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match acts_on(c) {
            true => c.escape_unicode().to_string(),
            false => c.to_string(),
        })
        .collect()
}

/// A received text, safe to print to a terminal: as [`printable`], but line
/// breaks and tabs stay what they are (a carriage return only before a line
/// break: alone, it would let a line be overwritten by the next).
pub fn printable_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' if chars.peek() == Some(&'\n') => out.push(c),
            c if acts_on(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

/// How long ago something was, roughly.
pub fn human_age(secs: i64) -> String {
    match secs {
        i64::MIN..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        86_400..172_800 => "1 day ago".into(),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// The room a file or a directory (with all that is in it) takes on disk, and
/// when any of it was last written (seconds since 1970). Room on disk rather
/// than length: a transfer received in part is a file with holes.
pub fn disk_use(path: &std::path::Path) -> (u64, i64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    #[cfg(unix)]
    let size = std::os::unix::fs::MetadataExt::blocks(&meta).saturating_mul(512);
    #[cfg(not(unix))]
    let size = meta.len();
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    if !meta.is_dir() {
        return (size, modified);
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| disk_use(&e.path()))
        .fold((size, modified), |(s, m), (size, modified)| {
            (s.saturating_add(size), m.max(modified))
        })
}

/// The longest line taken as a code read as text. (A frame's text is at most
/// about 100,000 characters; a line that goes on and on, from a serial line
/// or a pipe that carries something else, must not fill the memory.)
pub const MAX_CODE_LINE: usize = 1 << 20;

/// Reads the next line of codes as text into `line` (without its line
/// break). A line longer than [`MAX_CODE_LINE`] is passed over and comes
/// back empty: it is no code. False at the end of the input.
pub fn read_code_line(
    reader: &mut dyn std::io::BufRead,
    line: &mut Vec<u8>,
) -> std::io::Result<bool> {
    use std::io::{BufRead, Read};
    line.clear();
    let mut limited = reader.take(MAX_CODE_LINE as u64 + 1);
    if limited.read_until(b'\n', line)? == 0 {
        return Ok(false);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    } else if line.len() > MAX_CODE_LINE {
        // Too long to be a code: what is left of it goes by unkept.
        line.clear();
        reader.skip_until(b'\n')?;
    }
    Ok(true)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A time given as seconds since 1970 (negative before it), if this system
/// can represent it.
pub fn unix_time(secs: i64) -> Option<SystemTime> {
    let d = std::time::Duration::from_secs(secs.unsigned_abs());
    if secs >= 0 {
        UNIX_EPOCH.checked_add(d)
    } else {
        UNIX_EPOCH.checked_sub(d)
    }
}

pub fn parse_session(s: &str) -> Result<u32> {
    u32::from_str_radix(s.trim().trim_start_matches("0x"), 16)
        .with_context(|| format!("invalid session id {s:?} (expected 8 hex digits)"))
}

/// Transfer speed over the last few seconds, from "bytes remaining" samples.
pub struct RateMeter {
    window: std::time::Duration,
    samples: std::collections::VecDeque<(std::time::Instant, u64)>,
}

impl RateMeter {
    pub fn new(window: std::time::Duration) -> Self {
        RateMeter {
            window,
            samples: Default::default(),
        }
    }

    /// Records the bytes still remaining now; returns bytes per second.
    pub fn update(&mut self, now: std::time::Instant, remaining: u64) -> f64 {
        self.samples.push_back((now, remaining));
        while self.samples.len() > 2 && now.duration_since(self.samples[0].0) > self.window {
            self.samples.pop_front();
        }
        let (t0, r0) = self.samples[0];
        let secs = now.duration_since(t0).as_secs_f64();
        if secs < 0.2 {
            0.0
        } else {
            r0.saturating_sub(remaining) as f64 / secs
        }
    }
}

/// Compact "0-5,7,9-12" rendering of sorted indices.
pub fn ranges(indices: &[u32]) -> String {
    let mut out = Vec::new();
    let mut i = 0;
    while i < indices.len() {
        let start = indices[i];
        let mut end = start;
        while i + 1 < indices.len() && indices[i + 1] == end + 1 {
            i += 1;
            end += 1;
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    out.join(",")
}

pub fn parse_ranges(s: &str) -> Result<Vec<u32>> {
    // Segment indices never exceed the frame cap; refuse ranges that would
    // expand past it instead of allocating for them.
    let max = qrsend_core::frame::MAX_SEG_COUNT as u64;
    let mut out = Vec::new();
    for part in s.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (a.parse::<u32>()?, b.parse::<u32>()?);
                if a > b || b as u64 > max || out.len() as u64 + (b as u64 - a as u64 + 1) > max + 1
                {
                    anyhow::bail!("range out of bounds: {part}");
                }
                out.extend(a..=b);
            }
            None => {
                let v: u32 = part.parse()?;
                if v as u64 > max {
                    anyhow::bail!("index out of bounds: {part}");
                }
                out.push(v);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_roundtrip() {
        let v = vec![0, 1, 2, 5, 7, 8, 100];
        assert_eq!(ranges(&v), "0-2,5,7-8,100");
        assert_eq!(parse_ranges(&ranges(&v)).unwrap(), v);
        assert_eq!(parse_ranges("").unwrap(), Vec::<u32>::new());
    }

    #[test]
    fn rate_meter_uses_a_recent_window() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut m = RateMeter::new(Duration::from_secs(5));
        assert_eq!(m.update(t0, 10_000), 0.0);
        assert_eq!(m.update(t0 + Duration::from_secs(1), 9_000), 1000.0);
        assert_eq!(m.update(t0 + Duration::from_secs(2), 8_000), 1000.0);
        // A long stall, then fast again: only the recent window counts.
        assert_eq!(m.update(t0 + Duration::from_secs(60), 8_000), 0.0);
        let r = m.update(t0 + Duration::from_secs(61), 6_000);
        assert!((r - 2000.0).abs() < 1.0, "{r}");
        // Remaining going up (a rejected segment) never yields a negative rate.
        assert_eq!(m.update(t0 + Duration::from_secs(62), 9_000), 0.0);
    }

    #[test]
    fn what_reaches_the_terminal_is_shown_not_obeyed() {
        assert_eq!(printable("photo 写真.jpg"), "photo 写真.jpg");
        assert_eq!(printable("a\x1b]0;owned\x07b"), "a\\u{1b}]0;owned\\u{7}b");
        assert_eq!(printable("x\u{9b}2Jy"), "x\\u{9b}2Jy");
        assert_eq!(printable("gpj.\u{202e}exe"), "gpj.\\u{202e}exe");
        assert_eq!(printable("line\nnext"), "line\\u{a}next");
        assert_eq!(
            printable_text("one\r\ntwo\tthree\nfour"),
            "one\r\ntwo\tthree\nfour"
        );
        assert_eq!(
            printable_text("shown\rhidden\x1b[2J"),
            "shown\\u{d}hidden\\u{1b}[2J"
        );
    }

    #[test]
    fn lines_of_codes_are_read_within_bounds() {
        let long = "x".repeat(MAX_CODE_LINE + 10);
        let input = format!("first\r\n{long}\nsecond\n\nlast");
        let mut reader = std::io::BufReader::with_capacity(64, input.as_bytes());
        let mut line = Vec::new();
        let mut seen = Vec::new();
        while read_code_line(&mut reader, &mut line).unwrap() {
            seen.push(String::from_utf8_lossy(&line).trim().to_string());
        }
        // The overlong line is no code: it comes back empty, and what
        // follows it is read as ever.
        assert_eq!(seen, ["first", "", "second", "", "last"]);
    }

    #[test]
    fn humanize() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.50 KiB");
        assert_eq!(human_duration(75.0), "1m15s");
        assert_eq!(human_duration(3725.0), "1h02m");
    }
}
