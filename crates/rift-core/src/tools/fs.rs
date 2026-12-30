//! File-reading and file-mutating tools: `read`, `write`, `edit`.

use serde_json::json;

use super::*;

const READ_MAX_LINES: usize = 2000;
const READ_MAX_LINE_CHARS: usize = 2000;
const READ_MAX_BYTES: usize = 50_000;
/// Hydrate-on-demand: an unbounded `read` of a source file longer than this
/// returns its line-numbered outline instead of a huge head — the model then
/// fetches exactly the ranges it needs. Explicit offset/limit always bypasses.
const READ_HYDRATE_LINES: usize = 500;

// ---------------------------------------------------------------- read

pub(super) struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Read a text file. Returns line-numbered content. An unbounded read of a large source file returns its outline first — pass offset/limit to read exact line ranges. Sharing images requires user consent."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": {"type": "string", "description": "File path (relative to the working directory or absolute)"},
                "offset": {"type": "integer", "description": "1-based line number to start from (default 1)"},
                "limit": {"type": "integer", "description": "Max lines to return (default 2000)"}
            }
        })
    }
    async fn execute_with_image(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolCtx,
    ) -> Result<(String, Option<String>)> {
        let path = Path::new(req_str(args, "path")?);
        let Some(mime) = crate::images::media_type(path) else {
            return Ok((self.execute(args, ctx).await?, None));
        };
        let ask = ctx
            .ask
            .as_ref()
            .ok_or_else(|| anyhow!("image sharing requires interactive approval"))?;
        let target = ctx.attachment_path(path)?;
        if crate::images::media_type(&target) != Some(mime) {
            bail!("image target type does not match");
        }
        let (reply, answer) = tokio::sync::oneshot::channel();
        ask.send(AskRequest {
            question: format!("Share image {target:?} with the configured model?"),
            detail: vec![],
            choices: vec!["deny".into(), "share once".into()],
            reply,
        })
        .map_err(|_| anyhow!("image approval unavailable"))?;
        if !matches!(answer.await.as_deref(), Ok("share once"))
            || ctx.attachment_path(path)? != target
        {
            bail!("image sharing denied or target changed");
        }
        let (url, kb) = crate::images::data_url(&target)?;
        Ok((format!("Attached {mime} image ({kb} KB)"), Some(url)))
    }

    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let path = ctx.resolve(req_str(args, "path")?);
        ctx.check_read_allowed("read", &path)?;
        if crate::images::media_type(&path).is_some() {
            bail!("image sharing requires approval");
        }
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("{}", enoent_hint(&ctx.cwd, &path).await)
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        if looks_binary(&bytes) {
            bail!("{} appears to be a binary file", path.display());
        }
        let text = String::from_utf8_lossy(&bytes);
        let offset = opt_u64(args, "offset").unwrap_or(1).max(1) as usize;
        let limit = opt_u64(args, "limit").unwrap_or(READ_MAX_LINES as u64) as usize;
        let limit = limit.min(READ_MAX_LINES);

        let total_lines = text.lines().count();
        if total_lines == 0 {
            // A legitimately empty file, not a bad offset — an error here
            // sends the model chasing other offsets.
            return Ok("(empty file)\n".into());
        }
        // Hydrate-on-demand (v0.8): outline first for big files, exact
        // ranges as the model asks. Only when the model gave no bounds —
        // an explicit offset/limit is always honored verbatim.
        let bounded = args.contains_key("offset") || args.contains_key("limit");
        if !bounded && total_lines > READ_HYDRATE_LINES && crate::outline::supports(&path) {
            if let Ok(outline) = crate::outline::outline_source(&path, &text) {
                return Ok(format!(
                    "{} has {total_lines} lines — showing its outline (line numbers on the left). \
                     Re-read with offset/limit for the exact ranges you need.\n{outline}",
                    path.display()
                ));
            }
        }
        let mut out = String::new();
        let mut shown = 0usize;
        for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
            let line = if line.len() > READ_MAX_LINE_CHARS {
                &line[..floor_boundary(line, READ_MAX_LINE_CHARS)]
            } else {
                line
            };
            out.push_str(&format!("{:>5}\t{}\n", i + 1, line));
            shown += 1;
            if out.len() > READ_MAX_BYTES {
                out.push_str(&format!(
                    "[truncated at {} bytes; use offset/limit to read more]\n",
                    READ_MAX_BYTES
                ));
                break;
            }
        }
        if shown == 0 {
            bail!(
                "offset {} is past the end of the file ({} lines)",
                offset,
                total_lines
            );
        }
        if offset - 1 + shown < total_lines {
            out.push_str(&format!(
                "[showing lines {}-{} of {}; continue with offset={}]\n",
                offset,
                offset - 1 + shown,
                total_lines,
                offset + shown
            ));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- write

pub(super) struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file with the given content. Creates parent directories."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["path", "content"],
            "properties": {
                "path": {"type": "string", "description": "File path to write"},
                "content": {"type": "string", "description": "Full file content"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let path = ctx.resolve(req_str(args, "path")?);
        let content = req_str(args, "content")?;
        // Snapshot as bytes: a prior read failure other than NotFound must
        // abort the write, not degrade to "file didn't exist" — undo would
        // then delete a file it should restore. Read before the approval so
        // the prompt can show what actually changes.
        let prior = match tokio::fs::read(&path).await {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot snapshot {} for undo", path.display()))
            }
        };
        let summary = format!("{} ({} bytes)", path.display(), content.len());
        // Binary prior: no line diff to review — plain approval prompt.
        let content = match &prior {
            Some(bytes) if looks_binary(bytes) => {
                ctx.check_approval(
                    "write",
                    Some(&path),
                    &summary,
                    vec!["(overwriting a binary file)".into()],
                )
                .await?;
                content.to_string()
            }
            _ => {
                let old = prior
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                let diff = preview_diff(&old, content, 40);
                // Interactive review may return a hunk-filtered subset.
                ctx.review_edit("write", &path, &old, content, &summary, diff)
                    .await?
            }
        };
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        ctx.record_edit(path.clone(), prior.clone());
        tokio::fs::write(&path, &content)
            .await
            .with_context(|| format!("cannot write {}", path.display()))?;
        // Surface what actually changed (post-review content) — skipped for
        // binary priors, where a line diff means nothing.
        if !prior.as_ref().is_some_and(|b| looks_binary(b)) {
            let old = prior
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            ctx.record_last_diff(&path, preview_diff(&old, &content, 80));
        }
        let mut result = format!("Wrote {} bytes to {}", content.len(), path.display());
        if content != req_str(args, "content")? {
            result.push_str(
                "\nNOTE: the user accepted only part of your proposal in review — re-read the file to see what was applied.",
            );
        }
        // Diagnostics before the hooks: hooks may rewrite the file (fmt),
        // and the server should see exactly what was written.
        if let Some(diags) = ctx.lsp_diagnostics(&path, &content).await {
            result.push_str(&format!("\n── diagnostics ──\n{diags}"));
        }
        if let Some(report) = ctx.run_post_edit_hooks(&path).await {
            result.push_str(&report);
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------- edit

/// Reconcile line endings between `old_string`/`new_string` and the on-disk
/// text. The read tool strips `\r` from CRLF files (via `str::lines`), so
/// models routinely produce LF-only strings for Windows files that never match
/// the raw CRLF bytes. When the literal `old` isn't present but the file's
/// dominant line ending differs, promote/demote `old` (and `new`) to the file's
/// convention so the match succeeds and the write keeps the file's endings.
/// Only rewrites when the converted `old` actually matches; genuine mismatches
/// fall through unchanged so the normal diagnostics still fire.
fn reconcile_line_endings(text: &str, old: &str, new: &str) -> (String, String) {
    if text.contains(old) {
        return (old.to_string(), new.to_string());
    }
    let to_crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
    let to_lf = |s: &str| s.replace("\r\n", "\n");
    let file_crlf = text.contains("\r\n");
    if file_crlf && !old.contains('\r') {
        // File is CRLF, old_string arrived LF-only: promote both to CRLF.
        let old_crlf = to_crlf(old);
        if text.contains(&old_crlf) {
            return (old_crlf, to_crlf(new));
        }
    } else if !file_crlf && old.contains("\r\n") {
        // File is LF, old_string carries CRLF: demote both to LF.
        let old_lf = to_lf(old);
        if text.contains(&old_lf) {
            return (old_lf, to_lf(new));
        }
    }
    (old.to_string(), new.to_string())
}

pub(super) struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> &str {
        "Replace an exact string in a file. old_string must match exactly (including whitespace) and be unique unless replace_all is true."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["path", "old_string", "new_string"],
            "properties": {
                "path": {"type": "string", "description": "File to edit"},
                "old_string": {"type": "string", "description": "Exact text to find"},
                "new_string": {"type": "string", "description": "Replacement text"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let path = ctx.resolve(req_str(args, "path")?);
        let old = req_str(args, "old_string")?;
        let new = req_str(args, "new_string")?;
        if old.is_empty() {
            bail!("old_string must not be empty");
        }
        if old == new {
            bail!("old_string and new_string are identical");
        }
        let replace_all = args
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("{}", enoent_hint(&ctx.cwd, &path).await)
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        // The read tool renders CRLF files with their \r stripped (str::lines
        // drops it), so a model copying those lines back produces an LF-only
        // old_string that never matches the raw CRLF text on disk — the loop
        // that leaves Windows edits stuck. Reconcile the line endings so the
        // match succeeds and the replacement preserves the file's convention.
        let (old, new) = reconcile_line_endings(&text, old, new);
        let (old, new): (&str, &str) = (&old, &new);
        let count = text.matches(old).count();
        if count == 0 {
            // Diagnose WHY it didn't match so the model can fix the call in
            // one step instead of re-reading and guessing.
            let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            if norm(&text).contains(&norm(old)) {
                bail!(
                    "old_string not found in {}, but the same text DOES exist with different whitespace/indentation. \
                     Re-read those lines and copy them exactly (tabs vs spaces, line breaks).",
                    path.display()
                );
            }
            if let Some((line_no, line)) = closest_line(&text, old) {
                bail!(
                    "old_string not found in {}. Closest match is line {line_no}: `{line}`. \
                     Read around that line and use its exact text.",
                    path.display()
                );
            }
            bail!(
                "old_string not found in {}. Read the file again and match the text exactly.",
                path.display()
            );
        }
        if count > 1 && !replace_all {
            bail!("old_string occurs {count} times in {}; include more surrounding context to make it unique, or set replace_all", path.display());
        }
        let updated = if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        // Interactive review may return a hunk-filtered subset of the change.
        let applied = ctx
            .review_edit(
                "edit",
                &path,
                &text,
                &updated,
                &path.display().to_string(),
                preview_diff(&text, &updated, 40),
            )
            .await?;
        ctx.record_edit(path.clone(), Some(text.clone().into_bytes()));
        tokio::fs::write(&path, &applied).await?;
        ctx.record_last_diff(&path, preview_diff(&text, &applied, 80));
        let mut result = format!(
            "Edited {} ({} replacement{})",
            path.display(),
            count,
            if count == 1 { "" } else { "s" }
        );
        if applied != updated {
            result.push_str(
                "\nNOTE: the user accepted only part of your proposal in review — re-read the file to see what was applied.",
            );
        }
        if let Some(diags) = ctx.lsp_diagnostics(&path, &applied).await {
            result.push_str(&format!("\n── diagnostics ──\n{diags}"));
        }
        if let Some(report) = ctx.run_post_edit_hooks(&path).await {
            result.push_str(&report);
        }
        Ok(result)
    }
}
