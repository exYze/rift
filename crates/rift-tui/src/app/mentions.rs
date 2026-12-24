//! @-file mentions and user-message preview helpers.

use super::*;

/// Expand `@path` tokens: for each existing file, append an outline (or a
/// capped head for unsupported types) to the prompt. Token-stingy on purpose
/// — the model can still `read` for exact lines. Returns the expanded prompt
/// and activity-log notes about what was attached.
pub(super) fn expand_mentions(
    input: &str,
    cwd: &std::path::Path,
) -> (String, Vec<String>, Vec<String>) {
    let mut expanded = input.to_string();
    let mut notes = Vec::new();
    let mut images = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for token in input.split_whitespace() {
        let Some(rel) = token.strip_prefix('@') else {
            continue;
        };
        let rel = rel.trim_end_matches([',', '.', ';', ':', '!', '?', ')']);
        if rel.is_empty() || !seen.insert(rel.to_string()) {
            continue;
        }
        let path = if std::path::Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            cwd.join(rel)
        };
        attach_mention(rel, &path, &mut expanded, &mut notes, &mut images);
    }
    (expanded, notes, images)
}

/// Attach one mentioned file to a prompt: an image rides as a base64 data
/// URL in `images`, anything else appends its outline (or a capped head) to
/// `expanded`; `notes` gets an activity-log line either way. `rel` is how
/// the file was named. Shared with `rift acp`, where an editor's file
/// references (`resource_link` blocks) get the same treatment as a typed
/// `@path`.
pub(crate) fn attach_mention(
    rel: &str,
    path: &std::path::Path,
    expanded: &mut String,
    notes: &mut Vec<String>,
    images: &mut Vec<String>,
) {
    if !path.is_file() {
        notes.push(format!("@{rel} not found — sent as plain text"));
        return;
    }
    // Images attach as base64 for vision models; text keeps the
    // token-stingy outline treatment.
    if let Some(mime) = image_media_type(path) {
        match read_image_data_url(path, mime) {
            Ok((url, kb)) => {
                images.push(url);
                expanded.push_str(&format!("\n\n[attached image {rel} — mentioned as @{rel}]"));
                notes.push(format!(
                    "attached image {rel} ({kb} KB — needs a vision-capable model)"
                ));
            }
            Err(e) => notes.push(format!("@{rel}: {e} — sent as plain text")),
        }
        return;
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        notes.push(format!("@{rel} unreadable (binary?) — sent as plain text"));
        return;
    };
    let (attach, label) = if rift_core::outline::supports(path) {
        match rift_core::outline::outline_source(path, &content) {
            Ok(o) => (o, "outline"),
            Err(_) => (head_of(&content), "head"),
        }
    } else {
        (head_of(&content), "head")
    };
    let attach: String = attach.chars().take(6000).collect();
    expanded.push_str(&format!(
        "\n\n[attached {label} of {rel} — mentioned as @{rel}]\n{attach}"
    ));
    notes.push(format!(
        "attached {label} of {rel} ({} chars)",
        attach.chars().count()
    ));
}

/// Compact display form of a seeded (resumed) user message. Expanded command
/// prompts (/mcp new, /init, goal continuations…) run pages long and would
/// wall off the resumed transcript — the user never saw the expansion live
/// either, only the line they typed. Bookkeeping prefixes (the Esc-interrupt
/// and mid-turn delivery notes) are display noise and get stripped.
pub(super) fn seed_user_preview(content: &str) -> String {
    let content = rift_core::user_sent_text(content);
    const KEEP_LINES: usize = 8;
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= KEEP_LINES {
        content.to_string()
    } else {
        format!(
            "{}\n… [{} more lines]",
            lines[..KEEP_LINES].join("\n"),
            lines.len() - KEEP_LINES
        )
    }
}

/// First lines of a file, for @-mentions of types the outliner doesn't know.
pub(super) fn head_of(content: &str) -> String {
    let total = content.lines().count();
    let mut out: String = content.lines().take(80).collect::<Vec<_>>().join("\n");
    if total > 80 {
        out.push_str(&format!(
            "\n[... {} more lines — use the read tool for the rest]",
            total - 80
        ));
    }
    out
}
