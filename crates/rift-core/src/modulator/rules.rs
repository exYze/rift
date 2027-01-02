//! Rules for single tool calls and for the finished change. Each one reacts
//! to something that actually went wrong; none of them speaks on a healthy
//! turn.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value};

use super::command::{join, parse};
use super::workspace::{relative, Workspace};

/// Longest excerpt attached to a failed edit.
const EXCERPT_MAX: usize = 2048;

/// A search over the whole disk or home directory. Returns where it pointed.
pub(crate) fn broad_search(tool: &str, args: &Map<String, Value>, cwd: &Path) -> Option<PathBuf> {
    let home = crate::paths::home_dir();
    let broad = |p: &Path| {
        let p = join(Path::new(""), &p.to_string_lossy());
        p != cwd && (p.parent().is_none() || home.as_ref().is_some_and(|h| h.starts_with(&p)))
    };
    let at = |target: &str, dir: &Path| {
        let expanded = match (target.strip_prefix('~'), &home) {
            (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
                h.join(rest.trim_start_matches(['/', '\\']))
            }
            _ => match (target, &home) {
                ("$HOME" | "%USERPROFILE%", Some(h)) => h.clone(),
                _ => join(dir, target),
            },
        };
        broad(&expanded).then_some(expanded)
    };
    match tool {
        "grep" | "glob" | "repo_map" => at(args.get("path")?.as_str()?, cwd),
        "bash" => parse(args.get("command")?.as_str()?, cwd)
            .iter()
            .find_map(|c| {
                let recursive = match c.program() {
                    // `find / -maxdepth 1` is a listing, not a traversal.
                    "find" => !c.has(&["-maxdepth"]),
                    "rg" => true,
                    "grep" => c.args().iter().any(|a| {
                        a == "--recursive"
                            || (a.starts_with('-')
                                && !a.starts_with("--")
                                && a.contains(['r', 'R']))
                    }),
                    "ls" => c
                        .args()
                        .iter()
                        .any(|a| a.starts_with('-') && a.contains('R')),
                    "dir" => c.args().iter().any(|a| a.eq_ignore_ascii_case("/s")),
                    _ => false,
                };
                if !recursive {
                    return None;
                }
                c.args()
                    .iter()
                    .filter(|a| !a.starts_with('-') && !a.eq_ignore_ascii_case("/s"))
                    .find_map(|a| at(a, &c.dir))
            }),
        _ => None,
    }
}

/// The lines of `text` the model was most likely trying to edit, numbered.
pub(crate) fn excerpt(text: &str, old: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let wanted = old.lines().count().max(1);
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    // The same line with other whitespace beats a merely similar one.
    let first = old.lines().map(squash).find(|l| !l.is_empty())?;
    let exact = lines.iter().position(|l| squash(l) == first);
    let at = match exact {
        Some(i) => i,
        None => crate::tools::closest_line(text, old)?.0 - 1,
    };
    let from = at.saturating_sub(3);
    let to = (at + wanted + 3).min(lines.len());
    let mut out = String::new();
    for (i, l) in lines[from..to].iter().enumerate() {
        let row = format!("{:>5}\t{l}\n", from + i + 1);
        if out.len() + row.len() > EXCERPT_MAX {
            break;
        }
        out.push_str(&row);
    }
    (!out.is_empty()).then_some(out)
}

/// A file the `write` tool just produced that stops before its end.
pub(crate) fn cut_off(path: &Path, text: &str) -> Option<String> {
    if path.extension().is_some_and(|e| e == "json") {
        // Only "ran out of input"; JSON with comments is not our business.
        return match serde_json::from_str::<serde::de::IgnoredAny>(text) {
            Err(e) if e.is_eof() && !text.trim().is_empty() => Some(e.to_string()),
            _ => None,
        };
    }
    crate::outline::looks_cut_off(path, text)
        .then(|| "a syntax error and brackets that are never closed".to_string())
}

/// Leftovers in the files this turn changed: conflict markers, focused
/// tests, editor and merge droppings.
pub(crate) async fn leftovers(ws: &Workspace, changed: &[PathBuf], top: &Path) -> Vec<String> {
    let (Ok(conflict), Ok(focused)) = (
        Regex::new(r"(?m)^<{7} .*$[\s\S]*^={7}\r?$[\s\S]*^>{7} "),
        Regex::new(
            r#"(?m)^[ \t]*(?:await[ \t]+)?(?:(?:describe|context|suite|it|test|specify)(?:\.\w+)*\.only(?:\.\w+)*[ \t]*[(`]|(?:fit|fdescribe|fcontext)\([ \t]*['"`])"#,
        ),
    ) else {
        return vec![];
    };
    let mut out = vec![];
    for path in changed {
        let rel = relative(top, path);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "orig" | "rej" | "bak") {
            if path.is_file() && ws.before(path).await.is_none() {
                out.push(format!("{rel}: leftover copy"));
            }
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(path).await else {
            continue;
        };
        let js = matches!(ext.as_str(), "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs");
        let found = [
            (conflict.is_match(&text), &conflict, "conflict markers"),
            (
                js && focused.is_match(&text),
                &focused,
                "a focused test, which skips the others",
            ),
        ];
        for (hit, re, what) in found {
            if !hit {
                continue;
            }
            // Fixtures may hold these on purpose: only report new ones.
            let had = ws
                .before(path)
                .await
                .is_some_and(|b| re.is_match(&String::from_utf8_lossy(&b)));
            if !had {
                out.push(format!("{rel}: {what}"));
            }
        }
    }
    out
}

/// Did the user ask for no checks? Then none are asked for.
pub(crate) fn declines_checks(prompt: &str) -> bool {
    Regex::new(
        r"(?i)\b(?:(?:do not|don'?t|don’t|never|no need to|without)\s+(?:run|running|execute|executing|compile|compiling|test|testing|verify|verifying)\b|(?:skip|without)\s+(?:the\s+|any\s+)?(?:tests?|checks?|builds?|verification)\b)",
    )
    .is_ok_and(|re| re.is_match(prompt))
}

#[cfg(test)]
mod tests {
    use super::super::workspace::tests::temp_dir;
    use super::*;

    fn args(v: serde_json::Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn whole_disk_and_home_searches_are_recognized() {
        let home = crate::paths::home_dir().unwrap();
        let cwd = home.join("work/project");
        let hit = |tool: &str, v: serde_json::Value| broad_search(tool, &args(v), &cwd).is_some();
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        assert!(hit("grep", serde_json::json!({"pattern":"x","path":root})));
        assert!(hit(
            "glob",
            serde_json::json!({"pattern":"**/x","path":home.to_str().unwrap()})
        ));
        for c in [
            "find ~ -name x",
            "rg foo ~",
            "grep -rn foo ~/",
            "cd .. && find ../.. -name x",
        ] {
            assert!(hit("bash", serde_json::json!({ "command": c })), "{c}");
        }
        for c in [
            "find . -name x",
            "find ~ -maxdepth 1",
            "grep foo ~/notes.txt",
            "rg foo src",
            "ls ~",
            "echo find /",
        ] {
            assert!(!hit("bash", serde_json::json!({ "command": c })), "{c}");
        }
        assert!(!hit("grep", serde_json::json!({"pattern":"x"})));
        // Started in the home directory: that is the project.
        assert!(broad_search(
            "grep",
            &args(serde_json::json!({"pattern":"x","path":"."})),
            &home
        )
        .is_none());
    }

    #[test]
    fn excerpt_shows_the_text_as_it_is_now() {
        let text = (1..=50)
            .map(|i| format!("    let value_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = excerpt(&text, "let value_20 = 20;\nlet value_21 = 0;").unwrap();
        assert!(out.contains("   20\t    let value_20 = 20;"), "{out}");
        assert!(out.contains("   21\t    let value_21 = 21;"), "{out}");
        assert!(out.lines().count() <= 8);
        assert!(excerpt(&text, "zzz qqq www").is_none());
    }

    #[test]
    fn only_unfinished_files_are_cut_off() {
        assert!(cut_off(Path::new("a.json"), "{\"a\": [1, 2").is_some());
        assert!(cut_off(Path::new("a.json"), "{\"a\": 1} // note").is_none());
        assert!(cut_off(Path::new("a.py"), "def f():\n    return foo(1,").is_some());
        assert!(cut_off(Path::new("a.py"), "def f():\n    return 1\n").is_none());
    }

    #[test]
    fn requests_not_to_test_are_respected() {
        for yes in [
            "fix it but don't run the tests",
            "Rename this. Do not compile.",
            "skip tests please",
            "edit the file without running anything",
        ] {
            assert!(declines_checks(yes), "{yes}");
        }
        for no in [
            "make the tests pass",
            "don't change the public API, then run the tests",
            "fix the failing build",
        ] {
            assert!(!declines_checks(no), "{no}");
        }
    }

    #[tokio::test]
    async fn leftovers_are_reported_only_when_new() {
        let dir = temp_dir("leftovers");
        let marker = "a\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> b\n";
        let fixture = dir.join("fixture.txt");
        std::fs::write(&fixture, marker).unwrap();
        let mut ws = Workspace::begin(&dir, true).await.unwrap();
        let (code, test, bak) = (
            dir.join("a.rs"),
            dir.join("a.test.ts"),
            dir.join("a.rs.bak"),
        );
        for p in [&fixture, &code, &test, &bak] {
            ws.touch(p);
        }
        std::fs::write(&fixture, format!("{marker}more\n")).unwrap();
        std::fs::write(&code, marker).unwrap();
        std::fs::write(
            &test,
            "describe('x', () => {\n  it.only('y', () => {});\n});\n",
        )
        .unwrap();
        std::fs::write(&bak, "old").unwrap();
        let found = leftovers(&ws, &[fixture, code, test, bak], &dir).await;
        assert_eq!(
            found,
            vec![
                "a.rs: conflict markers",
                "a.test.ts: a focused test, which skips the others",
                "a.rs.bak: leftover copy"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
