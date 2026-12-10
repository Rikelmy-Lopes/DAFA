//! Pure formatting rules for download progress.

use std::time::Duration;

const UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];

/// Formats a byte count with two decimal places.
///
/// The unit scales at 1024, so 1024 bytes become `1.00KB`.
pub fn format_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2}{}", UNITS[unit])
}

/// Formats a transfer rate as `X B/s`, `KB/s`, `MB/s` or `GB/s`.
///
/// Bytes and kibibytes use no decimals, mebibytes and larger use one. A
/// non-positive or non-finite rate formats as `0 B/s`.
pub fn format_speed(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return "0 B/s".to_owned();
    }
    let mut value = bytes_per_second;
    let mut unit = 0;
    loop {
        if value >= 1024.0 && unit + 1 < UNITS.len() {
            value /= 1024.0;
            unit += 1;
            continue;
        }
        let decimals: usize = if unit < 2 { 0 } else { 1 };
        let scale = 10f64.powi(decimals as i32);
        let rounded = (value * scale).round() / scale;
        if rounded >= 1024.0 && unit + 1 < UNITS.len() {
            value = rounded / 1024.0;
            unit += 1;
            continue;
        }
        return format!("{rounded:.decimals$} {}/s", UNITS[unit]);
    }
}

/// Formats a download's progress as `percentage% | downloaded/total`.
///
/// The percentage is unknown (`--%`) when the total is zero or not reported.
pub fn format_progress(downloaded: u64, total: Option<u64>) -> String {
    format_progress_with_unknown(downloaded, total, "?")
}

/// Formats progress and uses `unknown_total` when no total is reported.
pub fn format_progress_with_unknown(
    downloaded: u64,
    total: Option<u64>,
    unknown_total: &str,
) -> String {
    let downloaded_text = format_size(downloaded);
    let Some(total) = total.filter(|total| *total > 0) else {
        return format!("--% | {downloaded_text}/{unknown_total}");
    };
    let total_text = format_size(total);
    let percentage = ((downloaded as f64 / total as f64) * 100.0)
        .floor()
        .clamp(0.0, 100.0) as u64;
    format!("{percentage}% | {downloaded_text}/{total_text}")
}

/// Formats a transfer duration as `M:SS`, or `H:MM:SS` past one hour.
pub fn format_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_with_two_decimals() {
        assert_eq!(format_size(500), "500.00B");
    }

    #[test]
    fn scales_to_the_next_unit_at_1024() {
        assert_eq!(format_size(1024), "1.00KB");
        assert_eq!(format_size(1024 * 1024), "1.00MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00GB");
    }

    #[test]
    fn keeps_two_decimals_for_fractional_values() {
        assert_eq!(format_size(1536 * 1024), "1.50MB");
    }

    #[test]
    fn formats_progress_with_percentage_and_sizes() {
        assert_eq!(
            format_progress(100 * 1024 * 1024, Some(1000 * 1024 * 1024)),
            "10% | 100.00MB/1000.00MB"
        );
    }

    #[test]
    fn formats_a_fractional_progress() {
        let downloaded = (10 * 100 + 23) * 1024 * 1024 / 100;

        assert_eq!(
            format_progress(downloaded, Some(100 * 1024 * 1024)),
            "10% | 10.23MB/100.00MB"
        );
    }

    #[test]
    fn handles_an_unknown_total() {
        assert_eq!(format_progress(10 * 1024 * 1024, None), "--% | 10.00MB/?");
    }

    #[test]
    fn uses_a_custom_unknown_total() {
        assert_eq!(
            format_progress_with_unknown(10 * 1024 * 1024, None, "unknown"),
            "--% | 10.00MB/unknown"
        );
    }

    #[test]
    fn handles_a_zero_total() {
        assert_eq!(format_progress(0, Some(0)), "--% | 0.00B/?");
    }

    #[test]
    fn clamps_the_percentage_at_hundred() {
        assert_eq!(
            format_progress(1024 * 1024, Some(1024 * 1024 - 1)),
            "100% | 1.00MB/1024.00KB"
        );
    }

    #[test]
    fn formats_elapsed_time_as_minutes_and_seconds() {
        assert_eq!(format_elapsed(Duration::ZERO), "0:00");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1:05");
    }

    #[test]
    fn formats_zero_rate_as_zero_bytes_per_second() {
        assert_eq!(format_speed(0.0), "0 B/s");
    }

    #[test]
    fn formats_bytes_per_second_without_decimals() {
        assert_eq!(format_speed(512.0), "512 B/s");
    }

    #[test]
    fn scales_to_kibibytes_without_decimals() {
        assert_eq!(format_speed(512.0 * 1024.0), "512 KB/s");
    }

    #[test]
    fn scales_to_mebibytes_with_one_decimal() {
        assert_eq!(format_speed(1.4 * 1024.0 * 1024.0), "1.4 MB/s");
    }

    #[test]
    fn scales_to_gibibytes() {
        assert_eq!(format_speed(1.0 * 1024.0 * 1024.0 * 1024.0), "1.0 GB/s");
    }

    #[test]
    fn rounds_up_into_the_next_unit() {
        assert_eq!(format_speed(1023.6 * 1024.0), "1.0 MB/s");
    }

    #[test]
    fn formats_elapsed_time_with_hours() {
        assert_eq!(format_elapsed(Duration::from_secs(3661)), "1:01:01");
    }
}
