//! $EDITOR resolution and GUI-editor handoff for /editor.

/// `"editor"` from the user config; beats $EDITOR/$VISUAL. A global because
/// the resolver runs in the UI event loop, far from where the config lives;
/// set at startup and again on /config reload so edits take effect live.
pub(super) static CONFIG_EDITOR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn set_config_editor(editor: Option<String>) {
    if let Ok(mut e) = CONFIG_EDITOR.lock() {
        *e = editor.filter(|s| !s.trim().is_empty());
    }
}

/// The configured editor and where it came from — config `"editor"`,
/// `$EDITOR`, `$VISUAL`, else the platform default (a terminal editor — see
/// `default_editor`). May carry flags, e.g. "code -w". The source lets
/// `/config edit` say what it picked and how to change it.
pub(crate) fn resolve_editor_with_source() -> (String, &'static str) {
    if let Some(e) = CONFIG_EDITOR.lock().ok().and_then(|e| e.clone()) {
        return (e, "config \"editor\"");
    }
    for (var, source) in [("EDITOR", "$EDITOR"), ("VISUAL", "$VISUAL")] {
        if let Ok(e) = std::env::var(var) {
            if !e.trim().is_empty() {
                return (e, source);
            }
        }
    }
    (default_editor(), "default")
}

pub(super) fn resolve_editor() -> String {
    resolve_editor_with_source().0
}

/// The fallback when neither `$EDITOR` nor `$VISUAL` is set: an editor that
/// opens *in* the terminal, so `/config edit` stays in the console instead
/// of popping the file open in a notepad window. Unix always has vi. On
/// Windows nothing terminal-based is guaranteed, so probe PATH — `edit`
/// (Microsoft's terminal editor, in-box on Windows 11) first, then common
/// installs — and only fall back to notepad when none is found.
pub(super) fn default_editor() -> String {
    if cfg!(windows) {
        pick_terminal_editor(on_path).unwrap_or_else(|| "notepad".into())
    } else {
        "vi".into()
    }
}

/// First of the known terminal editors that `available` reports present,
/// in preference order.
pub(super) fn pick_terminal_editor(available: impl Fn(&str) -> bool) -> Option<String> {
    ["edit", "nano", "vim", "nvim", "vi", "hx", "micro"]
        .into_iter()
        .find(|name| available(name))
        .map(str::to_string)
}

/// Is `name` resolvable as a program on PATH? On Windows each `PATHEXT`
/// extension is tried, matching what CreateProcess would launch.
pub(super) fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    std::env::split_paths(&path).any(|dir| {
        if dir.as_os_str().is_empty() {
            return false;
        }
        if exts.is_empty() {
            dir.join(name).is_file()
        } else {
            exts.iter()
                .any(|ext| dir.join(format!("{name}{ext}")).is_file())
        }
    })
}

/// Does this editor open in its own window (so the TUI should stay up and
/// wait) rather than needing the terminal handed to it? Recognized GUI
/// editors get the dimmed "close the file" modal; everything else — vim,
/// nano, emacs -nw, or anything unknown — keeps the safe TTY handover, so a
/// terminal editor is never left fighting the TUI for the same console.
pub(super) fn editor_is_gui(editor: &str) -> bool {
    let stem = |s: &str| {
        std::path::Path::new(s)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(s)
            .to_ascii_lowercase()
    };
    // Two candidates cover both shapes an EDITOR takes: the whole string
    // (an unquoted spaced path like `C:\Program Files\…\notepad++.exe` →
    // "notepad++") and its first token (a program with trailing flags like
    // `code -w` → "code"). Either matching the GUI set is enough.
    let editor = editor.trim().trim_matches(['"', '\'']);
    let whole = stem(editor);
    let first = stem(editor.split_whitespace().next().unwrap_or(editor));
    let is_gui = |base: &str| {
        matches!(
            base,
            "notepad"
                | "notepad++"
                | "notepad2"
                | "wordpad"
                | "write"
                | "code"
                | "code-insiders"
                | "codium"
                | "vscodium"
                | "cursor"
                | "windsurf"
                | "zed"
                | "subl"
                | "sublime_text"
                | "atom"
                | "gedit"
                | "kate"
                | "gvim"
                | "mousepad"
                | "notepadqq"
                | "textedit"
        )
    };
    is_gui(&whole) || is_gui(&first)
}

/// Launch a GUI editor on `path` without blocking, returning its handle so
/// the event loop can watch for the window closing. Direct spawn first (std
/// handles spaced paths and .cmd/.bat on Windows); fall back to a shell only
/// when that fails, e.g. `EDITOR` embeds flags like "code -w".
pub(super) fn spawn_gui_editor(
    editor: &str,
    path: &std::path::Path,
) -> std::io::Result<std::process::Child> {
    std::process::Command::new(editor)
        .arg(path)
        .spawn()
        .or_else(|_| {
            #[cfg(windows)]
            {
                let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
                std::process::Command::new(shell)
                    .arg("/C")
                    .arg(format!("{editor} \"{}\"", path.display()))
                    .spawn()
            }
            #[cfg(not(windows))]
            {
                std::process::Command::new("sh")
                    .arg("-c")
                    .arg(format!("{editor} '{}'", path.display()))
                    .spawn()
            }
        })
}
