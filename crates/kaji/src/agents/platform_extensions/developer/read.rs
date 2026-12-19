use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::Deserialize;

use super::edit::resolve_path;

pub const DEFAULT_LIMIT: usize = 400;
pub const MAX_LIMIT: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50_000;
/// Remaining lines are counted only below this size, so a huge log costs
/// nothing beyond the window it was asked for.
const MAX_COUNTED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SUGGESTIONS: usize = 5;
pub const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadParams {
    pub path: String,
    /// First line, 1-based.
    pub offset: Option<u32>,
    /// Lines to read (default 400, max 2000).
    pub limit: Option<u32>,
}

pub struct ReadTool;

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

impl ReadTool {
    pub fn new() -> Self {
        Self
    }

    pub fn read_with_cwd(&self, params: ReadParams, working_dir: Option<&Path>) -> CallToolResult {
        let path = resolve_path(&params.path, working_dir);
        let offset = params.offset.unwrap_or(1).max(1) as usize;
        let limit = params
            .limit
            .map_or(DEFAULT_LIMIT, |limit| limit as usize)
            .clamp(1, MAX_LIMIT);
        match read_window(&path, &params.path, offset, limit) {
            Ok(text) => CallToolResult::success(vec![visible_text(text)]),
            Err(message) => CallToolResult::error(vec![visible_text(message)]),
        }
    }
}

impl Default for ReadTool {
    fn default() -> Self {
        Self::new()
    }
}

pub fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|image| extension.eq_ignore_ascii_case(image))
        })
}

/// A NUL byte in the first block is the usual sign of a binary file; text in
/// a legacy encoding still reads, with invalid sequences replaced.
pub fn looks_binary(head: &[u8]) -> bool {
    head.contains(&0)
}

fn read_window(path: &Path, shown: &str, offset: usize, limit: usize) -> Result<String, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(not_found(path, shown));
        }
        Err(error) => return Err(format!("Cannot read {shown}: {error}")),
    };
    if metadata.is_dir() {
        return Err(format!(
            "{shown} is a directory. List it with the shell (ls) or the tree tool."
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "{shown} is not a regular file (device, socket or pipe) and is not read."
        ));
    }

    let file = File::open(path).map_err(|error| format!("Cannot read {shown}: {error}"))?;
    let mut reader = BufReader::new(file);
    let head = reader
        .fill_buf()
        .map_err(|error| format!("Cannot read {shown}: {error}"))?;
    if head.is_empty() {
        return Ok(format!("{shown} is empty."));
    }
    if image::guess_format(head).is_ok() || (has_image_extension(path) && looks_binary(head)) {
        return Err(format!(
            "{shown} is an image. View it with the read_image tool."
        ));
    }
    if looks_binary(head) {
        return Err(format!(
            "{shown} is a binary file and is not shown. Inspect it with the shell (file, xxd | head)."
        ));
    }

    let mut output = String::new();
    let mut line = Vec::new();
    let mut number = 0usize;
    let mut last_shown = 0usize;
    let mut stopped_early = false;
    let end = offset.saturating_add(limit);
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| format!("Cannot read {shown}: {error}"))?;
        if read == 0 {
            break;
        }
        number += 1;
        if number < offset {
            continue;
        }
        let entry = format!("{number}\t{}\n", line_text(&line));
        if number >= end || (!output.is_empty() && output.len() + entry.len() > MAX_OUTPUT_BYTES) {
            stopped_early = true;
            break;
        }
        output.push_str(&entry);
        last_shown = number;
    }

    if last_shown == 0 {
        return Err(format!(
            "{shown} has {number} lines; offset {offset} is past the end."
        ));
    }

    let remaining = if stopped_early {
        count_lines(&mut reader, metadata.len()).map(|rest| rest + 1)
    } else {
        Some(0)
    };
    match remaining {
        Some(0) => {}
        Some(rest) => output.push_str(&format!(
            "[Lines {offset}-{last_shown} of {}. To read more, call read with offset={}.]\n",
            last_shown + rest,
            last_shown + 1
        )),
        None => output.push_str(&format!(
            "[Lines {offset}-{last_shown}; the file continues. To read more, call read with offset={}.]\n",
            last_shown + 1
        )),
    }
    Ok(output)
}

fn line_text(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let text = String::from_utf8_lossy(raw);
    let total = text.chars().count();
    if total <= MAX_LINE_CHARS {
        return text.into_owned();
    }
    let kept: String = text.chars().take(MAX_LINE_CHARS).collect();
    format!(
        "{kept} … [line cut: {} more characters]",
        total - MAX_LINE_CHARS
    )
}

/// Lines left in `reader`, or `None` for a file too large to count cheaply.
fn count_lines(reader: &mut impl BufRead, size: u64) -> Option<usize> {
    if size > MAX_COUNTED_BYTES {
        return None;
    }
    let mut lines = 0usize;
    let mut pending = false;
    loop {
        let buffer = reader.fill_buf().ok()?;
        if buffer.is_empty() {
            break;
        }
        lines += buffer.iter().filter(|byte| **byte == b'\n').count();
        pending = buffer.last() != Some(&b'\n');
        let consumed = buffer.len();
        reader.consume(consumed);
    }
    Some(lines + usize::from(pending))
}

fn not_found(path: &Path, shown: &str) -> String {
    let Some(parent) = path.parent().filter(|parent| parent.is_dir()) else {
        return format!("File not found: {shown} (its directory does not exist).");
    };
    let wanted = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut close: Vec<(usize, String)> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let distance = name_distance(&wanted, &name.to_lowercase())?;
            Some((distance, name))
        })
        .collect();
    close.sort();
    close.truncate(MAX_SUGGESTIONS);
    if close.is_empty() {
        return format!("File not found: {shown}.");
    }
    let names: Vec<String> = close.into_iter().map(|(_, name)| name).collect();
    format!(
        "File not found: {shown}. Similar names in its directory: {}.",
        names.join(", ")
    )
}

/// How far `candidate` is from `wanted`, when close enough to suggest: a
/// small edit distance, or one name containing the other's stem.
fn name_distance(wanted: &str, candidate: &str) -> Option<usize> {
    if wanted.is_empty() {
        return None;
    }
    let distance = edit_distance(wanted, candidate);
    if distance <= 2 {
        return Some(distance);
    }
    let stem = |name: &str| name.split('.').next().unwrap_or(name).to_string();
    let (wanted_stem, candidate_stem) = (stem(wanted), stem(candidate));
    let related = wanted_stem.len() >= 3
        && candidate_stem.len() >= 3
        && (candidate_stem.contains(&wanted_stem) || wanted_stem.contains(&candidate_stem));
    related.then_some(distance)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != *cb);
            current.push(substitution.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::platform_extensions::developer::edit::{EditTools, FileEditParams};

    fn read(path: &Path, offset: Option<u32>, limit: Option<u32>) -> (bool, String) {
        let result = ReadTool::new().read_with_cwd(
            ReadParams {
                path: path.to_string_lossy().into_owned(),
                offset,
                limit,
            },
            None,
        );
        let text = result.content[0].as_text().unwrap().text.clone();
        (result.is_error == Some(true), text)
    }

    fn numbered(lines: usize) -> String {
        (1..=lines).map(|n| format!("line {n}\n")).collect()
    }

    #[test]
    fn lines_are_numbered_from_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        fs::write(&path, "def f():\n    return 1\n").unwrap();
        assert_eq!(
            read(&path, None, None),
            (false, "1\tdef f():\n2\t    return 1\n".to_string())
        );
    }

    #[test]
    fn a_window_says_where_the_rest_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        fs::write(&path, numbered(30)).unwrap();
        let (error, text) = read(&path, Some(11), Some(5));
        assert!(!error);
        assert!(text.starts_with("11\tline 11\n"), "{text}");
        assert!(text.contains("15\tline 15\n"), "{text}");
        assert!(!text.contains("line 16"), "{text}");
        assert!(
            text.ends_with("[Lines 11-15 of 30. To read more, call read with offset=16.]\n"),
            "{text}"
        );
    }

    #[test]
    fn the_last_window_has_no_footer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        fs::write(&path, numbered(30)).unwrap();
        let (_, text) = read(&path, Some(26), Some(5));
        assert!(text.ends_with("30\tline 30\n"), "{text}");
    }

    #[test]
    fn the_default_window_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        fs::write(&path, numbered(DEFAULT_LIMIT + 10)).unwrap();
        let (_, text) = read(&path, None, None);
        assert!(text.contains(&format!("{DEFAULT_LIMIT}\tline {DEFAULT_LIMIT}\n")));
        assert!(text.ends_with(&format!(
            "of {}. To read more, call read with offset={}.]\n",
            DEFAULT_LIMIT + 10,
            DEFAULT_LIMIT + 1
        )));
        let (_, text) = read(&path, None, Some(u32::MAX));
        assert!(!text.contains("[Lines"), "the limit is capped, not refused");
    }

    #[test]
    fn an_offset_past_the_end_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.txt");
        fs::write(&path, numbered(3)).unwrap();
        assert_eq!(
            read(&path, Some(9), None),
            (
                true,
                format!("{} has 3 lines; offset 9 is past the end.", path.display())
            )
        );
    }

    #[test]
    fn a_binary_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.bin");
        fs::write(&path, [0u8, 1, 2, 3, 0, 255]).unwrap();
        let (error, text) = read(&path, None, None);
        assert!(error);
        assert!(text.contains("binary file"), "{text}");
    }

    #[test]
    fn an_image_points_to_read_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.png");
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        fs::write(&path, png).unwrap();
        let (error, text) = read(&path, None, None);
        assert!(error);
        assert!(text.contains("read_image"), "{text}");
    }

    #[test]
    fn a_directory_points_to_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let (error, text) = read(dir.path(), None, None);
        assert!(error);
        assert!(
            text.contains("is a directory") && text.contains("ls"),
            "{text}"
        );
    }

    #[test]
    fn a_missing_file_suggests_close_names() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("validation.py"), "").unwrap();
        fs::write(dir.path().join("server.py"), "").unwrap();
        let (error, text) = read(&dir.path().join("validaton.py"), None, None);
        assert!(error);
        assert!(
            text.contains("Similar names in its directory: validation.py."),
            "{text}"
        );

        let (_, text) = read(&dir.path().join("nothing-like-it.rs"), None, None);
        assert!(
            text.starts_with("File not found:") && !text.contains("Similar"),
            "{text}"
        );

        let (_, text) = read(&dir.path().join("gone/x.py"), None, None);
        assert!(text.contains("its directory does not exist"), "{text}");
    }

    #[test]
    fn long_lines_are_cut_and_say_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("min.js");
        fs::write(&path, "x".repeat(MAX_LINE_CHARS + 7)).unwrap();
        let (_, text) = read(&path, None, None);
        assert!(text.ends_with("[line cut: 7 more characters]\n"), "{text}");
    }

    #[test]
    fn invalid_utf8_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin1.txt");
        fs::write(&path, b"caf\xe9\n").unwrap();
        let (error, text) = read(&path, None, None);
        assert!(!error);
        assert_eq!(text, "1\tcaf\u{fffd}\n");
    }

    #[test]
    fn the_output_is_bounded_in_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.txt");
        let line = format!("{}\n", "y".repeat(1500));
        fs::write(&path, line.repeat(100)).unwrap();
        let (_, text) = read(&path, None, None);
        assert!(text.len() <= MAX_OUTPUT_BYTES + 200, "{}", text.len());
        assert!(
            text.contains("To read more, call read with offset="),
            "{text}"
        );
    }

    /// What a model copies from the numbered output into `before` is the file's
    /// own text: the edit tool takes it unchanged.
    #[test]
    fn text_read_is_accepted_by_the_edit_tool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("handlers.py");
        fs::write(
            &path,
            "def create(title):\n    if not title.strip():\n        raise ValueError\n",
        )
        .unwrap();
        let (_, text) = read(&path, Some(2), Some(2));
        let copied: Vec<&str> = text
            .lines()
            .map(|line| line.split_once('\t').unwrap().1)
            .collect();
        let edit = EditTools::new().file_edit_with_cwd(
            FileEditParams {
                path: path.to_string_lossy().into_owned(),
                before: copied.join("\n"),
                after: "    if not title or not title.strip():\n        raise ValueError".into(),
            },
            None,
        );
        assert_eq!(edit.is_error, Some(false), "{edit:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (error, text) = read(&path, None, None);
        assert!(error);
        assert!(text.contains("not a regular file"), "{text}");
    }
}
