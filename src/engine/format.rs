//! Human-readable sizes, counts and ages, ported from upstream `app.blood`.

fn fixed(value: f64, places: u32) -> String {
    let scale: u64 = match places {
        0 => 1,
        1 => 10,
        _ => 100,
    };
    let n = (value * scale as f64 + 0.5) as u64;
    let part = n % scale;
    if places == 0 {
        format!("{n}")
    } else if places == 2 && part < 10 {
        format!("{}.0{}", n / scale, part)
    } else {
        format!("{}.{}", n / scale, part)
    }
}

/// Upstream `size_text`: decimal units, coarse precision.
pub fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1.0e12 {
        format!("{} TB", fixed(b / 1.0e12, 2))
    } else if b >= 1.0e9 {
        format!("{} GB", fixed(b / 1.0e9, 1))
    } else if b >= 1.0e6 {
        format!("{} MB", fixed(b / 1.0e6, 0))
    } else if bytes == 0 {
        "0 B".to_string()
    } else if bytes < 500 {
        format!("{bytes} B")
    } else {
        format!("{} KB", fixed(b / 1.0e3, 0))
    }
}

/// Upstream `count_text`: thousands separators.
pub fn count_text(n: u64) -> String {
    if n < 1000 {
        return format!("{n}");
    }
    let low = n % 1000;
    let zeros = if low < 10 {
        "00"
    } else if low < 100 {
        "0"
    } else {
        ""
    };
    format!("{},{zeros}{low}", count_text(n / 1000))
}

/// Upstream `age_text`.
pub fn age_text(days: u64) -> String {
    if days < 1 {
        "today".to_string()
    } else if days < 2 {
        "yesterday".to_string()
    } else if days < 45 {
        format!("{days} days ago")
    } else if days < 700 {
        format!("{} months ago", days.saturating_add(15) / 30)
    } else {
        format!("{} years ago", days / 365)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_match_upstream() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(499), "499 B");
        assert_eq!(size_text(500), "1 KB");
        assert_eq!(size_text(65_536), "66 KB");
        assert_eq!(size_text(2_000_000), "2 MB");
        assert_eq!(size_text(1_500_000_000), "1.5 GB");
        assert_eq!(size_text(2_500_000_000_000), "2.50 TB");
    }

    #[test]
    fn counts_match_upstream() {
        assert_eq!(count_text(0), "0");
        assert_eq!(count_text(999), "999");
        assert_eq!(count_text(1_000), "1,000");
        assert_eq!(count_text(1_234_567), "1,234,567");
        assert_eq!(count_text(1_000_001), "1,000,001");
    }

    #[test]
    fn ages_match_upstream() {
        assert_eq!(age_text(0), "today");
        assert_eq!(age_text(1), "yesterday");
        assert_eq!(age_text(44), "44 days ago");
        assert_eq!(age_text(90), "3 months ago");
        assert_eq!(age_text(730), "2 years ago");
    }
}
