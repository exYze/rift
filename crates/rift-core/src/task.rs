//! `.rift/task.md`: a human- and model-readable brief of the current task,
//! rewritten after every saved turn. Session JSON under `.rift/sessions/` is
//! the machine archive (full transcripts); this file is the durable one-screen
//! answer to "what am I actually working on". Compaction points the model here
//! so exact requirements survive even after the transcript is summarized.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rift_provider::{Message, Role};

use crate::compact;
use crate::tools::PlanItem;

/// Most recent user turns listed in the brief.
const RECENT_TURNS: usize = 5;
/// Cap per listed turn (chars) — the brief is a digest, not a transcript.
const TURN_MAX_CHARS: usize = 500;
/// Cap for the objective (chars); a task brief is not a paste buffer.
const OBJECTIVE_MAX_CHARS: usize = 20_000;

pub fn task_path(project_root: &Path) -> PathBuf {
    project_root.join(".rift/task.md")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max).collect();
    clipped.push_str(" …[truncated]");
    clipped
}

/// The last few things the user actually typed (hidden notes and compaction
/// summaries excluded), oldest first.
fn recent_turns(messages: &[Message]) -> Vec<String> {
    let mut turns: Vec<String> = messages
        .iter()
        .filter(|m| m.role == Role::User && !compact::is_context_note(m))
        .map(|m| {
            let text = m.content.trim();
            if text.is_empty() && !m.images.is_empty() {
                "(image-only message)".to_string()
            } else {
                text.to_string()
            }
        })
        .filter(|t| !t.is_empty())
        .collect();
    if turns.len() > RECENT_TURNS {
        turns = turns.split_off(turns.len() - RECENT_TURNS);
    }
    turns
}

/// Rewrite `.rift/task.md` under `project_root` from the live conversation.
/// Best-effort by contract: callers ignore errors so a read-only checkout
/// never breaks an autosave. With no objective at all (fresh or `/clear`ed
/// session) the file is removed instead — a stale brief would be worse than
/// none.
pub fn write_task_file(project_root: &Path, messages: &[Message], plan: &[PlanItem]) -> Result<()> {
    let path = task_path(project_root);
    let Some(objective) = compact::original_task(messages) else {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot remove {}", path.display())),
        };
    };

    let mut out = String::from(
        "# Task brief\n\
         \n\
         Rewritten after every turn by rift; full transcripts live in `.rift/sessions/`.\n\
         \n\
         ## Objective (verbatim)\n",
    );
    out.push_str(&truncate(objective.trim(), OBJECTIVE_MAX_CHARS));
    out.push('\n');
    if !plan.is_empty() {
        out.push_str("\n## Plan\n");
        for (i, item) in plan.iter().enumerate() {
            out.push_str(&format!(
                "- {} {}. {}\n",
                if item.done { "[x]" } else { "[ ]" },
                i + 1,
                item.text
            ));
        }
    }
    let recent = recent_turns(messages);
    if !recent.is_empty() {
        out.push_str("\n## Recent user turns\n");
        for turn in recent {
            out.push_str(&format!("- {}\n", truncate(&turn, TURN_MAX_CHARS)));
        }
    }

    // Atomic like the session files: a killed process must not leave a
    // half-written brief behind for the model to read as truth.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, out).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Vec<PlanItem> {
        vec![
            PlanItem {
                text: "rewrite the parser".into(),
                done: true,
            },
            PlanItem {
                text: "add tests".into(),
                done: false,
            },
        ]
    }

    fn dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("rift-task-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn writes_objective_plan_and_recent_turns() {
        let root = dir("write");
        let messages = vec![
            Message::system("sys"),
            Message::user("Add a dark theme to the settings screen"),
            Message::user("[system] session resumed — note"),
            Message::user("also make the toggle persist"),
            Message::user("and fix the flicker"),
        ];
        write_task_file(&root, &messages, &plan()).unwrap();
        let text = std::fs::read_to_string(task_path(&root)).unwrap();
        assert!(text.starts_with("# Task brief\n"));
        assert!(text.contains("## Objective (verbatim)\nAdd a dark theme to the settings screen"));
        assert!(text.contains("## Plan\n- [x] 1. rewrite the parser\n- [ ] 2. add tests"));
        assert!(text.contains("## Recent user turns"));
        // Chronological order, hidden notes excluded.
        assert!(!text.contains("session resumed"));
        assert!(text.contains("- also make the toggle persist"));
        assert!(text.contains("- and fix the flicker"));
        let first = text.find("Add a dark theme").unwrap();
        let last = text.find("and fix the flicker").unwrap();
        assert!(first < last);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn caps_recent_turns_and_long_text() {
        let root = dir("caps");
        let mut messages = vec![Message::system("sys"), Message::user("the original goal")];
        for i in 0..8 {
            messages.push(Message::user(format!("turn {i}")));
        }
        messages.push(Message::user("z".repeat(TURN_MAX_CHARS + 100)));
        write_task_file(&root, &messages, &[]).unwrap();
        let text = std::fs::read_to_string(task_path(&root)).unwrap();
        // Only the newest RECENT_TURNS survive; the older ones are gone.
        assert!(!text.contains("- turn 0"));
        assert!(!text.contains("- turn 2"));
        assert!(text.contains("- turn 7"));
        assert!(text.contains("…[truncated]"));
        // No plan → no plan section.
        assert!(!text.contains("## Plan"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_objective_removes_the_stale_brief() {
        let root = dir("clear");
        write_task_file(&root, &[Message::user("do the thing")], &plan()).unwrap();
        assert!(task_path(&root).exists());

        // /clear leaves only the system prompt — the brief must go too.
        write_task_file(&root, &[Message::system("sys")], &[]).unwrap();
        assert!(!task_path(&root).exists());
        // Removing a file that never existed is fine.
        write_task_file(&root, &[Message::system("sys")], &[]).unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_only_turns_are_labelled() {
        let root = dir("images");
        let mut with_image = Message::user("");
        with_image.images = vec!["data:image/png;base64,x".into()];
        write_task_file(
            &root,
            &[
                Message::system("s"),
                Message::user("look at this"),
                with_image,
            ],
            &[],
        )
        .unwrap();
        let text = std::fs::read_to_string(task_path(&root)).unwrap();
        assert!(text.contains("- (image-only message)"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
