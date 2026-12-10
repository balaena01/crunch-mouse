use std::fs;
use std::path::Path;

/// Parses process start time (field 22 `starttime` in clock ticks since boot) from the
/// contents of `/proc/<pid>/stat`, safely handling process names containing spaces or `)`.
///
/// Converts clock ticks to a deterministic 100ns-equivalent integer (`ticks * 100_000`)
/// matching the scale used by `WindowId.process_start_time_100ns` to prevent PID/ID reuse.
pub fn parse_proc_stat_start_time(stat_contents: &str) -> Option<u64> {
    // Field 2 `(comm)` can contain spaces and parentheses; locate the LAST `)` first.
    let close_paren = stat_contents.rfind(')')?;
    let after_comm = stat_contents.get(close_paren + 1..)?.trim_start();
    // After `)`, field 3 is index 0, so field 22 (`starttime`) is index 19.
    let starttime_ticks: u64 = after_comm.split_whitespace().nth(19)?.parse().ok()?;
    Some(starttime_ticks.saturating_mul(100_000))
}

/// Reads process start time from `/proc/<pid>/stat` (returns `0` if unavailable).
pub fn get_process_start_time_100ns(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    let path = format!("/proc/{pid}/stat");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| parse_proc_stat_start_time(&s))
        .unwrap_or(0)
}

/// Resolves executable / process name from `/proc/<pid>/comm` (fallback `/proc/<pid>/exe`).
pub fn get_process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = Path::new(&exe).file_name().and_then(|s| s.to_str()) {
            return name.to_string();
        }
    }
    format!("pid-{pid}")
}

/// Checks `/proc/<pid>/status` to determine whether the process runs as root (`euid == 0`).
pub fn is_process_elevated(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            // Columns: real, effective, saved, filesystem UID.
            let euid: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
            return Some(euid == 0);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_start_time_with_spaces_and_parens_in_comm() {
        // Synthetic /proc/<pid>/stat with tricky `(Web Content (1))` comm field.
        // Fields after `)`:
        // 3:S 4:1 5:2 6:3 7:0 8:-1 9:4194304 10:100 11:0 12:0 13:0 14:10 15:5 16:0 17:0 18:20 19:0 20:4 21:0 22:987654
        let sample =
            "12345 (Web Content (1)) S 1 2 3 0 -1 4194304 100 0 0 0 10 5 0 0 20 0 4 0 987654 0 0\n";
        assert_eq!(parse_proc_stat_start_time(sample), Some(98_765_400_000));
    }

    #[test]
    fn rejects_malformed_proc_stat() {
        assert_eq!(parse_proc_stat_start_time("12345 missing_paren"), None);
        assert_eq!(parse_proc_stat_start_time("12345 (short) S 1 2"), None);
    }

    #[test]
    fn reads_current_process_metadata_from_procfs() {
        let pid = std::process::id();
        assert!(get_process_start_time_100ns(pid) > 0);
        assert!(!get_process_name(pid).is_empty());
        assert!(is_process_elevated(pid).is_some());
    }
}
