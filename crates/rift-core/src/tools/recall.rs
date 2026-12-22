//! The `recall` tool: keyword search over this project's saved session
//! transcripts — the way back to exact details compaction summarized away.

use serde_json::json;

use super::*;

/// Keyword search over this project's saved session transcripts — the way
/// back to exact details a compaction summary (or an earlier session)
/// dropped.
pub(super) struct RecallTool;

#[async_trait]
impl Tool for RecallTool {
    fn name(&self) -> &str {
        "recall"
    }
    fn description(&self) -> &str {
        "Search the raw transcripts of this project's PAST sessions (and earlier parts of \
         this one that compaction summarized away) for a keyword or phrase. Use it when you \
         need exact details the current context no longer carries: a command that was run, \
         an exact error, a file path, a decision and its reason, an earlier answer. \
         Case-insensitive substring match."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {"type": "string", "description": "Keyword or phrase to search for"},
                "limit": {"type": "integer", "description": "Max matches to return (1-10, default 5)"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let query = req_str(args, "query")?;
        let limit = opt_u64(args, "limit").unwrap_or(5).clamp(1, 10) as usize;
        let r = crate::session::recall(&ctx.cwd, query, limit)?;
        if r.hits.is_empty() {
            return Ok(format!(
                "no matches for \"{query}\" in {} scanned session(s)",
                r.scanned
            ));
        }
        let mut out = format!(
            "{} match(es) for \"{query}\" — scanned the {} newest of {} saved session(s):\n",
            r.hits.len(),
            r.scanned,
            r.available
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let age = |saved_at: u64| {
            let secs = now.saturating_sub(saved_at);
            if secs < 90 {
                format!("{secs}s")
            } else if secs < 5_400 {
                format!("{}m", secs / 60)
            } else if secs < 172_800 {
                format!("{}h", secs / 3_600)
            } else {
                format!("{}d", secs / 86_400)
            }
        };
        for h in &r.hits {
            out.push_str(&format!(
                "\n— {} (saved {} ago) [{}]:\n  {}\n",
                h.session,
                age(h.saved_at),
                h.role,
                h.snippet
            ));
        }
        Ok(out)
    }
}
