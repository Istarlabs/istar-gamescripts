// SPDX-FileCopyrightText: 2026 Pascal Klose
// SPDX-License-Identifier: GPL-3.0-or-later

//! Read a Proton log (steam-<gameid>.log) without drowning in it.
//!
//! A log written with PROTON_LOG=1 is mostly Wine tracing - exception unwinding, DLL loads - and the
//! few lines that matter are what the game itself printed (debugstr) and what Wine reports as an
//! error. This keeps those, folds repeats into one line with a count, and says what ran.
//!
//! A game that dies with a lost Vulkan device was usually killed by the GPU driver, which says why
//! only in the kernel log - so the driver's fault lines from the time the log covers are shown too.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};

use crate::steam::{Result, home, truncate};

static LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?P<time>\d+\.\d+):[0-9a-f]+:[0-9a-f]+:(?P<level>\w+):(?P<channel>\w+):(?P<text>.*)$").unwrap());
/// err: lines Wine prints on every run under Proton that say nothing about the game, as "channel: message".
static ROUTINE_ERRORS: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new("openxr|winebth|^hid:|LoadLibraryShim|steamclient_init_registry|IRpcStubBuffer")
        .case_insensitive(true)
        .build()
        .unwrap()
});
static DEBUG_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^OutputDebugString[AW] L?""#).unwrap());
static INNER_TIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\d{4}/\d{6}\.\d+:").unwrap());

/// Wine reports a failed Vulkan call as `vr <VkResult>`.
static VK_RESULT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bvr (-\d+)").unwrap());
static XID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Xid \([^)]*\): (\d+),").unwrap());
/// Kernel lines in which a GPU driver reports a fault, hang or reset (journalctl's PCRE2, any case).
const GPU_FAULT: &str = r"NVRM: Xid|amdgpu.*(timeout|fault|reset|hang)|i915.*(hang|reset)|xe .*(hang|reset)";

const HEADER_KEYS: [&str; 4] = ["Proton:", "SteamGameId:", "Command:", "Kernel:"];

/// Counts that list most frequent first, ties in first-seen order.
#[derive(Default)]
struct Counter {
    order: Vec<String>,
    counts: HashMap<String, usize>,
}

impl Counter {
    fn add(&mut self, key: String) {
        if let Some(count) = self.counts.get_mut(&key) {
            *count += 1;
        } else {
            self.order.push(key.clone());
            self.counts.insert(key, 1);
        }
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn most_common(&self) -> Vec<(&String, usize)> {
        let mut rows: Vec<_> = self.order.iter().map(|key| (key, self.counts[key])).collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));

        rows
    }
}

fn vk_result_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "-1" => "VK_ERROR_OUT_OF_HOST_MEMORY",
        "-2" => "VK_ERROR_OUT_OF_DEVICE_MEMORY",
        "-3" => "VK_ERROR_INITIALIZATION_FAILED",
        "-4" => "VK_ERROR_DEVICE_LOST: the GPU driver dropped the game, see the kernel log",
        "-5" => "VK_ERROR_MEMORY_MAP_FAILED",
        "-7" => "VK_ERROR_EXTENSION_NOT_PRESENT",
        "-8" => "VK_ERROR_FEATURE_NOT_PRESENT",
        "-9" => "VK_ERROR_INCOMPATIBLE_DRIVER",
        "-1000001004" => "VK_ERROR_OUT_OF_DATE_KHR",
        _ => return None,
    })
}

/// NVIDIA's Xid numbers that games run into; the full list is in NVIDIA's "Xid Errors" document.
fn xid_meaning(code: &str) -> Option<&'static str> {
    Some(match code {
        "13" => "graphics engine exception",
        "31" => "GPU memory page fault",
        "32" => "invalid or corrupted command stream",
        "43" => "GPU stopped processing",
        "45" => "channel torn down after an earlier error",
        "79" => "GPU has fallen off the bus",
        "109" => "context switch timeout",
        _ => return None,
    })
}

/// A Wine error with the name of the Vulkan result code in it.
fn name_vk_result(text: &str) -> String {
    VK_RESULT
        .replace(text, |found: &regex::Captures| match vk_result_name(&found[1]) {
            Some(name) => format!("{} ({name})", &found[0]),
            None => found[0].to_string(),
        })
        .into_owned()
}

/// A kernel line with what its NVIDIA Xid means.
fn explain_xid(line: &str) -> String {
    match XID.captures(line).and_then(|found| xid_meaning(&found[1])) {
        Some(meaning) => format!("{line}  <- {meaning}"),
        None => line.to_string(),
    }
}

/// The GPU driver's fault lines from the kernel log while the game ran: from the first Wine line to a
/// minute after the log was last written. Empty when the journal cannot be read.
fn gpu_faults(path: &Path, runtime: f64) -> Counter {
    let mut faults = Counter::default();
    let Ok(end) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return faults;
    };
    let end = end.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs();
    let start = end.saturating_sub(runtime as u64 + 10);

    // ponytail: _TRANSPORT=kernel rather than -k, which reads the current boot only.
    let Ok(output) = Command::new("journalctl")
        .args(["_TRANSPORT=kernel", "--no-pager", "--quiet", "-o", "cat", "--grep", GPU_FAULT])
        .args(["--since", &format!("@{start}"), "--until", &format!("@{}", end + 60)])
        .output()
    else {
        return faults;
    };

    for line in String::from_utf8_lossy(&output.stdout).lines() {
        faults.add(explain_xid(&truncate(line.trim(), 300)));
    }

    faults
}

fn newest_log() -> Result<PathBuf> {
    fs::read_dir(home())?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("steam-") && name.ends_with(".log")
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .max()
        .map(|(_, path)| path)
        .ok_or_else(|| "no ~/steam-*.log found - start the game with PROTON_LOG=1 %command% as launch option".into())
}

fn is_routine(channel: &str, text: &str) -> bool {
    ROUTINE_ERRORS.is_match(&format!("{channel}: {text}"))
}

/// What the game printed, without Wine's quoting and the timestamps inside it.
fn message(text: &str) -> String {
    let text = DEBUG_PREFIX.replace(text, "");
    let text = text.trim_end_matches('"').replace("\\n", " ").replace("\\r", " ");

    INNER_TIME.replace_all(text.trim(), "[").into_owned()
}

pub fn run(log: Option<PathBuf>, grep: Option<String>, all_errors: bool) -> Result<()> {
    let path = match log {
        Some(path) => path,
        None => newest_log()?,
    };
    let pattern = grep
        .map(|text| RegexBuilder::new(&text).case_insensitive(true).build())
        .transpose()?;

    let mut header = Vec::new();
    let mut channels = Counter::default();
    let (mut game_output, mut errors, mut other) = (Counter::default(), Counter::default(), Counter::default());
    let (mut first, mut last): (Option<f64>, f64) = (None, 0.0);
    let mut lines = 0;
    let mut noisy = 0;

    for raw in BufReader::new(File::open(&path)?).split(b'\n') {
        let raw = String::from_utf8_lossy(&raw?).into_owned();
        let line = raw.as_str();

        if HEADER_KEYS.iter().any(|key| line.starts_with(key)) {
            header.push(line.to_string());
            continue;
        }

        let Some(found) = LINE.captures(line) else {
            if pattern.as_ref().is_some_and(|p| p.is_match(line)) {
                other.add(truncate(line.trim(), 300));
            }
            continue;
        };

        let seconds: f64 = found["time"].parse().unwrap_or(0.0);
        first.get_or_insert(seconds);
        last = seconds;
        let (level, channel, text) = (&found["level"], &found["channel"], &found["text"]);
        channels.add(format!("{level}:{channel}"));
        lines += 1;

        if matches!(channel, "unwind" | "seh" | "loaddll") {
            noisy += 1;
        }

        if pattern.as_ref().is_some_and(|p| !p.is_match(text)) {
            continue;
        }

        if channel == "debugstr" || (channel == "seh" && text.contains("OutputDebugString")) {
            game_output.add(truncate(&message(text), 300));
        } else if level == "err" && (all_errors || !is_routine(channel, text)) {
            errors.add(format!("{channel}: {}", name_vk_result(&truncate(text.trim(), 280))));
        } else if pattern.is_some() && !matches!(channel, "unwind" | "seh" | "loaddll") {
            other.add(format!("{level}:{channel}: {}", truncate(text.trim(), 280)));
        }
    }

    let megabytes = fs::metadata(&path)?.len() as f64 / 1_048_576.0;
    let seconds = first.map(|first| last - first);
    let runtime = seconds.map(|seconds| format!(", {seconds:.0} s of runtime")).unwrap_or_default();
    println!("{}  ({megabytes:.1} MB{runtime})", path.display());
    let gpu = gpu_faults(&path, seconds.unwrap_or(0.0));

    for line in &header {
        println!("  {line}");
    }

    println!("\n{lines} Wine lines, {noisy} of them exception/loader tracing (skipped)");

    for (title, counter) in [
        ("What the game printed", &game_output),
        ("Wine errors", &errors),
        ("Other matching lines", &other),
        ("GPU driver in the kernel log meanwhile", &gpu),
    ] {
        if counter.is_empty() {
            continue;
        }

        println!("\n{title}:");

        for (text, count) in counter.most_common() {
            println!("  {count:5}x  {text}");
        }
    }

    if game_output.is_empty() && errors.is_empty() && other.is_empty() {
        println!("\nnothing matched");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{explain_xid, is_routine, message, name_vk_result};

    #[test]
    fn message_strips_wine_quoting() {
        assert_eq!(message(r#"OutputDebugStringA L"[2026/091500.123: hello\n""#), "[ hello");
    }

    #[test]
    fn routine_errors_are_known_by_channel_or_text() {
        assert!(is_routine("hid", "set_report_from_event TODO: Process Report (21, 0)"));
        assert!(is_routine("winebth", "bluetooth_init failed"));
        assert!(is_routine("ole", "IRpcStubBuffer_Release"));
        assert!(!is_routine("vulkan", "vkWaitSemaphores failed, vr -4."));
    }

    #[test]
    fn vk_result_gets_its_name() {
        assert!(name_vk_result("wait_semaphores vkWaitSemaphores failed, vr -4.").contains("vr -4 (VK_ERROR_DEVICE_LOST"));
        assert_eq!(name_vk_result("vr -12345."), "vr -12345.");
    }

    #[test]
    fn xid_gets_its_meaning() {
        let line = "NVRM: Xid (PCI:0000:01:00): 32, pid=1, name=game.exe, channel 0x2e";
        assert!(explain_xid(line).ends_with("<- invalid or corrupted command stream"));
    }
}
