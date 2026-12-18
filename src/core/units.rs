//! Size texts, as Python's `parse_size` (job.py:381).

use super::{Error, Result};

/// Bytes in `20G`, `8m`, `1.5G`, `100` (K, M, G, T; 1024-based; no other suffix).
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_uppercase();
    let (num, unit) = match t.chars().last() {
        Some(c @ ('K' | 'M' | 'G' | 'T')) => (&t[..t.len() - 1], Some(c)),
        _ => (&t[..], None),
    };
    let ok = {
        // fallback: no point in the number means there is no fraction part
        let (int, frac) = num.split_once('.').map_or((num, None), |(a, b)| (a, Some(b)));
        !int.is_empty()
            && int.bytes().all(|b| b.is_ascii_digit())
            && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    if !ok {
        return Err(Error::Parse(format!("bad size {s:?}: use a number with an optional K, M, G or T")));
    }
    let n: f64 = num.parse().map_err(|_| Error::Parse(format!("bad size {s:?}")))?;
    let mult: f64 = match unit {
        None => 1.0,
        Some('K') => 1024.0,
        Some('M') => 1024.0 * 1024.0,
        Some('G') => 1024.0 * 1024.0 * 1024.0,
        Some(_) => 1024.0 * 1024.0 * 1024.0 * 1024.0,
    };
    Ok((n * mult) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_1024_based() {
        assert_eq!(parse_size("20G").unwrap(), 20 * 1024 * 1024 * 1024);
        assert_eq!(parse_size(" 8m ").unwrap(), 8 * 1024 * 1024);
        assert_eq!(parse_size("1.5K").unwrap(), 1536);
        assert_eq!(parse_size("100").unwrap(), 100);
        assert_eq!(parse_size("12G").unwrap(), 12_884_901_888);
    }

    #[test]
    fn bad_sizes_are_errors() {
        for s in ["", "G", "1.G", ".5G", "1X", "-1G", "1GB", "1 2"] {
            assert!(parse_size(s).is_err(), "{s:?}");
        }
    }
}

/// Python's `fmt_bytes` (job.py:13012): `512B`, `1K`, `3M`, `1.5G`, `2.0T`; None is `-`.
pub fn fmt_bytes(b: Option<f64>) -> String {
    let Some(mut b) = b else { return "-".into() };
    for unit in ["B", "K", "M", "G", "T"] {
        if b.abs() < 1024.0 || unit == "T" {
            return if matches!(unit, "B" | "K" | "M") { format!("{b:.0}{unit}") } else { format!("{b:.1}{unit}") };
        }
        b /= 1024.0;
    }
    unreachable!("the T unit always returns")
}

/// Python's `fmt_dur` (job.py:13021): `42s`, `3m05s`, `2h07m`; None is `-`.
pub fn fmt_dur(s: Option<f64>) -> String {
    let Some(s) = s else { return "-".into() };
    let s = s as i64; // int() truncates toward zero
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod fmt_tests {
    use super::*;

    #[test]
    fn bytes_and_durations_as_python() {
        // Values from running job.py's fmt_bytes / fmt_dur.
        assert_eq!(fmt_bytes(None), "-");
        assert_eq!(fmt_bytes(Some(0.0)), "0B");
        assert_eq!(fmt_bytes(Some(1023.0)), "1023B");
        assert_eq!(fmt_bytes(Some(1024.0)), "1K");
        assert_eq!(fmt_bytes(Some(1536.0)), "2K");
        assert_eq!(fmt_bytes(Some(5.0 * 1048576.0)), "5M");
        assert_eq!(fmt_bytes(Some(1.5 * 1073741824.0)), "1.5G");
        assert_eq!(fmt_bytes(Some(3.0 * 1099511627776.0)), "3.0T");
        assert_eq!(fmt_dur(None), "-");
        assert_eq!(fmt_dur(Some(0.9)), "0s");
        assert_eq!(fmt_dur(Some(59.9)), "59s");
        assert_eq!(fmt_dur(Some(65.0)), "1m05s");
        assert_eq!(fmt_dur(Some(3599.0)), "59m59s");
        assert_eq!(fmt_dur(Some(7620.0)), "2h07m");
    }
}
