//! Network tools: `fetch` (GET + HTML-to-text) and `web_search`
//! (SearXNG JSON API).

use serde_json::json;

use super::*;

// ---------------------------------------------------------------- fetch

/// Minimal web fetch: GET a URL, strip HTML down to readable text, cap the
/// size. Enough for docs pages, READMEs, and API references; anything
/// fancier (search, auth, JS rendering) belongs to an MCP server.
pub(super) struct FetchTool;

const FETCH_MAX_OUTPUT: usize = 20_000;
const FETCH_TIMEOUT_SECS: u64 = 20;

/// Strip HTML to readable text: drops tags, script/style bodies, comments;
/// decodes a handful of common entities; collapses blank runs.
pub(super) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 4);
    let lower = html.to_lowercase();
    let mut skip_until: Option<usize> = None;
    for (i, c) in html.char_indices() {
        if let Some(end) = skip_until {
            if i < end {
                continue;
            }
            skip_until = None;
        }
        if c == '<' {
            // script/style/comment bodies vanish entirely.
            for (open, close) in [
                ("<script", "</script>"),
                ("<style", "</style>"),
                ("<!--", "-->"),
            ] {
                if lower[i..].starts_with(open) {
                    if let Some(rel) = lower[i..].find(close) {
                        skip_until = Some(i + rel + close.len());
                    } else {
                        skip_until = Some(html.len());
                    }
                    break;
                }
            }
            if skip_until.is_some() {
                continue;
            }
            // Block-level closers become newlines so structure survives.
            for tag in [
                "</p>", "</div>", "</li>", "</h1>", "</h2>", "</h3>", "</h4>", "</tr>", "<br",
            ] {
                if lower[i..].starts_with(tag) {
                    out.push('\n');
                    break;
                }
            }
            // Skip to the tag's end.
            let mut end = html.len();
            for (j, cc) in html[i..].char_indices() {
                if cc == '>' {
                    end = i + j + 1;
                    break;
                }
            }
            skip_until = Some(end);
            continue;
        }
        out.push(c);
    }
    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    // Collapse whitespace runs while keeping paragraph breaks.
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() {
            lines.push(line);
        } else if !lines.last().map(|l| l.is_empty()).unwrap_or(true) {
            lines.push(String::new());
        }
    }
    lines.join(
        "
",
    )
}

#[async_trait]
impl Tool for FetchTool {
    fn name(&self) -> &str {
        "fetch"
    }
    fn description(&self) -> &str {
        "Fetch a URL (GET) and return its content as readable text: HTML is stripped to text, JSON and plain text pass through. For docs, READMEs, changelogs, API references. Output is capped; no auth, no JS rendering."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": {"type": "string", "description": "http(s) URL to fetch"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let url = req_str(args, "url")?;
        if !url.starts_with("http://") && !url.starts_with("https://") {
            bail!("only http(s) URLs are supported");
        }
        ctx.check_url_allowed("fetch", url)?;
        // Deny rules must hold across redirects too — a permitted URL 302ing
        // to a denied one is the classic bypass. Same timeouts as the shared
        // client, plus a per-hop permission check.
        let rules = ctx.rules_snapshot();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > 10 {
                    return attempt.error("too many redirects");
                }
                let hop = attempt.url().to_string();
                let candidates = crate::permissions::url_candidates(&hop);
                if let Some((crate::permissions::Decision::Deny, rule)) =
                    rules.decide("fetch", &candidates)
                {
                    return attempt.error(format!(
                        "redirect to {hop} blocked by permission rule '{rule}'"
                    ));
                }
                attempt.follow()
            }))
            .build()
            .unwrap_or_else(|_| rift_provider::http_client());
        let resp = tokio::time::timeout(
            Duration::from_secs(FETCH_TIMEOUT_SECS),
            client
                .get(url)
                .header("user-agent", concat!("rift/", env!("CARGO_PKG_VERSION")))
                .send(),
        )
        .await
        .map_err(|_| anyhow!("fetch timed out after {FETCH_TIMEOUT_SECS}s"))?
        .with_context(|| format!("fetching {url}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = tokio::time::timeout(Duration::from_secs(FETCH_TIMEOUT_SECS), resp.text())
            .await
            .map_err(|_| anyhow!("fetch timed out reading the body"))??;
        let text = if content_type.contains("html") {
            html_to_text(&body)
        } else {
            body
        };
        let mut out = format!(
            "[{status} {content_type}] {url}

"
        );
        out.push_str(&truncate_middle(text.trim(), FETCH_MAX_OUTPUT));
        Ok(out)
    }
}

// ---------------------------------------------------------------- web_search

/// Web search through a SearXNG instance (config `search_url`, /search).
/// SearXNG aggregates engines locally, which keeps queries off third-party
/// APIs — the local-first way to give models the internet.
pub(super) struct WebSearchTool;

const SEARCH_MAX_RESULTS: usize = 8;

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn description(&self) -> &str {
        "Search the web (via the configured SearXNG instance). Returns titles, URLs, and snippets; follow up with the fetch tool to read a result in full."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {"type": "string", "description": "Search query"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let query = req_str(args, "query")?;
        let Some(base) = ctx.search_url() else {
            bail!(
                "web search is not configured — the user can set it with /search <searxng-url> or search_url in the config. Proceed without web results or ask them to configure it."
            );
        };
        let client = rift_provider::http_client();
        let url = format!("{base}/search");
        let resp = tokio::time::timeout(
            Duration::from_secs(FETCH_TIMEOUT_SECS),
            client
                .get(&url)
                .query(&[("q", query), ("format", "json")])
                .header("user-agent", concat!("rift/", env!("CARGO_PKG_VERSION")))
                .send(),
        )
        .await
        .map_err(|_| anyhow!("search timed out after {FETCH_TIMEOUT_SECS}s"))?
        .with_context(|| format!("searching via {base}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "search endpoint {base} returned {status} — if this is 403, the SearXNG instance must allow format=json (settings.yml: search.formats)"
            );
        }
        let body: Value = resp
            .json()
            .await
            .with_context(|| format!("invalid JSON from {base}"))?;
        let results = body
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let down = unresponsive_engines(&body);
        if results.is_empty() {
            // Blocked upstream engines (CAPTCHA, rate limits) also come back
            // as zero results — tell the model the backend failed, or it
            // reads "no results" as "nothing exists".
            if !down.is_empty() {
                bail!(
                    "web search is degraded, not empty — every engine that answered failed: {}. \
                     These are upstream blocks on the SearXNG instance, usually temporary. Don't treat \
                     this as evidence the topic has no results; proceed without web results or tell the user.",
                    down.join(", ")
                );
            }
            return Ok(format!("no results for: {query}"));
        }
        let mut out = format!(
            "results for: {query}
"
        );
        if !down.is_empty() {
            out.push_str(&format!(
                "(may be incomplete — engines unavailable: {})
",
                down.join(", ")
            ));
        }
        for r in results.iter().take(SEARCH_MAX_RESULTS) {
            let title = r
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(untitled)");
            let url = r.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let content = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let snippet: String = content.chars().take(240).collect();
            out.push_str(&format!(
                "
- {title}
  {url}
  {snippet}
"
            ));
        }
        Ok(out)
    }
}

/// SearXNG's `unresponsive_engines`: `[[name, reason], …]` → `"name (reason)"`.
pub(super) fn unresponsive_engines(body: &Value) -> Vec<String> {
    let Some(list) = body.get("unresponsive_engines").and_then(|v| v.as_array()) else {
        return vec![];
    };
    list.iter()
        .filter_map(|e| {
            let pair = e.as_array()?;
            let name = pair.first()?.as_str()?;
            Some(
                match pair
                    .get(1)
                    .and_then(|r| r.as_str())
                    .filter(|r| !r.is_empty())
                {
                    Some(reason) => format!("{name} ({reason})"),
                    None => name.to_string(),
                },
            )
        })
        .collect()
}
