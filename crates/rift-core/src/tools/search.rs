//! Discovery tools: `ls`, `grep`, `outline`, `repo_map`, `glob`.

use serde_json::json;

use super::*;

const GREP_MAX_MATCHES: usize = 100;
const GLOB_MAX_RESULTS: usize = 200;

// ---------------------------------------------------------------- ls

pub(super) struct LsTool;

#[async_trait]
impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
    }
    fn description(&self) -> &str {
        "List the entries of a directory."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory path (default: working directory)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let path = ctx.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or("."));
        ctx.check_list_allowed("ls", &path)?;
        let rules = ctx.rules_snapshot();
        let mut rd = tokio::fs::read_dir(&path)
            .await
            .with_context(|| format!("cannot list {}", path.display()))?;
        let mut entries = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            // Individually denied entries stay out of the listing too.
            if rules.read_denied("ls", &path.join(e.file_name()), &ctx.cwd) {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let is_dir = e.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            entries.push(if is_dir { format!("{name}/") } else { name });
        }
        entries.sort();
        if entries.is_empty() {
            return Ok("(empty directory)".into());
        }
        Ok(entries.join("\n"))
    }
}

// ---------------------------------------------------------------- grep

pub(super) struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regex. Respects .gitignore. Returns path:line: text matches."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["pattern"],
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string", "description": "Directory or file to search (default: working directory)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let pattern = req_str(args, "pattern")?.to_string();
        let root = ctx.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or("."));
        ctx.check_list_allowed("grep", &root)?;
        let cwd = ctx.cwd.clone();
        let rules = ctx.rules_snapshot();
        // File walking + regex matching is blocking work.
        tokio::task::spawn_blocking(move || {
            let re = regex::Regex::new(&pattern).map_err(|e| anyhow!("invalid regex: {e}"))?;
            let mut results = Vec::new();
            let walker = ignore::WalkBuilder::new(&root).hidden(true).build();
            'outer: for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                // Deny rules (`Read(secrets/**)`) hold inside the walk too.
                if rules.read_denied("grep", entry.path(), &cwd) {
                    continue;
                }
                let Ok(bytes) = std::fs::read(entry.path()) else {
                    continue;
                };
                if looks_binary(&bytes) {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                for (i, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        let display = entry.path().strip_prefix(&cwd).unwrap_or(entry.path());
                        let line = if line.len() > 250 {
                            &line[..floor_boundary(line, 250)]
                        } else {
                            line
                        };
                        results.push(format!(
                            "{}:{}: {}",
                            display.display(),
                            i + 1,
                            line.trim_end()
                        ));
                        if results.len() >= GREP_MAX_MATCHES {
                            results.push(format!(
                                "[stopped at {GREP_MAX_MATCHES} matches; narrow the pattern]"
                            ));
                            break 'outer;
                        }
                    }
                }
            }
            if results.is_empty() {
                return Ok("no matches".to_string());
            }
            Ok(results.join("\n"))
        })
        .await?
    }
}

// ---------------------------------------------------------------- outline

pub(super) struct OutlineTool;

#[async_trait]
impl Tool for OutlineTool {
    fn name(&self) -> &str {
        "outline"
    }
    fn description(&self) -> &str {
        "Get a signatures-only skeleton of a source file (functions, classes, types with line numbers, bodies hidden). 10-20x cheaper than read — use this first, then read only the line ranges you need."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": {"type": "string", "description": "Source file (.rs .py .js .jsx .ts .tsx .go)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let path = ctx.resolve(req_str(args, "path")?);
        ctx.check_read_allowed("outline", &path)?;
        let source = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))?;
        tokio::task::spawn_blocking(move || crate::outline::outline_source(&path, &source)).await?
    }
}

// ---------------------------------------------------------------- repo_map

pub(super) struct RepoMapTool;

#[async_trait]
impl Tool for RepoMapTool {
    fn name(&self) -> &str {
        "repo_map"
    }
    fn description(&self) -> &str {
        "Overview of the codebase: outlines of the most recently modified source files. Use this to orient before searching or reading."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Root directory (default: working directory)"},
                "max_files": {"type": "integer", "description": "Max files to include (default 20)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let root = ctx.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or("."));
        let max_files = opt_u64(args, "max_files").unwrap_or(20).min(60) as usize;
        let cwd = ctx.cwd.clone();
        tokio::task::spawn_blocking(move || {
            // Most recently modified supported source files first.
            let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            let walker = ignore::WalkBuilder::new(&root).hidden(true).build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let path = entry.path();
                if !crate::outline::supports(path) {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                files.push((mtime, path.to_path_buf()));
            }
            if files.is_empty() {
                return Ok("no supported source files found (.rs .py .js .jsx .ts .tsx .go)".to_string());
            }
            files.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
            let total_found = files.len();
            // Bound the ranking pool: newest 200 files are outlined/parsed;
            // in a bigger repo the long tail was never going to make the map.
            files.truncate(200);

            // Persistent outline cache: a (mtime, size) hit skips the read
            // AND the tree-sitter parse — on big repos that's most of the
            // tool's cost across sessions.
            let mut cache = crate::outline_cache::OutlineCache::load(&root);
            let mut entries: Vec<(std::time::SystemTime, PathBuf, String, Vec<String>)> = Vec::new();
            for (mtime, path) in files {
                let Ok(meta) = std::fs::metadata(&path) else { continue };
                let (outline, imports) = match cache.get(&path, &meta) {
                    Some(hit) => hit,
                    None => {
                        let Ok(source) = std::fs::read_to_string(&path) else { continue };
                        let Ok(fresh) = crate::outline::outline_source(&path, &source) else { continue };
                        let imports = crate::outline::extract_imports(&path, &source);
                        cache.insert(&path, &meta, fresh.clone(), imports.clone());
                        (fresh, imports)
                    }
                };
                entries.push((mtime, path, outline, imports));
            }
            cache.save();

            // Ranking v2 (docs/ROADMAP.md v0.8): centrality first, recency
            // as tiebreak. A file's in-degree = how many sibling files
            // import its stem — central modules make the map even when they
            // weren't touched recently. Repos with no resolvable imports
            // degrade to the old pure-recency order.
            let mut in_degree: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
            for (_, _, _, imports) in &entries {
                for import in imports {
                    in_degree.entry(import.clone()).or_insert(0);
                }
            }
            for (_, path, _, _) in &entries {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let stem = stem.to_lowercase();
                    let count = entries
                        .iter()
                        .filter(|(_, p, _, imports)| p != path && imports.contains(&stem))
                        .count() as u32;
                    in_degree.insert(stem, count);
                }
            }
            entries.sort_by_key(|(mtime, path, _, _)| {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                std::cmp::Reverse((in_degree.get(&stem).copied().unwrap_or(0), *mtime))
            });

            let mut out = String::new();
            let mut included = 0;
            for (_, path, outline, _) in entries.into_iter().take(max_files) {
                let display = path.strip_prefix(&cwd).unwrap_or(&path);
                out.push_str(&format!("=== {} ===\n{outline}\n", display.display()));
                included += 1;
                if out.len() > 24_000 {
                    out.push_str("[repo map truncated at 24KB]\n");
                    break;
                }
            }
            if total_found > included {
                out.push_str(&format!(
                    "[{included} of {total_found} source files shown, most-imported first then newest; use outline for specific files]\n"
                ));
            }
            Ok(out)
        })
        .await?
    }
}

// ---------------------------------------------------------------- glob

pub(super) struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }
    fn description(&self) -> &str {
        "Find files matching a glob pattern like **/*.rs. Respects .gitignore."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["pattern"],
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern, e.g. **/*.rs or src/*.toml"},
                "path": {"type": "string", "description": "Root directory to search (default: working directory)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let pattern = req_str(args, "pattern")?.to_string();
        let root = ctx.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or("."));
        ctx.check_list_allowed("glob", &root)?;
        let cwd = ctx.cwd.clone();
        let rules = ctx.rules_snapshot();
        tokio::task::spawn_blocking(move || {
            let glob = globset::GlobBuilder::new(&pattern)
                .literal_separator(false)
                .build()
                .map_err(|e| anyhow!("invalid glob: {e}"))?
                .compile_matcher();
            let mut results = Vec::new();
            let walker = ignore::WalkBuilder::new(&root).hidden(true).build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                // Deny rules hide matching paths from listings too.
                if rules.read_denied("glob", entry.path(), &cwd) {
                    continue;
                }
                let rel = entry.path().strip_prefix(&root).unwrap_or(entry.path());
                if glob.is_match(rel) {
                    results.push(rel.display().to_string());
                    if results.len() >= GLOB_MAX_RESULTS {
                        results.push(format!("[stopped at {GLOB_MAX_RESULTS} results]"));
                        break;
                    }
                }
            }
            if results.is_empty() {
                return Ok("no files matched".to_string());
            }
            results.sort();
            Ok(results.join("\n"))
        })
        .await?
    }
}
