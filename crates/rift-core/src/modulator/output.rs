//! Large command output: the model gets the parts that matter, the whole
//! text goes to a file it can `read` or `grep`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MIN_BYTES: usize = 16 << 10;
const MIN_LINES: usize = 300;
const HEAD: usize = 30;
const TAIL: usize = 60;
const MAX_ERRORS: usize = 40;
const MAX_LINE: usize = 400;
/// The reference itself must stay well under what it replaces.
const MAX_SHOWN: usize = 10 << 10;
const KEEP_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const KEEP_TOTAL: u64 = 200 << 20;

/// Where stored output lives: outside the project, next to the sessions.
pub(crate) fn store_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("rift/tool-output"))
}

/// Store `text` under `dir` and return what the model sees instead. `None`
/// leaves the normal output in place (small enough, or not writable).
pub(crate) fn store(dir: &Path, text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    if text.len() < MIN_BYTES && lines.len() < MIN_LINES {
        return None;
    }
    // A few enormous lines: nothing to select by line.
    if lines.len() < HEAD {
        return None;
    }
    std::fs::create_dir_all(dir).ok()?;
    restrict(dir);
    prune(dir);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_micros();
    let path = dir.join(format!("{stamp}-{}.txt", std::process::id()));
    std::fs::write(&path, text).ok()?;
    Some(summarize(&lines, text.len(), &path))
}

fn summarize(lines: &[&str], bytes: usize, path: &Path) -> String {
    let n = lines.len();
    let tail_from = n.saturating_sub(TAIL).max(HEAD);
    let clip = |l: &str| -> String {
        if l.len() <= MAX_LINE {
            l.to_string()
        } else {
            format!("{}…", &l[..crate::tools::floor_boundary(l, MAX_LINE)])
        }
    };
    let errors: Vec<usize> = (HEAD..tail_from)
        .filter(|i| looks_like_error(lines[*i]))
        .collect();
    let mut out = format!(
        "[{n} lines, {} KB. Full output saved to {}. Read a range of it with offset/limit, or \
         grep it, instead of running the command again.]\n",
        bytes.div_ceil(1024),
        path.display()
    );
    let mut push = |l: &str| {
        out.push_str(&clip(l));
        out.push('\n');
    };
    lines[..HEAD].iter().for_each(|l| push(l));
    if !errors.is_empty() {
        push(&format!(
            "... [lines {}-{tail_from}: {} that look like errors, with line numbers]",
            HEAD + 1,
            errors.len()
        ));
        for i in errors.iter().take(MAX_ERRORS) {
            push(&format!("{}: {}", i + 1, lines[*i]));
        }
    } else if tail_from > HEAD {
        push(&format!("... [lines {}-{tail_from} not shown]", HEAD + 1));
    }
    lines[tail_from..].iter().for_each(|l| push(l));
    crate::tools::truncate_middle(out.trim_end(), MAX_SHOWN)
}

fn looks_like_error(line: &str) -> bool {
    let l = line.trim_start();
    let lower = l.to_ascii_lowercase();
    lower.starts_with("error")
        || lower.starts_with("fatal")
        || lower.starts_with("fail")
        || lower.starts_with("not ok")
        || lower.starts_with("panic")
        || lower.contains("panicked at")
        || lower.contains("error:")
        || lower.contains("exception:")
        || lower.contains("assertionerror")
        || lower.contains(" failed")
        || l.starts_with(['✗', '✖'])
}

/// Command output can hold anything; keep the directory to its owner.
#[cfg(unix)]
fn restrict(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict(_: &Path) {}

/// Drop files past their age, then the oldest ones past the total size.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut total = 0;
    for (modified, len, path) in files {
        total += len;
        let old = now.duration_since(modified).is_ok_and(|age| age > KEEP_FOR);
        if old || total > KEEP_TOTAL {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::workspace::tests::temp_dir;
    use super::*;

    #[test]
    fn large_output_keeps_ends_and_errors_and_points_at_the_rest() {
        let dir = temp_dir("output");
        let mut lines: Vec<String> = (1..=2000).map(|i| format!("line {i}")).collect();
        lines[999] = "error[E0308]: mismatched types".into();
        let text = lines.join("\n");
        let shown = store(&dir, &text).unwrap();
        assert!(shown.len() <= MAX_SHOWN + 100, "{}", shown.len());
        for want in ["line 1\n", "1000: error[E0308]", "line 2000", "2000 lines"] {
            assert!(shown.contains(want), "{want} missing:\n{shown}");
        }
        assert!(!shown.contains("line 500\n"));
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        assert!(shown.contains(&file.path().display().to_string()));
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordinary_output_is_left_alone() {
        let dir = temp_dir("output-small");
        assert!(store(&dir, "fine\n").is_none());
        assert!(store(&dir, &"x".repeat(40_000)).is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
