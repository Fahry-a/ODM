//! Rust port of `internal/ui/summary.go` — byte/speed/duration humanisers,
//! state glyphs and the aggregate summary line.

use std::time::Duration;

use download::TaskState;

use super::ansi::{display_width, fit_width, pad_to_cells};
use super::bar::{bar_indeterminate, colorize_bar, BAR_WIDTH};
use super::color::{CYAN, GREEN, GREY, RED, RESET, YELLOW};
use super::render::{COL_CONNS, COL_ELAPSED, COL_ETA, COL_GLYPH, COL_PCT, COL_SIZE, COL_SPEED};

const UNKNOWN_GLYPH: &str = "?";

/// `FormatFileSize` — humanise a byte count (binary units, KiB/MiB/…).
pub fn format_file_size(b: i64) -> String {
    if b < 0 {
        return UNKNOWN_GLYPH.to_string();
    }
    if b < 1024 {
        return format!("{b} B");
    }
    let mut val = b as f64;
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut idx = -1i32;
    while val >= 1024.0 && idx < units.len() as i32 - 1 {
        val /= 1024.0;
        idx += 1;
    }
    // %.1f would print "1024.0 XiB" for values just under the next unit;
    // promote instead so the column never overflows.
    if idx < units.len() as i32 - 1 && val + 0.05 >= 1024.0 {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.1} {}", units[idx as usize])
}

/// `FormatFileSizeShort` — single-letter suffixes (K/M/G/T/P) for two-part
/// displays like "42.0M/256.0M".
pub fn format_file_size_short(b: i64) -> String {
    if b < 0 {
        return UNKNOWN_GLYPH.to_string();
    }
    if b < 1024 {
        return format!("{b}B");
    }
    let mut val = b as f64;
    let units = ["K", "M", "G", "T", "P"];
    let mut idx = -1i32;
    while val >= 1024.0 && idx < units.len() as i32 - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx < units.len() as i32 - 1 && val + 0.05 >= 1024.0 {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.1}{}", units[idx as usize])
}

/// `FormatSpeed` — humanise bytes/sec; negative reads as unknown.
pub fn format_speed(bps: i64) -> String {
    if bps < 0 {
        return UNKNOWN_GLYPH.to_string();
    }
    format!("{}/s", format_file_size(bps))
}

/// `FormatDuration` — fixed-width HH:MM:SS (8 cells), capped at 99:59:59.
/// Non-positive durations render the shared unknown glyph right-aligned.
pub fn format_duration(d: Duration) -> String {
    if d.is_zero() {
        return format!("{:>7}", UNKNOWN_GLYPH);
    }
    let s = d.as_secs();
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 99 {
        return "99:59:59".to_string();
    }
    format!("{h:02}:{m:02}:{sec:02}")
}

/// `statusGlyph` — one-cell ASCII state symbol + its colour. ASCII on purpose:
/// ambiguous-width Unicode glyphs render two cells wide on some terminals and
/// break the one-logical-line-per-physical-row redraw contract.
pub fn status_glyph(s: TaskState) -> (&'static str, &'static str) {
    match s {
        TaskState::Active => (">", YELLOW),
        TaskState::Retrying => ("!", RED),
        TaskState::Error => ("x", RED),
        TaskState::Completed => ("+", GREEN),
        TaskState::Paused => ("|", GREY),
        TaskState::Queued => (".", GREY),
    }
}

/// `RenderSummary` — compact summary for non-TTY output.
pub fn render_summary(
    completed: usize,
    total: usize,
    speed_bps: i64,
    eta: Duration,
    elapsed: Duration,
    bytes_done: i64,
    total_size: i64,
    connections: i32,
    use_color: bool,
) -> String {
    render_summary_width(
        completed,
        total,
        speed_bps,
        eta,
        elapsed,
        bytes_done,
        total_size,
        connections,
        use_color,
        0,
        BAR_WIDTH,
        0,
    )
}

/// `RenderSummaryWidth` — summary on the same fixed grid as the per-file lines.
///
/// The left text occupies the glyph+name columns; size, speed, ETA, elapsed,
/// connection count, bar and percent then reuse the task line's exact cells.
/// That is what keeps the aggregate `[xN]` and bar bracket in the same column
/// as the rows above instead of merely right-aligning a separate block.
pub fn render_summary_width(
    completed: usize,
    total: usize,
    speed_bps: i64,
    eta: Duration,
    elapsed: Duration,
    bytes_done: i64,
    total_size: i64,
    connections: i32,
    use_color: bool,
    term_width: usize,
    bar_width: usize,
    name_width: usize,
) -> String {
    let bar_width = bar_width.max(2);
    // When every task finished, speed/ETA are noise; blank their cells so the
    // grid (and the bar column) stays put.
    let all_done = total > 0 && completed >= total;

    let speed = if all_done {
        String::new()
    } else {
        format_speed(speed_bps)
    };
    let sp = fit_width(&speed, COL_SPEED);
    let eta_cell = if all_done {
        " ".repeat(COL_ETA)
    } else {
        fit_width(&format!("ETA {}", format_duration(eta)), COL_ETA)
    };
    let el_str = if elapsed.is_zero() {
        String::new()
    } else {
        format!("+{}", format_duration(elapsed))
    };
    let elapsed_cell = pad_to_cells(&el_str, COL_ELAPSED);

    let conn_str = if connections > 0 && !all_done {
        format!("[x{connections}]")
    } else {
        String::new()
    };
    let conn_cell = format!(
        "{}{}",
        conn_str,
        " ".repeat(COL_CONNS.saturating_sub(conn_str.len()))
    );

    let mut size = format_file_size(bytes_done);
    if total_size > 0 {
        size.push('/');
        size.push_str(&format_file_size(total_size));
    }
    let size_cell = fit_width(&size, COL_SIZE);

    let pct_str = if total_size > 0 {
        let pct = ((bytes_done as f64 / total_size as f64 * 100.0) as i64).clamp(0, 100);
        format!("{pct}%")
    } else {
        UNKNOWN_GLYPH.to_string()
    };
    let pct_col = fit_width(&pct_str, COL_PCT);
    let bar = colorize_bar(
        &bar_indeterminate(bytes_done, total_size, bar_width, -1, ""),
        use_color,
    );

    let left_text = format!("Total: {completed}/{total} completed");
    let left_colored = if use_color {
        format!("{GREEN}{left_text}{RESET}")
    } else {
        left_text.clone()
    };
    let pct_colored = if use_color {
        format!("{GREEN}{pct_col}{RESET}")
    } else {
        pct_col.clone()
    };
    let sp_colored = if use_color && !all_done {
        format!("{YELLOW}{sp}{RESET}")
    } else {
        sp.clone()
    };
    let elapsed_colored = if use_color && !el_str.is_empty() {
        format!("{CYAN}{elapsed_cell}{RESET}")
    } else {
        elapsed_cell.clone()
    };

    if term_width > 0 {
        let left_cell = pad_to_cells(&left_colored, COL_GLYPH + name_width);
        let line = format!(
            "{left_cell}  {size_cell}  {sp_colored}  {eta_cell}  {elapsed_colored}{conn_cell}[{bar}]  {pct_colored}"
        );
        if display_width(&line) <= term_width {
            return line;
        }
        // Narrow terminals: shorten the left label, then drop the info columns
        // rather than letting truncation eat the bar and percent.
        let short = format!("Total: {completed}/{total}");
        let short_colored = if use_color {
            format!("{GREEN}{short}{RESET}")
        } else {
            short
        };
        let short_cell = pad_to_cells(&short_colored, COL_GLYPH + name_width);
        let short_line = format!(
            "{short_cell}  {size_cell}  {sp_colored}  {eta_cell}  {elapsed_colored}{conn_cell}[{bar}]  {pct_colored}"
        );
        if display_width(&short_line) <= term_width {
            return short_line;
        }
        let tail = format!("[{bar}]  {pct_colored}");
        return if display_width(&tail) <= term_width {
            tail
        } else {
            pct_colored
        };
    }

    // Non-TTY: compact pipe-separated form, still carrying the aggregate count.
    if all_done {
        if use_color {
            format!("{left_colored}  {el_str}  [{bar}]  {pct_colored}")
        } else {
            format!("{left_text}  {el_str}  [{bar}]  {pct_col}")
        }
    } else {
        let eta_compact = format_duration(eta);
        if use_color {
            format!("{left_colored}  |  {YELLOW}{sp}{RESET}  |  ETA {eta_compact}  {el_str}  {conn_cell}[{bar}]  {pct_colored}")
        } else {
            format!("{left_text}  |  {sp}  |  ETA {eta_compact}  {el_str}  {conn_cell}[{bar}]  {pct_col}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humanizes_sizes_without_overflowing_units() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(1023), "1023 B");
        assert_eq!(format_file_size(1024), "1.0 KiB");
        assert_eq!(format_file_size_short(1024 * 1024), "1.0M");
        assert_eq!(format_speed(-1), "?");
        assert_eq!(format_speed(2048), "2.0 KiB/s");
    }

    #[test]
    fn duration_is_fixed_width_and_capped() {
        assert_eq!(format_duration(Duration::ZERO), "      ?");
        assert_eq!(
            format_duration(Duration::from_secs(5 * 3600 + 61)),
            "05:01:01"
        );
        assert_eq!(format_duration(Duration::from_secs(100 * 3600)), "99:59:59");
    }

    #[test]
    fn all_done_summary_drops_speed_and_eta() {
        let s = render_summary(
            2,
            2,
            0,
            Duration::ZERO,
            Duration::from_secs(3),
            2048,
            2048,
            0,
            false,
        );
        assert!(s.contains("Total: 2/2 completed"));
        assert!(!s.contains("ETA"));
        assert!(!s.contains("B/s"));
        assert!(s.contains("+00:00:03"));
    }

    #[test]
    fn summary_reuses_task_line_columns() {
        let s = render_summary_width(
            0,
            1,
            231292,
            Duration::from_secs(9),
            Duration::from_secs(5),
            1258291,
            3355443,
            25,
            false,
            151,
            30,
            43,
        );
        assert!(s.contains("1.2 MiB/3.2 MiB"), "{s}");
        assert!(s.contains("ETA 00:00:09"), "{s}");
        assert!(s.contains("+00:00:05"), "{s}");
        assert!(s.contains("[x25]"), "{s}");
        assert_eq!(s.find("1.2 MiB/3.2 MiB"), Some(47 + 4));
        assert_eq!(s.find("ETA 00:00:09"), Some(82));
        assert_eq!(s.find("[x25]"), Some(106));
    }

    #[test]
    fn narrow_summary_keeps_bar_and_percent() {
        let s = render_summary_width(
            0,
            1,
            231292,
            Duration::from_secs(9),
            Duration::from_secs(5),
            1258291,
            3355443,
            25,
            false,
            40,
            10,
            6,
        );
        assert!(s.contains('[') && s.contains("%"), "{s}");
        assert!(display_width(&s) <= 40, "{s}");
    }

    #[test]
    fn aggregate_connections_are_hidden_when_idle() {
        let s = render_summary_width(
            1,
            1,
            0,
            Duration::ZERO,
            Duration::from_secs(3),
            1024,
            1024,
            8,
            false,
            151,
            30,
            43,
        );
        assert!(!s.contains("[x8]"), "{s}");
    }
}
