//! Reading a shell command line closely enough to answer one question: if
//! this exited 0, which of its parts are known to have succeeded?
//!
//! `cargo check && cargo test` proves both. `cargo check; echo done`,
//! `cargo test || true` and `cargo test | tail` prove nothing by their exit
//! code, so the gates read the runner's own totals for those instead.

use std::path::{Component, Path, PathBuf};

/// One program invocation inside a command line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Simple {
    /// Program (bare lowercase name, no directory or `.exe`) and arguments,
    /// with wrappers such as `env X=1`, `timeout 60` or `uv run` removed.
    pub argv: Vec<String>,
    /// Directory it runs in, after any `cd`.
    pub dir: PathBuf,
    /// The whole line exiting 0 means this part exited 0.
    pub implied: bool,
    /// Programs its output was piped through, in order.
    pub filters: Vec<String>,
}

impl Simple {
    pub fn program(&self) -> &str {
        self.argv.first().map(String::as_str).unwrap_or_default()
    }

    pub fn args(&self) -> &[String] {
        self.argv.get(1..).unwrap_or_default()
    }

    pub fn has(&self, flags: &[&str]) -> bool {
        self.args().iter().any(|a| flags.contains(&a.as_str()))
    }

    /// The command as one normalized line, for globs and messages.
    pub fn line(&self) -> String {
        self.argv.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Op(&'static str),
    /// A redirection; the next word is its target, not an argument.
    Redirect,
}

fn tokenize(command: &str) -> Vec<Token> {
    let mut out = vec![];
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.chars().peekable();
    let flush = |word: &mut String, in_word: &mut bool, out: &mut Vec<Token>| {
        if *in_word {
            out.push(Token::Word(std::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    if q == c {
                        break;
                    }
                    // Inside double quotes a backslash only escapes these.
                    if c == '"' && q == '\\' && matches!(chars.peek(), Some('"' | '\\')) {
                        word.extend(chars.next());
                    } else {
                        word.push(q);
                    }
                }
            }
            // cmd.exe uses backslashes for paths and `^` to escape.
            '\\' if !cfg!(windows) => match chars.next() {
                Some('\n') | None => {}
                Some(n) => {
                    in_word = true;
                    word.push(n);
                }
            },
            '^' if cfg!(windows) => match chars.next() {
                Some('\n') | None => {}
                Some(n) => {
                    in_word = true;
                    word.push(n);
                }
            },
            '>' | '<' => {
                // `2>` and `1>`: the digit belongs to the redirection.
                if word.len() == 1 && word.chars().all(|d| d.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                }
                flush(&mut word, &mut in_word, &mut out);
                while matches!(chars.peek(), Some('>' | '<')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    // `2>&1`: consume the descriptor, no file follows.
                    chars.next();
                    while matches!(chars.peek(), Some(d) if d.is_ascii_digit() || *d == '-') {
                        chars.next();
                    }
                } else {
                    out.push(Token::Redirect);
                }
            }
            '&' | '|' => {
                flush(&mut word, &mut in_word, &mut out);
                let double = chars.peek() == Some(&c);
                if double {
                    chars.next();
                } else if chars.peek() == Some(&'&') || chars.peek() == Some(&'>') {
                    // `|&` is a pipe; `&>` is a redirection handled next.
                    if c == '|' {
                        chars.next();
                    } else {
                        continue;
                    }
                }
                out.push(Token::Op(match (c, double) {
                    ('&', true) => "&&",
                    ('|', true) => "||",
                    ('|', false) => "|",
                    // cmd.exe: `a & b` runs both in order, like `;`.
                    _ if cfg!(windows) => ";",
                    _ => "&",
                }));
            }
            ';' if !cfg!(windows) => {
                flush(&mut word, &mut in_word, &mut out);
                out.push(Token::Op(";"));
            }
            '\n' => {
                flush(&mut word, &mut in_word, &mut out);
                out.push(Token::Op(";"));
            }
            '(' | ')' if !in_word => out.push(Token::Op(if c == '(' { "(" } else { ")" })),
            ')' => {
                flush(&mut word, &mut in_word, &mut out);
                out.push(Token::Op(")"));
            }
            '#' if !in_word && !cfg!(windows) => {
                while chars.peek().is_some_and(|n| *n != '\n') {
                    chars.next();
                }
            }
            c if c.is_whitespace() => flush(&mut word, &mut in_word, &mut out),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    flush(&mut word, &mut in_word, &mut out);
    out
}

/// Split a command line into its program invocations.
pub(crate) fn parse(command: &str, cwd: &Path) -> Vec<Simple> {
    parse_depth(command, cwd, 0)
}

fn parse_depth(command: &str, cwd: &Path, depth: usize) -> Vec<Simple> {
    // (words, operator before, operator after)
    let mut parts: Vec<(Vec<String>, &str, &str)> = vec![];
    let mut words: Vec<String> = vec![];
    let mut before = "";
    let mut skip_target = false;
    for token in tokenize(command) {
        match token {
            Token::Word(_) if skip_target => skip_target = false,
            Token::Word(w) => words.push(w),
            Token::Redirect => skip_target = true,
            Token::Op(op) => {
                skip_target = false;
                if !words.is_empty() {
                    parts.push((std::mem::take(&mut words), before, op));
                    before = op;
                } else if let Some(last) = parts.last_mut() {
                    // `(a; b) || c`: what follows the group follows its last
                    // command too.
                    if matches!(op, "||" | "|" | "&" | ";" | "&&") && last.2 == ")" {
                        last.2 = op;
                    }
                    before = op;
                }
            }
        }
    }
    if !words.is_empty() {
        parts.push((words, before, ""));
    }

    let mut errexit = false;
    let mut pipefail = false;
    let mut dir = cwd.to_path_buf();
    let mut out: Vec<Simple> = vec![];
    // Index into `out` of each part, for parts that produced a command.
    let mut placed: Vec<Option<usize>> = vec![];
    for (i, (words, before, _)) in parts.iter().enumerate() {
        let (argv, moved) = unwrap_command(words, &dir);
        let here = moved.unwrap_or_else(|| dir.clone());
        match argv.first().map(String::as_str) {
            Some("cd" | "pushd" | "chdir") => {
                if let Some(target) = argv[1..].iter().find(|a| !is_cd_flag(a)) {
                    dir = join(&dir, target);
                }
                placed.push(None);
                continue;
            }
            Some("set") => {
                let flags = argv[1..].join(" ");
                errexit |= argv[1..]
                    .iter()
                    .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('e'));
                pipefail |= flags.contains("pipefail");
                placed.push(None);
                continue;
            }
            None => {
                placed.push(None);
                continue;
            }
            _ => {}
        }
        // Does a zero exit of the whole line prove this part succeeded?
        let mut implied = *before != "||";
        for (_, _, after) in &parts[i..] {
            implied &= match *after {
                "" | "&&" | ")" | "(" => true,
                ";" => errexit,
                "|" => pipefail,
                _ => false,
            };
            if !implied {
                break;
            }
        }
        // A trailing separator with nothing behind it changes nothing.
        if i + 1 == parts.len() && matches!(parts[i].2, ";") && *before != "||" {
            implied = true;
        }
        if *before == "|" {
            // Part of a pipeline: remember it as a filter of the command
            // that started the pipe.
            let mut j = i;
            while j > 0 && parts[j].1 == "|" {
                j -= 1;
            }
            if let Some(head) = placed.get(j).copied().flatten() {
                out[head].filters.push(argv[0].clone());
            }
        }
        // `sh -c "…"`: look inside.
        if depth < 3
            && matches!(argv[0].as_str(), "sh" | "bash" | "zsh" | "dash" | "cmd")
            && argv.len() >= 3
        {
            let flag = argv[1].to_ascii_lowercase();
            if flag == "/c" || (flag.starts_with('-') && flag.ends_with('c')) {
                let inner = if argv[0] == "cmd" {
                    argv[2..].join(" ")
                } else {
                    argv[2].clone()
                };
                let nested = parse_depth(&inner, &here, depth + 1);
                placed.push(None);
                out.extend(nested.into_iter().map(|mut s| {
                    s.implied &= implied;
                    s
                }));
                continue;
            }
        }
        placed.push(Some(out.len()));
        out.push(Simple {
            argv,
            dir: here,
            implied,
            filters: vec![],
        });
    }
    out
}

fn is_cd_flag(arg: &str) -> bool {
    arg.eq_ignore_ascii_case("/d") || arg == "--" || arg == "-P" || arg == "-L"
}

/// Join and fold `.`/`..` without touching the disk.
pub(crate) fn join(dir: &Path, target: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in dir.join(target).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `./node_modules/.bin/tsc.cmd` → `tsc`.
fn program_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let lower = name.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    lower
}

/// Commands that run another command given somewhere in their arguments.
const CONTAINERS: &[&str] = &[
    "docker",
    "docker-compose",
    "podman",
    "nix",
    "nix-shell",
    "direnv",
    "devbox",
    "xvfb-run",
    "wsl",
    "doppler",
    "dotenv",
    "rtx",
    "mise",
    "asdf",
];

/// Programs the gates know how to judge.
pub(crate) const RUNNERS: &[&str] = &[
    "cargo", "go", "pytest", "py.test", "mypy", "dmypy", "tsc", "vue-tsc", "tsgo", "mix", "tox",
    "nox",
];

/// Drop wrappers in front of the program that does the work. Also returns
/// the directory when a wrapper changes it (`npm --prefix x`, `uv --directory`).
fn unwrap_command(words: &[String], dir: &Path) -> (Vec<String>, Option<PathBuf>) {
    let mut w: Vec<String> = words.to_vec();
    let mut moved: Option<PathBuf> = None;
    for _ in 0..8 {
        // `FOO=bar cmd`
        while w.first().is_some_and(|a| is_assignment(a)) {
            w.remove(0);
        }
        let Some(first) = w.first() else { break };
        let name = program_name(first);
        w[0] = name.clone();
        let base = moved.clone().unwrap_or_else(|| dir.to_path_buf());
        let next = w.get(1).map(String::as_str).unwrap_or_default();
        let drop = match name.as_str() {
            "env" | "command" | "exec" | "nohup" | "time" | "call" | "nice" | "stdbuf" => {
                1 + count_flags(&w[1..])
            }
            "timeout" | "gtimeout" => {
                // timeout [-k 5] [--signal=KILL] 60 cmd
                let mut n = 1;
                while w.get(n).is_some_and(|a| a.starts_with('-')) {
                    let takes_value = matches!(w[n].as_str(), "-k" | "-s");
                    n += if takes_value { 2 } else { 1 };
                }
                n + 1
            }
            "npx" | "bunx" | "pnpx" => 1 + count_flags(&w[1..]),
            "pnpm" | "yarn" | "npm" | "bun" if matches!(next, "exec" | "dlx" | "x") => {
                2 + count_flags(&w[2..])
            }
            "pnpm" | "yarn" | "bun" if RUNNERS.contains(&next) => 1,
            "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "rye" | "pixi" => {
                // uv [--directory d] run [--flags] cmd
                let mut n = 1;
                while n < w.len() && w[n] != "run" {
                    if matches!(w[n].as_str(), "--directory" | "--project" | "-C") {
                        if let Some(d) = w.get(n + 1) {
                            moved = Some(join(&base, d));
                        }
                    }
                    n += 1;
                }
                if n >= w.len() {
                    break;
                }
                n += 1;
                while w.get(n).is_some_and(|a| a.starts_with('-')) {
                    let takes_value = matches!(
                        w[n].as_str(),
                        "--with" | "--extra" | "--group" | "--python" | "-p" | "-e" | "--env-file"
                    );
                    n += if takes_value { 2 } else { 1 };
                }
                n
            }
            "rustup" if next == "run" => 3,
            p if p == "py" || p == "python" || is_versioned_python(p) => {
                match w.iter().position(|a| a == "-m") {
                    // Flags only between `python` and `-m`, or it's a script.
                    Some(m) if w[1..m].iter().all(|a| a.starts_with('-')) => m + 1,
                    _ => break,
                }
            }
            c if CONTAINERS.contains(&c) => {
                match w[1..]
                    .iter()
                    .position(|a| RUNNERS.contains(&program_name(a).as_str()))
                {
                    Some(at) => at + 1,
                    None => break,
                }
            }
            _ => break,
        };
        if drop >= w.len() {
            break;
        }
        w.drain(..drop);
    }
    // `cargo +nightly check`
    if w.first().is_some_and(|p| p == "cargo") && w.get(1).is_some_and(|a| a.starts_with('+')) {
        w.remove(1);
    }
    // `npm --prefix web run build`, `yarn --cwd web tsc`, `go -C x vet`
    let takes_dir: &[&str] = match w.first().map(String::as_str) {
        Some("npm") => &["--prefix", "-C"],
        Some("pnpm") => &["-C", "--dir"],
        Some("yarn" | "bun") => &["--cwd"],
        Some("go" | "make") => &["-C"],
        Some("cargo") => &["-C"],
        _ => &[],
    };
    if let Some(at) = w.iter().position(|a| takes_dir.contains(&a.as_str())) {
        if at + 1 < w.len() {
            let base = moved.clone().unwrap_or_else(|| dir.to_path_buf());
            moved = Some(join(&base, &w[at + 1]));
            w.drain(at..at + 2);
        }
    }
    (w, moved)
}

fn is_versioned_python(name: &str) -> bool {
    name.strip_prefix("python")
        .is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn count_flags(words: &[String]) -> usize {
    words.iter().take_while(|a| a.starts_with('-')).count()
}

/// Commands that look at things without checking or changing them. Running
/// only these after an edit is not a verification.
pub(crate) fn is_passive(cmd: &Simple) -> bool {
    const PASSIVE: &[&str] = &[
        "ls", "dir", "cat", "type", "head", "tail", "echo", "printf", "pwd", "find", "grep", "rg",
        "findstr", "wc", "tree", "stat", "file", "which", "where", "sleep", "true", "clear",
        "mkdir", "touch", "rm", "del", "cp", "copy", "mv", "move", "sort", "sed", "awk", "tee",
        "less", "more", "kill", "export", "printenv",
    ];
    PASSIVE.contains(&cmd.program()) || cmd.program() == "git"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(command: &str) -> Vec<(String, bool)> {
        parse(command, Path::new("/p"))
            .into_iter()
            .map(|s| (s.line(), s.implied))
            .collect()
    }

    #[test]
    fn and_chains_prove_every_part() {
        assert_eq!(
            one("cargo check --workspace && cargo test -p a"),
            vec![
                ("cargo check --workspace".into(), true),
                ("cargo test -p a".into(), true)
            ]
        );
    }

    #[test]
    fn fallbacks_and_pipes_prove_nothing() {
        assert_eq!(
            one("cargo test || true"),
            vec![("cargo test".into(), false), ("true".into(), false)]
        );
        let piped = parse("cargo test 2>&1 | tail -20", Path::new("/p"));
        assert_eq!(piped[0].line(), "cargo test");
        assert!(!piped[0].implied);
        assert_eq!(piped[0].filters, vec!["tail"]);
        // The line's status is the last command's.
        assert!(piped[1].implied);
    }

    #[cfg(not(windows))]
    #[test]
    fn sequences_follow_shell_rules() {
        assert_eq!(
            one("cargo test; echo done"),
            vec![("cargo test".into(), false), ("echo done".into(), true)]
        );
        assert_eq!(
            one("set -euo pipefail; cargo test | tail -3; echo ok")[0],
            ("cargo test".into(), true)
        );
        assert_eq!(one("cargo test &")[0], ("cargo test".into(), false));
        assert_eq!(one("cargo test;")[0], ("cargo test".into(), true));
        assert_eq!(one("(cargo test) || true")[0], ("cargo test".into(), false));
    }

    #[test]
    fn wrappers_and_paths_are_removed() {
        for (input, want) in [
            ("RUST_LOG=debug cargo test", "cargo test"),
            ("env -i CI=1 cargo +nightly test", "cargo test"),
            ("timeout -k 5 120 cargo test", "cargo test"),
            ("npx --no-install tsc --noEmit", "tsc --noEmit"),
            ("pnpm exec tsc -b", "tsc -b"),
            ("uv run --extra dev pytest -q", "pytest -q"),
            ("poetry run python -m pytest tests", "pytest tests"),
            ("python3.12 -m mypy .", "mypy ."),
            ("./node_modules/.bin/tsc --noEmit", "tsc --noEmit"),
            ("docker compose exec app pytest -q", "pytest -q"),
            ("bash -lc 'cargo check'", "cargo check"),
            ("cargo test > out.txt 2>&1", "cargo test"),
        ] {
            assert_eq!(one(input), vec![(want.to_string(), true)], "{input}");
        }
        // Installing a runner is not running it.
        assert_eq!(one("pip install pytest")[0].0, "pip install pytest");
        // A script is not a module run.
        assert_eq!(one("python run.py -m x")[0].0, "python run.py -m x");
    }

    #[test]
    fn cd_and_directory_flags_move_the_command() {
        let p = parse("cd web && npm run build", Path::new("/p"));
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].dir, Path::new("/p/web"));
        let p = parse("cd web/../api && go vet ./...", Path::new("/p"));
        assert_eq!(p[0].dir, Path::new("/p/api"));
        let p = parse("npm --prefix web run build", Path::new("/p"));
        assert_eq!(
            (p[0].line(), p[0].dir.clone()),
            ("npm run build".into(), "/p/web".into())
        );
    }

    #[test]
    fn quoting_hides_operators() {
        assert_eq!(
            one(r#"echo "a && cargo test" && cargo check"#),
            vec![
                ("echo a && cargo test".into(), true),
                ("cargo check".into(), true)
            ]
        );
    }
}
