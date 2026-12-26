use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_DIFF_BYTES: usize = 256 * 1024;
pub const MAX_DIFF_LINES: usize = 2000;
pub const DEFAULT_DIFF_CONTEXT: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DriftDetails {
    pub fields: Vec<DriftField>,
    pub files: Vec<DriftFileDiff>,
    pub notes: Vec<String>,
}

impl DriftDetails {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.files.is_empty() && self.notes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftField {
    pub name: String,
    pub expected: String,
    pub observed: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftFileDiff {
    pub path: String,
    pub expected_status: String,
    pub observed_status: String,
    pub hunks: Vec<DiffHunk>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLine {
    Context(String),
    Removed(String),
    Added(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileObservation {
    Absent,
    Regular(Vec<u8>),
    Symlink(String),
    NotAFile,
    TooLarge { sha256_prefix: String },
    Unreadable(String),
}

/// Returns the first 12 lowercase hex characters of the SHA-256 digest of `bytes`.
pub fn short_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let hex_digest = hex::encode(hasher.finalize());
    hex_digest[..12].to_string()
}

#[derive(Debug, Clone, Copy)]
enum EditOp<'a> {
    Equal(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// Computes unified diff hunks between `expected` and `observed` with `context` lines.
///
/// Trims identical prefix/suffix lines before running LCS and caps each trimmed middle
/// slice at `MAX_DIFF_LINES`, returning `(hunks, truncated)`.
pub fn compute_unified_hunks(
    expected: &str,
    observed: &str,
    context: usize,
) -> (Vec<DiffHunk>, bool) {
    let old_lines: Vec<&str> = expected.lines().collect();
    let new_lines: Vec<&str> = observed.lines().collect();

    let (ops, truncated) = build_edit_ops(&old_lines, &new_lines);
    let hunks = group_hunks(&ops, context);
    (hunks, truncated)
}

fn build_edit_ops<'a>(old_lines: &[&'a str], new_lines: &[&'a str]) -> (Vec<EditOp<'a>>, bool) {
    let max_prefix = old_lines.len().min(new_lines.len());
    let mut prefix_len = 0;
    while prefix_len < max_prefix && old_lines[prefix_len] == new_lines[prefix_len] {
        prefix_len += 1;
    }

    let max_suffix = (old_lines.len() - prefix_len).min(new_lines.len() - prefix_len);
    let mut suffix_len = 0;
    while suffix_len < max_suffix
        && old_lines[old_lines.len() - 1 - suffix_len]
            == new_lines[new_lines.len() - 1 - suffix_len]
    {
        suffix_len += 1;
    }

    let old_mid_full = &old_lines[prefix_len..old_lines.len() - suffix_len];
    let new_mid_full = &new_lines[prefix_len..new_lines.len() - suffix_len];

    if old_mid_full.is_empty() && new_mid_full.is_empty() {
        return (Vec::new(), false);
    }

    let truncated = old_mid_full.len() > MAX_DIFF_LINES || new_mid_full.len() > MAX_DIFF_LINES;
    let old_mid = &old_mid_full[..old_mid_full.len().min(MAX_DIFF_LINES)];
    let new_mid = &new_mid_full[..new_mid_full.len().min(MAX_DIFF_LINES)];

    let mut ops = Vec::with_capacity(prefix_len + old_mid.len() + new_mid.len() + suffix_len);
    for &line in &old_lines[..prefix_len] {
        ops.push(EditOp::Equal(line));
    }
    lcs_middle(old_mid, new_mid, &mut ops);
    for &line in &old_lines[old_lines.len() - suffix_len..] {
        ops.push(EditOp::Equal(line));
    }

    (ops, truncated)
}

fn lcs_middle<'a>(old_mid: &[&'a str], new_mid: &[&'a str], ops: &mut Vec<EditOp<'a>>) {
    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 {
        for &line in new_mid {
            ops.push(EditOp::Add(line));
        }
        return;
    }
    if n == 0 {
        for &line in old_mid {
            ops.push(EditOp::Remove(line));
        }
        return;
    }

    // `MAX_DIFF_LINES` is 2000, so LCS lengths always fit in `u16`.
    let cols = n + 1;
    let mut dp = vec![0u16; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                1 + dp[(i + 1) * cols + (j + 1)]
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            ops.push(EditOp::Equal(old_mid[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            ops.push(EditOp::Remove(old_mid[i]));
            i += 1;
        } else {
            ops.push(EditOp::Add(new_mid[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(EditOp::Remove(old_mid[i]));
        i += 1;
    }
    while j < n {
        ops.push(EditOp::Add(new_mid[j]));
        j += 1;
    }
}

fn group_hunks(ops: &[EditOp<'_>], context: usize) -> Vec<DiffHunk> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0;
    while idx < ops.len() {
        if matches!(ops[idx], EditOp::Equal(_)) {
            idx += 1;
            continue;
        }
        let run_start = idx;
        while idx < ops.len() && !matches!(ops[idx], EditOp::Equal(_)) {
            idx += 1;
        }
        let hunk_start = run_start.saturating_sub(context);
        let hunk_end = (idx + context).min(ops.len());
        if let Some((_, prev_end)) = ranges.last_mut() {
            if hunk_start <= *prev_end {
                *prev_end = hunk_end;
                continue;
            }
        }
        ranges.push((hunk_start, hunk_end));
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    let mut cursor = 0usize;
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;

    for (hunk_start, hunk_end) in ranges {
        while cursor < hunk_start {
            advance_positions(ops[cursor], &mut old_pos, &mut new_pos);
            cursor += 1;
        }
        let old_before = old_pos;
        let new_before = new_pos;
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut lines = Vec::with_capacity(hunk_end - hunk_start);

        while cursor < hunk_end {
            match ops[cursor] {
                EditOp::Equal(line) => {
                    old_count += 1;
                    new_count += 1;
                    old_pos += 1;
                    new_pos += 1;
                    lines.push(DiffLine::Context(line.to_string()));
                }
                EditOp::Remove(line) => {
                    old_count += 1;
                    old_pos += 1;
                    lines.push(DiffLine::Removed(line.to_string()));
                }
                EditOp::Add(line) => {
                    new_count += 1;
                    new_pos += 1;
                    lines.push(DiffLine::Added(line.to_string()));
                }
            }
            cursor += 1;
        }

        hunks.push(DiffHunk {
            header: format_hunk_header(old_before, old_count, new_before, new_count),
            lines,
        });
    }

    hunks
}

fn advance_positions(op: EditOp<'_>, old_pos: &mut usize, new_pos: &mut usize) {
    match op {
        EditOp::Equal(_) => {
            *old_pos += 1;
            *new_pos += 1;
        }
        EditOp::Remove(_) => *old_pos += 1,
        EditOp::Add(_) => *new_pos += 1,
    }
}

fn format_hunk_header(
    old_before: usize,
    old_count: usize,
    new_before: usize,
    new_count: usize,
) -> String {
    let old_start = if old_count == 0 {
        old_before
    } else {
        old_before + 1
    };
    let new_start = if new_count == 0 {
        new_before
    } else {
        new_before + 1
    };
    format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@")
}

/// Inspects `path` without dereferencing symlinks and caps buffered reads at `MAX_DIFF_BYTES`.
pub fn observe_path_for_diff(path: &Path) -> FileObservation {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return FileObservation::Absent,
        Err(err) => return FileObservation::Unreadable(err.to_string()),
    };

    if meta.file_type().is_symlink() {
        return match fs::read_link(path) {
            Ok(target) => FileObservation::Symlink(target.to_string_lossy().into_owned()),
            Err(err) => FileObservation::Unreadable(err.to_string()),
        };
    }

    if !meta.file_type().is_file() {
        return FileObservation::NotAFile;
    }

    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return FileObservation::Absent,
        Err(err) => return FileObservation::Unreadable(err.to_string()),
    };

    match file.metadata() {
        Ok(opened_meta) if !opened_meta.file_type().is_file() => {
            return FileObservation::NotAFile;
        }
        Ok(_) => {}
        Err(err) => return FileObservation::Unreadable(err.to_string()),
    }

    let mut buf = Vec::new();
    if let Err(err) = file
        .by_ref()
        .take((MAX_DIFF_BYTES + 1) as u64)
        .read_to_end(&mut buf)
    {
        return FileObservation::Unreadable(err.to_string());
    }

    if buf.len() <= MAX_DIFF_BYTES {
        return FileObservation::Regular(buf);
    }

    let mut hasher = Sha256::new();
    hasher.update(&buf);
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => hasher.update(&chunk[..n]),
            Err(err) => return FileObservation::Unreadable(err.to_string()),
        }
    }
    let hex_digest = hex::encode(hasher.finalize());
    FileObservation::TooLarge {
        sha256_prefix: hex_digest[..12].to_string(),
    }
}

enum SideContent<'a> {
    Absent,
    Text(&'a str),
    NonText,
}

fn classify_bytes(bytes: &[u8]) -> (String, SideContent<'_>) {
    if !bytes.contains(&0) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            return (
                format!("text ({} bytes)", bytes.len()),
                SideContent::Text(text),
            );
        }
    }
    (
        format!("binary (sha256: {})", short_sha256(bytes)),
        SideContent::NonText,
    )
}

/// Builds a `DriftFileDiff` comparing expected bytes against an observed filesystem state.
pub fn diff_file_content(
    path: &str,
    expected: Option<&[u8]>,
    observed: FileObservation,
) -> DriftFileDiff {
    let (expected_status, expected_side) = match expected {
        None => ("absent".to_string(), SideContent::Absent),
        Some(bytes) => classify_bytes(bytes),
    };

    let (observed_status, observed_side) = match &observed {
        FileObservation::Absent => ("absent".to_string(), SideContent::Absent),
        FileObservation::Regular(bytes) => classify_bytes(bytes),
        FileObservation::Symlink(target) => (format!("symlink -> {target}"), SideContent::NonText),
        FileObservation::NotAFile => ("not a regular file".to_string(), SideContent::NonText),
        FileObservation::TooLarge { sha256_prefix } => (
            format!("too large (>256 KiB, sha256: {sha256_prefix})"),
            SideContent::NonText,
        ),
        FileObservation::Unreadable(err) => (format!("unreadable ({err})"), SideContent::NonText),
    };

    let (hunks, truncated) = match (expected_side, observed_side) {
        (SideContent::Text(exp), SideContent::Text(obs)) => {
            compute_unified_hunks(exp, obs, DEFAULT_DIFF_CONTEXT)
        }
        (SideContent::Text(exp), SideContent::Absent) => {
            compute_unified_hunks(exp, "", DEFAULT_DIFF_CONTEXT)
        }
        (SideContent::Absent, SideContent::Text(obs)) => {
            compute_unified_hunks("", obs, DEFAULT_DIFF_CONTEXT)
        }
        _ => (Vec::new(), false),
    };

    DriftFileDiff {
        path: path.to_string(),
        expected_status,
        observed_status,
        hunks,
        truncated,
    }
}

/// Formats `DriftDetails` into human-readable summary and unified diff lines.
pub fn format_drift_summary_lines(
    details: &DriftDetails,
    max_diff_lines: Option<usize>,
) -> Vec<String> {
    let mut lines = Vec::new();

    for field in &details.fields {
        lines.push(format!(
            "{}: expected {} | observed {}",
            field.name, field.expected, field.observed
        ));
    }

    for file in &details.files {
        lines.push(format!("--- expected ({})", file.path));
        lines.push(format!("+++ observed ({})", file.path));
        if file.hunks.is_empty() && (file.expected_status != file.observed_status || file.truncated)
        {
            lines.push(format!(
                "  status: expected {} | observed {}",
                file.expected_status, file.observed_status
            ));
        }
        for hunk in &file.hunks {
            lines.push(hunk.header.clone());
            for line in &hunk.lines {
                match line {
                    DiffLine::Context(s) => lines.push(format!(" {s}")),
                    DiffLine::Removed(s) => lines.push(format!("-{s}")),
                    DiffLine::Added(s) => lines.push(format!("+{s}")),
                }
            }
        }
        if file.truncated {
            lines.push(format!(
                "... (hunk diff truncated at {MAX_DIFF_LINES} lines)"
            ));
        }
    }

    for note in &details.notes {
        lines.push(note.clone());
    }

    if let Some(limit) = max_diff_lines {
        if lines.len() > limit {
            if limit == 0 {
                lines.clear();
            } else {
                let keep = limit - 1;
                let omitted = lines.len() - keep;
                lines.truncate(keep);
                lines.push(format!("... ({omitted} more lines truncated)"));
            }
        }
    }

    lines
}
