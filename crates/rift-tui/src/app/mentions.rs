//! @-file mentions and user-message preview helpers.

use super::*;

/// Split free text into path-like tokens. Whitespace separates, except inside
/// '…'/"…" quotes — a file dragged into the terminal arrives quoted when its
/// path contains spaces — and a backslash-escaped space stays inside a token.
/// Backslashes are NOT generally escapes: Windows paths would lose their
/// separators otherwise.
pub(super) fn path_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' {
                    let mut peek = chars.clone();
                    match peek.next() {
                        Some(n) if n == q => {
                            chars = peek;
                            cur.push(n);
                        }
                        _ => cur.push(c),
                    }
                } else {
                    cur.push(c);
                }
            }
            None => {
                // A quote only groups when it OPENS a token: prose like
                // "what's wrong" must not swallow the rest of the line.
                if (c == '"' || c == '\'') && (cur.is_empty() || cur == "@") {
                    quote = Some(c);
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                } else if c == '\\' {
                    let mut peek = chars.clone();
                    match peek.next() {
                        Some(n) if n.is_whitespace() || n == '\'' || n == '"' => {
                            chars = peek;
                            cur.push(n);
                        }
                        _ => cur.push(c),
                    }
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Normalize one token into a path: drop a leading `@`, `file://` (and its
/// `localhost` host), and the punctuation people end sentences with.
pub(super) fn clean_token(tok: &str) -> String {
    const TRAIL: [char; 17] = [
        ',', '.', ';', ':', '!', '?', ')', ']', '}', '，', '。', '；', '：', '！', '？', '）', '】',
    ];
    let mut t = tok.strip_prefix('@').unwrap_or(tok).to_string();
    t = t.trim_end_matches(|c: char| TRAIL.contains(&c)).to_string();
    if let Some(rest) = t.strip_prefix("file://") {
        t = rest.strip_prefix("localhost").unwrap_or(rest).to_string();
    }
    // file:///C:/... leaves a leading slash before the drive letter.
    if cfg!(windows) {
        if let Some(rest) = t.strip_prefix('/') {
            if rest.as_bytes().get(1) == Some(&b':') {
                t = rest.to_string();
            }
        }
    }
    t
}

/// Only explicit @ mentions can attach files. Pasted paths remain text.
pub(super) fn expand_mentions(
    input: &str,
    ctx: &rift_core::ToolCtx,
) -> (String, Vec<String>, Vec<String>) {
    let mut expanded = input.to_string();
    let mut notes = Vec::new();
    let mut images = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for token in path_tokens(input) {
        if !token.starts_with('@') {
            continue;
        }
        let rel = clean_token(&token);
        if rel.is_empty() || !seen.insert(rel.clone()) {
            continue;
        }
        let path = match ctx.attachment_path(std::path::Path::new(&rel)) {
            Ok(path) => path,
            Err(_) => {
                notes.push(format!("@{rel} not found or blocked by permissions"));
                continue;
            }
        };
        if image_media_type(&path).is_some() {
            match rift_core::images::data_url(&path) {
                Ok((url, kb)) => {
                    images.push(url);
                    expanded.push_str(&format!("\n\n[attached image {rel} mentioned as @{rel}]"));
                    notes.push(format!(
                        "attached image {rel} ({kb} KB, needs a vision-capable model)"
                    ));
                }
                Err(e) => notes.push(format!("@{rel} could not attach: {e}")),
            }
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            notes.push(format!("@{rel} unreadable (binary?) — sent as plain text"));
            continue;
        };
        let (attach, label) = if rift_core::outline::supports(&path) {
            match rift_core::outline::outline_source(&path, &content) {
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
    (expanded, notes, images)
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
