//! Project memory: durable facts saved across sessions in `.rift/memory.md`,
//! loaded into the system prompt alongside RIFT.md. Grown by the user
//! (`/remember`) and by the model (the `remember` tool) — the compounding
//! notebook a repo accumulates: build quirks, conventions, decisions.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Keep the memory readable and the context cost bounded: past this size,
/// appends refuse and ask for a manual prune (the file is plain markdown).
const MEMORY_MAX_BYTES: u64 = 16 * 1024;
/// How much memory content the system prompt loads (chars).
pub const MEMORY_PROMPT_CAP: usize = 4000;

pub fn memory_path(cwd: &Path) -> PathBuf {
    cwd.join(".rift/memory.md")
}

/// Append one fact as a dated bullet. Exact duplicates are dropped.
pub fn append_memory(cwd: &Path, fact: &str) -> Result<PathBuf> {
    let fact = fact.trim();
    if fact.is_empty() {
        bail!("nothing to remember — pass the fact to save");
    }
    if fact.lines().count() > 6 {
        bail!("memory entries are short facts (a few lines), not documents — distill it first");
    }
    let path = memory_path(cwd);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let line = format!("- {}", fact.replace('\n', "\n  "));
    if existing
        .lines()
        .any(|l| l == line.lines().next().unwrap_or_default())
    {
        bail!("that fact is already in {}", path.display());
    }
    if existing.len() as u64 > MEMORY_MAX_BYTES {
        bail!(
            "{} is over {}KB — prune it (it's plain markdown) before adding more",
            path.display(),
            MEMORY_MAX_BYTES / 1024
        );
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut content = existing;
    if content.is_empty() {
        content.push_str("# Project memory\n\nFacts saved across rift sessions (via /remember and the model's remember tool).\n\n");
    }
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&line);
    content.push('\n');
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The memory content for the system prompt (None = no memory yet). Over the
/// budget, whole entries are selected rather than a blind char cut: the
/// header always stays, the newest entries win (memory grows by appending,
/// and the latest learnings are the ones the current work is most likely to
/// need), and a note points at the full file for the older ones.
pub fn load_memory(cwd: &Path) -> Option<String> {
    let text = std::fs::read_to_string(memory_path(cwd)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MEMORY_PROMPT_CAP {
        return Some(trimmed.to_string());
    }
    Some(select_memory_entries(trimmed, MEMORY_PROMPT_CAP))
}

/// Approximate room reserved for the "entries omitted" pointer, so the
/// selection never overshoots the prompt budget to fit the note.
const MEMORY_NOTE_RESERVE: usize = 200;

/// Split a memory file into (header lines, entries). An entry starts at a
/// `- ` bullet and absorbs following lines up to the next bullet.
fn split_memory_entries(text: &str) -> (Vec<&str>, Vec<Vec<&str>>) {
    let mut header: Vec<&str> = vec![];
    let mut entries: Vec<Vec<&str>> = vec![];
    let mut current: Option<Vec<&str>> = None;
    for line in text.lines() {
        if line.trim_start().starts_with("- ") {
            if let Some(mut group) = current.take() {
                while group.last().is_some_and(|l| l.trim().is_empty()) {
                    group.pop();
                }
                entries.push(group);
            }
            current = Some(vec![line]);
        } else if let Some(group) = current.as_mut() {
            group.push(line);
        } else {
            header.push(line);
        }
    }
    if let Some(mut group) = current {
        while group.last().is_some_and(|l| l.trim().is_empty()) {
            group.pop();
        }
        entries.push(group);
    }
    (header, entries)
}

/// Budgeted view of an over-long memory file: header plus whole newest
/// entries, with an explicit pointer at the full file.
fn select_memory_entries(text: &str, cap: usize) -> String {
    let (header, entries) = split_memory_entries(text);
    if entries.is_empty() {
        // Freeform markdown (no bullets): fall back to a hard char cut.
        let mut shown: String = text.chars().take(cap).collect();
        shown.push_str("\n[memory truncated — read .rift/memory.md for the rest]");
        return shown;
    }
    let header_text = header.join("\n");
    let header_text = header_text.trim_end();
    let mut budget = cap.saturating_sub(header_text.chars().count() + MEMORY_NOTE_RESERVE);
    let mut kept: Vec<String> = vec![];
    for entry in entries.iter().rev() {
        let text = entry.join("\n");
        let len = text.chars().count() + 1;
        if len > budget {
            break;
        }
        budget -= len;
        kept.push(text);
    }
    kept.reverse();
    let mut out = String::new();
    if !header_text.is_empty() {
        out.push_str(header_text);
        out.push('\n');
    }
    for entry in &kept {
        out.push_str(entry);
        out.push('\n');
    }
    if kept.len() < entries.len() {
        out.push_str(&format!(
            "\n[memory budget: {} of {} entries shown (newest) — the rest are in \
             .rift/memory.md: read or grep that file when the task may touch an older note]",
            kept.len(),
            entries.len()
        ));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_load_dedup_and_caps() {
        let dir = std::env::temp_dir().join(format!("rift-memory-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_memory(&dir).is_none());

        append_memory(&dir, "tests need the vLLM server at 192.168.1.237 running").unwrap();
        append_memory(&dir, "cargo clippy must pass with -D warnings before push").unwrap();
        let loaded = load_memory(&dir).unwrap();
        assert!(loaded.contains("# Project memory"));
        assert!(loaded.contains("- tests need the vLLM server"));
        assert!(loaded.contains("- cargo clippy must pass"));

        // Exact duplicates refuse; empty and essay-length entries refuse.
        assert!(
            append_memory(&dir, "cargo clippy must pass with -D warnings before push").is_err()
        );
        assert!(append_memory(&dir, "   ").is_err());
        let essay = (0..10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(append_memory(&dir, &essay).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn over_budget_memory_keeps_whole_newest_entries() {
        let dir = std::env::temp_dir().join(format!("rift-memory-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".rift")).unwrap();

        let mut body = String::from("# Project memory\n\nFacts saved across rift sessions.\n");
        for i in 0..30 {
            body.push_str(&format!("- fact-{i:02} {}\n", "x".repeat(280)));
        }
        // A multi-line entry: both of its lines must survive together.
        body.push_str("- multi-line fact\n  second line of multi-line fact\n");
        assert!(body.chars().count() > MEMORY_PROMPT_CAP);
        std::fs::write(memory_path(&dir), &body).unwrap();

        let loaded = load_memory(&dir).unwrap();
        assert!(
            loaded.chars().count() <= MEMORY_PROMPT_CAP,
            "over budget: {}",
            loaded.chars().count()
        );
        // The newest entry is shown whole — a blind front-truncation would
        // drop it entirely or cut it mid-line.
        assert!(loaded.contains("multi-line fact"), "{loaded}");
        assert!(
            loaded.contains("second line of multi-line fact"),
            "{loaded}"
        );
        assert!(loaded.contains("fact-29"));
        assert!(
            !loaded.contains("fact-00"),
            "the oldest entries make way for the newest"
        );
        // The header and the pointer to the full file survive.
        assert!(loaded.starts_with("# Project memory"));
        assert!(loaded.contains("entries shown (newest)"));
        assert!(loaded.contains(".rift/memory.md"));

        // Freeform markdown without bullets falls back to a char cut.
        std::fs::write(memory_path(&dir), "x".repeat(MEMORY_PROMPT_CAP + 500)).unwrap();
        let loaded = load_memory(&dir).unwrap();
        assert!(loaded.contains("memory truncated"));
        assert!(loaded.chars().count() <= MEMORY_PROMPT_CAP + 80);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
