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
        "Ask permission to search this project's previous user and assistant messages for a phrase. Tool results and arguments are excluded."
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
        if query.trim().is_empty()
            || query.chars().count() > 160
            || query.chars().any(char::is_control)
        {
            bail!("provide a single search phrase of up to 160 characters");
        }
        // Disclosure requires a positive response for this query, even in auto-approve mode.
        let ask = ctx
            .ask
            .as_ref()
            .ok_or_else(|| anyhow!("recall requires interactive approval"))?;
        let (reply, answer) = tokio::sync::oneshot::channel();
        ask.send(AskRequest {
            question: format!("Search this project's past chats for {query:?} and share up to {limit} excerpts with the model?"),
            detail: vec![],
            choices: vec!["deny".into(), "share once".into()],
            reply,
        }).map_err(|_| anyhow!("recall approval unavailable"))?;
        if !matches!(answer.await.as_deref(), Ok("share once")) {
            bail!("recall denied");
        }
        let r = crate::session::recall(ctx, query, limit)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recall_denies_without_explicit_consent() {
        let ctx = ToolCtx::new(std::env::temp_dir()).with_approval(false);
        let args = json!({"query":"work"});
        let args = args.as_object().unwrap();
        assert!(RecallTool.execute(args, &ctx).await.is_err());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ctx.with_interaction(tx);
        let (result, ()) = tokio::join!(RecallTool.execute(args, &ctx), async {
            let request = rx.recv().await.unwrap();
            assert_eq!(request.choices[0], "deny");
            request.reply.send("deny".into()).unwrap();
        });
        assert!(result.unwrap_err().to_string().contains("denied"));
    }
}
