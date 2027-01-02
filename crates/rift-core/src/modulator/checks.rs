//! Which checks the files changed this turn call for, and which commands
//! count as having run them.
//!
//! Everything is detected from the project: a check is only asked for when
//! its manifest is there (and, for optional tools, when the project is set
//! up to use them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regex::Regex;

use super::command::{join, parse, Simple};
use super::workspace::relative;
use super::CheckSpec;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    Rust,
    TypeScript,
    Go,
    Pytest,
    Mypy,
    Elixir,
    Custom(CheckSpec),
}

/// One check the turn's changes need before it can finish.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Requirement {
    /// Rule name, as used in `disabled_rules`.
    pub id: String,
    pub kind: Kind,
    /// Directory the check belongs to (the crate, module or package).
    pub root: PathBuf,
    /// The changed files that need it.
    pub files: Vec<PathBuf>,
    /// What to tell the model to run.
    pub ask: String,
}

/// What one command says about one requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Pass,
    Fail,
    /// It ran, but nothing shows how it ended.
    Unknown,
}

const SKIP_DIRS: &[&str] = &[
    "target",
    "vendor",
    "node_modules",
    "dist",
    "build",
    "_build",
    "deps",
    ".venv",
    "venv",
    "site-packages",
    ".git",
    "third_party",
];

/// The checks that `changed` calls for. `top` bounds the search for
/// manifests (the repository root, or the working directory outside git).
pub(crate) fn requirements(
    changed: &[PathBuf],
    top: &Path,
    cwd: &Path,
    custom: &[CheckSpec],
    enabled: impl Fn(&str) -> bool,
) -> Vec<Requirement> {
    // (rule, root) → requirement, so each crate or module is asked once.
    let mut found: BTreeMap<(String, PathBuf), Requirement> = BTreeMap::new();
    let mut add = |id: &str, kind: Kind, root: PathBuf, file: &Path, ask: &dyn Fn() -> String| {
        if !enabled(id) {
            return;
        }
        found
            .entry((id.to_string(), root.clone()))
            .or_insert_with(|| Requirement {
                id: id.to_string(),
                kind,
                root,
                files: vec![],
                ask: ask(),
            })
            .files
            .push(file.to_path_buf());
    };
    for file in changed {
        let rel = relative(top, file);
        for spec in custom {
            if spec.matches_file(&rel) {
                add(
                    &spec.id,
                    Kind::Custom(spec.clone()),
                    cwd.to_path_buf(),
                    file,
                    &|| {
                        let list: Vec<String> =
                            spec.commands.iter().map(|c| format!("`{c}`")).collect();
                        list.join(" or ")
                    },
                );
            }
        }
        let mut dirs: Vec<&str> = rel.split('/').collect();
        let name = dirs.pop().unwrap_or_default();
        if dirs.iter().any(|d| SKIP_DIRS.contains(d)) {
            continue;
        }
        let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
        if ext == "rs" || name == "Cargo.toml" {
            if let Some(root) = cargo_root(file, top) {
                add("rust-check", Kind::Rust, root.dir.clone(), file, &|| {
                    let wide = if root.workspace { " --workspace" } else { "" };
                    format!(
                        "`cargo check{wide} --all-targets`{} and the tests that cover the change",
                        in_dir(&root.dir, cwd)
                    )
                });
            }
        }
        if matches!(ext, "ts" | "tsx" | "mts" | "cts" | "vue")
            || (name.starts_with("tsconfig") && ext == "json")
        {
            if let Some(root) = nearest(file, top, &["tsconfig.json"]) {
                if let Some(ask) = typecheck_command(&root, top) {
                    let ask = format!("{ask}{}", in_dir(&root, cwd));
                    add("typescript-check", Kind::TypeScript, root, file, &|| {
                        ask.clone()
                    });
                }
            }
        }
        if ext == "go" || name == "go.mod" {
            if let Some(root) = nearest(file, top, &["go.mod"]) {
                let at = in_dir(&root, cwd);
                add("go-check", Kind::Go, root, file, &|| {
                    format!("`go vet ./...`{at} and the tests of the packages you changed")
                });
            }
        }
        if matches!(ext, "py" | "pyi") {
            let root = nearest(
                file,
                top,
                &["pyproject.toml", "setup.cfg", "setup.py", "tox.ini"],
            )
            .unwrap_or_else(|| top.to_path_buf());
            let runner = if root.join("uv.lock").is_file() {
                "uv run "
            } else if root.join("poetry.lock").is_file() {
                "poetry run "
            } else {
                ""
            };
            let at = in_dir(&root, cwd);
            if uses_pytest(&root) {
                add("pytest-check", Kind::Pytest, root.clone(), file, &|| {
                    format!(
                        "the tests that cover the change, for example \
                         `{runner}pytest tests/test_module.py`{at}"
                    )
                });
            }
            if uses_mypy(&root) {
                add("mypy-check", Kind::Mypy, root, file, &|| {
                    format!("`{runner}mypy` as the project configures it{at}")
                });
            }
        }
        if matches!(ext, "ex" | "exs") {
            if let Some(root) = nearest(file, top, &["mix.exs"]) {
                let at = in_dir(&root, cwd);
                let mix = if cfg!(windows) { "mix.bat" } else { "mix" };
                add("elixir-check", Kind::Elixir, root, file, &|| {
                    format!("`{mix} compile --warnings-as-errors`{at} or the relevant `{mix} test`")
                });
            }
        }
    }
    found.into_values().collect()
}

/// " in crates/x", or nothing when the command runs where bash starts.
fn in_dir(root: &Path, cwd: &Path) -> String {
    if root == cwd {
        return String::new();
    }
    match root.strip_prefix(cwd) {
        Ok(_) => format!(" in {}", relative(cwd, root)),
        Err(_) => format!(" in {}", root.display()),
    }
}

/// Nearest directory at or above `file`'s, not above `top`, holding one of
/// `names`.
fn nearest(file: &Path, top: &Path, names: &[&str]) -> Option<PathBuf> {
    let mut dir = file.parent()?;
    loop {
        if names.iter().any(|n| dir.join(n).is_file()) {
            return Some(dir.to_path_buf());
        }
        if dir == top || !dir.starts_with(top) {
            return None;
        }
        dir = dir.parent()?;
    }
}

struct CargoRoot {
    dir: PathBuf,
    /// It is a workspace, so one package's check does not cover the rest.
    workspace: bool,
    /// The package the path belongs to.
    package: PathBuf,
    /// A workspace whose root is not itself a package: a bare `cargo check`
    /// there covers every default member.
    virtual_manifest: bool,
}

/// The workspace (or lone package) that compiles `file`.
fn cargo_root(file: &Path, top: &Path) -> Option<CargoRoot> {
    let package = nearest(file, top, &["Cargo.toml"])?;
    let mut dir = package.as_path();
    loop {
        if let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) {
            let has = |section: &str| text.lines().any(|l| l.trim() == section);
            let covers = dir == package || !excludes(&text, &relative(dir, &package));
            if has("[workspace]") && covers {
                return Some(CargoRoot {
                    dir: dir.to_path_buf(),
                    workspace: true,
                    virtual_manifest: !has("[package]"),
                    package: package.clone(),
                });
            }
        }
        if dir == top || !dir.starts_with(top) {
            break;
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => break,
        }
    }
    Some(CargoRoot {
        dir: package.clone(),
        workspace: false,
        virtual_manifest: false,
        package,
    })
}

/// Is `member` outside the workspace this manifest declares? Members may
/// also join through path dependencies, so only an explicit `exclude`, or a
/// `members` list that does not mention it, puts it outside.
fn excludes(manifest: &str, member: &str) -> bool {
    let list = |key: &str| -> Option<Vec<String>> {
        let re = Regex::new(&format!(r"(?ms)^\s*{key}\s*=\s*\[(.*?)\]")).ok()?;
        let body = re.captures(manifest)?.get(1)?.as_str().to_string();
        Some(
            body.lines()
                .map(|l| l.split('#').next().unwrap_or_default())
                .collect::<String>()
                .split(',')
                .map(|s| {
                    s.trim()
                        .trim_matches(['"', '\''])
                        .trim_matches('/')
                        .to_string()
                })
                .filter(|s| !s.is_empty())
                .collect(),
        )
    };
    let under = |pattern: &String| {
        glob_match(pattern, member) || member.starts_with(&format!("{pattern}/"))
    };
    if list("exclude").is_some_and(|e| e.iter().any(under)) {
        return true;
    }
    list("members").is_some_and(|m| !m.iter().any(|p| glob_match(p, member)))
}

/// `*` crosses `/`, as in the rest of rift's globs; `\` and `/` are equal.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    globset::GlobBuilder::new(&pattern.replace('\\', "/"))
        .literal_separator(false)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(text.replace('\\', "/")))
}

/// How this project type-checks, or `None` when no compiler is installed.
fn typecheck_command(root: &Path, top: &Path) -> Option<String> {
    for name in ["typecheck", "type-check", "check-types", "tsc"] {
        if package_script(root, name).is_some() {
            return Some(format!("`{} run {name}`", package_manager(root, top)));
        }
    }
    let mut dir = root;
    loop {
        let bin = dir.join("node_modules/.bin");
        for name in ["vue-tsc", "tsc"] {
            if bin.join(name).exists() || bin.join(format!("{name}.cmd")).exists() {
                return Some(format!("`npx {name} --noEmit`"));
            }
        }
        if dir == top || !dir.starts_with(top) {
            return None;
        }
        dir = dir.parent()?;
    }
}

fn package_manager(root: &Path, top: &Path) -> &'static str {
    for dir in [root, top] {
        for (lock, tool) in [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
        ] {
            if dir.join(lock).is_file() {
                return tool;
            }
        }
    }
    "npm"
}

fn package_script(dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("scripts")?.get(name)?.as_str().map(str::to_string)
}

fn mentions(root: &Path, files: &[&str], needles: &[&str]) -> bool {
    files.iter().any(|f| {
        std::fs::read_to_string(root.join(f))
            .is_ok_and(|t| needles.iter().any(|needle| t.contains(needle)))
    })
}

fn uses_pytest(root: &Path) -> bool {
    root.join("pytest.ini").is_file()
        || root.join("conftest.py").is_file()
        || root.join("tests/conftest.py").is_file()
        || mentions(
            root,
            &[
                "pyproject.toml",
                "setup.cfg",
                "tox.ini",
                "requirements.txt",
                "requirements-dev.txt",
                "dev-requirements.txt",
            ],
            &["pytest"],
        )
}

fn uses_mypy(root: &Path) -> bool {
    root.join("mypy.ini").is_file()
        || root.join(".mypy.ini").is_file()
        || mentions(root, &["pyproject.toml"], &["[tool.mypy"])
        || mentions(root, &["setup.cfg"], &["[mypy"])
}

/// The command itself, then for `npm run x`, `make x` and `just x` also the
/// commands behind them.
pub(crate) fn expand(cmd: &Simple) -> Vec<Simple> {
    let mut out = vec![];
    expand_into(cmd, 0, &mut out);
    out
}

fn expand_into(cmd: &Simple, depth: usize, out: &mut Vec<Simple>) {
    let body = (depth < 4).then(|| script_body(cmd)).flatten();
    out.push(cmd.clone());
    let Some(lines) = body else { return };
    for line in lines {
        for mut inner in parse(&line, &cmd.dir) {
            inner.implied &= cmd.implied;
            if inner.filters.is_empty() {
                inner.filters = cmd.filters.clone();
            }
            expand_into(&inner, depth + 1, out);
        }
    }
}

fn script_body(cmd: &Simple) -> Option<Vec<String>> {
    let mut args = cmd.args().iter().filter(|a| !a.starts_with('-'));
    match cmd.program() {
        "npm" | "pnpm" | "yarn" | "bun" => {
            let first = args.next()?;
            let name = match first.as_str() {
                "run" | "run-script" => args.next()?,
                _ => first,
            };
            // Scripts live in the nearest package, above the directory too.
            cmd.dir
                .ancestors()
                .take(8)
                .find(|d| d.join("package.json").is_file())
                .and_then(|d| package_script(d, name))
                .map(|s| vec![s])
        }
        "make" | "gmake" | "just" => {
            let names: &[&str] = if cmd.program() == "just" {
                &["justfile", "Justfile", ".justfile"]
            } else {
                &["Makefile", "makefile", "GNUmakefile"]
            };
            let text = names
                .iter()
                .find_map(|n| std::fs::read_to_string(cmd.dir.join(n)).ok())?;
            let target = args.next().cloned();
            let mut lines = vec![];
            recipe(&text, target.as_deref(), 0, &mut lines);
            (!lines.is_empty()).then_some(lines)
        }
        _ => None,
    }
}

/// The recipe lines of a make target (or the first one), prerequisites first.
fn recipe(text: &str, target: Option<&str>, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.starts_with([' ', '\t', '#', '.']) {
            continue;
        }
        let Some((head, deps)) = line.split_once(':') else {
            continue;
        };
        // `X := y` and `X ::= y` are assignments.
        if deps.starts_with('=') || deps.starts_with(":=") {
            continue;
        }
        let mut heads = head.split_whitespace();
        let hit = match target {
            Some(t) => heads.any(|h| h.trim_start_matches('@') == t),
            None => true,
        };
        if !hit {
            continue;
        }
        for dep in deps.split_whitespace().take_while(|d| !d.starts_with('#')) {
            recipe(text, Some(dep), depth + 1, out);
        }
        for body in lines.by_ref() {
            if !body.starts_with([' ', '\t']) {
                break;
            }
            // `-cmd` ignores failure, so it proves nothing.
            let body = body.trim().trim_start_matches('@');
            if !body.is_empty() && !body.starts_with(['-', '#']) {
                out.push(body.to_string());
            }
        }
        return;
    }
}

/// Could this command be one of the built-in checks? Decides whether a
/// snapshot of the changed files is worth taking after it.
pub(crate) fn is_runner(cmd: &Simple) -> bool {
    super::command::RUNNERS.contains(&cmd.program())
}

impl Requirement {
    /// Would this command, if it succeeded, satisfy the requirement?
    pub fn covered_by(&self, cmd: &Simple) -> bool {
        const INFO: &[&str] = &["--help", "-h", "--version", "-V", "help", "version"];
        if cmd.has(INFO) && !matches!(self.kind, Kind::Custom(_)) {
            return false;
        }
        let sub = cmd
            .args()
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(String::as_str)
            .unwrap_or_default();
        match &self.kind {
            Kind::Rust => cmd.program() == "cargo" && self.covered_by_cargo(cmd, sub),
            Kind::TypeScript => {
                matches!(cmd.program(), "tsc" | "vue-tsc" | "tsgo")
                    && !cmd.has(&["--init", "--showConfig", "--watch", "-w", "--listFilesOnly"])
                    // Naming files makes tsc ignore tsconfig.json.
                    && !cmd.args().iter().any(|a| {
                        [".ts", ".tsx", ".mts", ".cts"].iter().any(|e| a.ends_with(e))
                    })
                    && (cmd.dir.starts_with(&self.root) || self.root.starts_with(&cmd.dir))
            }
            Kind::Go => {
                let module = cmd
                    .dir
                    .ancestors()
                    .take(12)
                    .find(|d| d.join("go.mod").is_file());
                if cmd.program() != "go"
                    || !matches!(sub, "vet" | "build" | "test")
                    || module != Some(self.root.as_path())
                {
                    return false;
                }
                let targets: Vec<&str> = cmd
                    .args()
                    .iter()
                    .map(String::as_str)
                    .filter(|a| *a == "." || *a == "all" || a.starts_with("./"))
                    .collect();
                if cmd.dir == self.root && targets.iter().any(|t| matches!(*t, "./..." | "all")) {
                    return true;
                }
                // `go test` alone covers this directory's package, enough
                // when nothing else changed.
                targets.iter().all(|t| *t == ".")
                    && self.files.iter().all(|f| f.parent() == Some(&cmd.dir))
            }
            Kind::Pytest => {
                matches!(cmd.program(), "pytest" | "py.test" | "tox" | "nox")
                    && !cmd.has(&["--collect-only", "--co", "--fixtures", "--markers"])
                    && (cmd.dir.starts_with(&self.root) || self.root.starts_with(&cmd.dir))
            }
            Kind::Mypy => {
                let args: Vec<&String> = cmd
                    .args()
                    .iter()
                    .filter(|a| !a.starts_with('-') && *a != "run")
                    .collect();
                matches!(cmd.program(), "mypy" | "dmypy")
                    && (cmd.dir.starts_with(&self.root) || self.root.starts_with(&cmd.dir))
                    && (args.is_empty()
                        || args
                            .iter()
                            .any(|a| !a.ends_with(".py") && !a.ends_with(".pyi"))
                        || self
                            .files
                            .iter()
                            .all(|f| args.iter().any(|a| join(&cmd.dir, a) == *f)))
            }
            Kind::Elixir => {
                cmd.program() == "mix"
                    && matches!(sub, "compile" | "test")
                    && (cmd.dir.starts_with(&self.root) || self.root.starts_with(&cmd.dir))
            }
            Kind::Custom(spec) => spec
                .commands
                .iter()
                .any(|pattern| command_matches(pattern, &cmd.line())),
        }
    }

    fn covered_by_cargo(&self, cmd: &Simple, sub: &str) -> bool {
        if !matches!(
            sub,
            "check" | "c" | "clippy" | "build" | "b" | "test" | "t" | "nextest" | "llvm-cov"
        ) {
            return false;
        }
        // Which project does it compile? `--manifest-path` wins over `cd`.
        let args = cmd.args();
        let manifest = args.iter().enumerate().find_map(|(i, a)| {
            a.strip_prefix("--manifest-path=")
                .map(str::to_string)
                .or_else(|| (a == "--manifest-path").then(|| args.get(i + 1).cloned())?)
        });
        let start = match manifest {
            Some(m) => join(&cmd.dir, &m),
            None => cmd.dir.join("Cargo.toml"),
        };
        let top = start
            .ancestors()
            .find(|d| self.root.starts_with(d) || d.parent().is_none())
            .unwrap_or(&self.root)
            .to_path_buf();
        let Some(project) = cargo_root(&start, &top) else {
            return false;
        };
        if project.dir != self.root {
            return false;
        }
        if !project.workspace || cmd.has(&["--workspace", "--all"]) {
            return true;
        }
        let narrowed = args.iter().any(|a| {
            a == "-p" || a == "--package" || a.starts_with("--package=") || a == "--exclude"
        });
        // Inside a member (or a root that is also a package) cargo checks
        // just that package.
        !narrowed && project.package == project.dir && project.virtual_manifest
    }

    /// How did the command end, as far as this requirement is concerned?
    /// `exit` is the whole line's status; `output` everything it printed.
    pub fn judge(&self, cmd: &Simple, exit: Option<i32>, output: &str) -> Verdict {
        // Pytest: 5 = no tests were selected, which verifies nothing.
        if self.kind == Kind::Pytest && exit == Some(5) {
            return Verdict::Unknown;
        }
        if exit == Some(0) && cmd.implied {
            return Verdict::Pass;
        }
        match self.totals(cmd, output) {
            Verdict::Unknown if exit.is_some_and(|c| c != 0) => Verdict::Fail,
            v => v,
        }
    }

    /// Read the runner's own summary. Used when the exit code says nothing
    /// (`cargo test | tail`, `tsc; echo done`).
    fn totals(&self, cmd: &Simple, output: &str) -> Verdict {
        let found = |re: &str| Regex::new(re).is_ok_and(|r| r.is_match(output));
        // `head` cuts the summary off; `grep` can hide the failures.
        let cut = cmd.filters.iter().any(|f| f == "head");
        let hidden = cut
            || cmd
                .filters
                .iter()
                .any(|f| !matches!(f.as_str(), "tail" | "tee" | "cat" | "sort"));
        let silent = output.trim().is_empty() || output.trim() == "(no output)";
        let pick = |fail: bool, pass: bool| match (fail, pass) {
            (true, _) => Verdict::Fail,
            (_, true) => Verdict::Pass,
            _ => Verdict::Unknown,
        };
        match &self.kind {
            Kind::Rust => {
                let fail = found(r"(?m)^error(\[E\d+\])?:|test result: FAILED|could not compile");
                let tests = cmd
                    .args()
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .is_some_and(|sub| matches!(sub.as_str(), "test" | "t" | "nextest"));
                let fail = fail || (tests && found(r"\b[1-9]\d* failed\b"));
                let pass = if tests {
                    !cut && found(r"test result: ok|\b[1-9]\d* passed\b")
                } else {
                    found(r"(?m)^\s*Finished ")
                };
                pick(fail, pass)
            }
            Kind::TypeScript => pick(found(r"error TS\d+"), silent && !hidden),
            Kind::Go => pick(
                found(r"(?m)^(FAIL|--- FAIL|#\s|vet: )"),
                !hidden && (silent || found(r"(?m)^ok\s+\S")),
            ),
            Kind::Pytest => pick(
                found(r"\b[1-9]\d* (failed|errors?)\b"),
                found(r"\b[1-9]\d* passed\b"),
            ),
            Kind::Mypy => pick(
                found(r"Found \d+ errors?|: error:"),
                found(r"Success: no issues found"),
            ),
            Kind::Elixir => pick(
                found(r"\b[1-9]\d* failures?\b|\*\* \("),
                found(r"\b[1-9]\d* tests?, 0 failures"),
            ),
            Kind::Custom(_) => Verdict::Unknown,
        }
    }
}

/// `npm run docs` matches itself and itself with more arguments; a pattern
/// with `*` is a glob over the whole line.
fn command_matches(pattern: &str, line: &str) -> bool {
    let pattern = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    if pattern.contains('*') {
        return glob_match(&pattern, line);
    }
    // Compare after the same unwrapping the command itself went through.
    let bare = parse(&pattern, Path::new("")).first().map(Simple::line);
    [Some(pattern), bare]
        .into_iter()
        .flatten()
        .any(|p| !p.is_empty() && (line == p || line.starts_with(&format!("{p} "))))
}

#[cfg(test)]
mod tests {
    use super::super::workspace::tests::temp_dir;
    use super::*;

    fn put(dir: &Path, name: &str, text: &str) -> PathBuf {
        let mut p = dir.to_path_buf();
        p.extend(name.split('/'));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    fn need(dir: &Path, files: &[PathBuf]) -> Vec<Requirement> {
        requirements(files, dir, dir, &[], |_| true)
    }

    fn covers(req: &Requirement, command: &str, dir: &Path) -> bool {
        parse(command, dir)
            .iter()
            .flat_map(expand)
            .any(|c| req.covered_by(&c))
    }

    fn judge(req: &Requirement, command: &str, dir: &Path, exit: i32, out: &str) -> Verdict {
        let cmd = parse(command, dir)
            .iter()
            .flat_map(expand)
            .find(|c| req.covered_by(c))
            .unwrap();
        req.judge(&cmd, Some(exit), out)
    }

    #[test]
    fn rust_workspace_needs_a_workspace_wide_check() {
        let d = temp_dir("rust-ws");
        put(
            &d,
            "Cargo.toml",
            "[workspace]\nmembers = [\n  \"crates/*\", # all\n]\nexclude = [\"desktop\"]\n",
        );
        put(&d, "crates/a/Cargo.toml", "[package]\nname='a'\n");
        put(&d, "desktop/Cargo.toml", "[package]\nname='d'\n");
        let a = put(&d, "crates/a/src/lib.rs", "");
        let reqs = need(&d, std::slice::from_ref(&a));
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].root, d);
        assert!(reqs[0]
            .ask
            .contains("`cargo check --workspace --all-targets`"));
        for yes in [
            "cargo check",
            "cargo check --workspace --all-targets",
            "cargo clippy --all-targets -- -D warnings",
            "cargo test",
            "cd crates/a && cargo test --workspace",
            "cargo build --manifest-path Cargo.toml",
        ] {
            assert!(covers(&reqs[0], yes, &d), "{yes}");
        }
        for no in [
            "cargo test -p a",
            "cd crates/a && cargo test",
            "cargo fmt",
            "cargo run",
            "cargo --version",
            "cargo check --manifest-path desktop/Cargo.toml",
            "cd desktop && cargo check",
        ] {
            assert!(!covers(&reqs[0], no, &d), "{no}");
        }

        // The excluded crate is its own project.
        let e = put(&d, "desktop/src/main.rs", "");
        let reqs = need(&d, &[e, a]);
        assert_eq!(reqs.len(), 2);
        let desktop = reqs.iter().find(|r| r.root.ends_with("desktop")).unwrap();
        assert!(covers(desktop, "cd desktop && cargo check", &d));
        assert!(!covers(desktop, "cargo check --workspace", &d));
        assert!(desktop.ask.contains(" in desktop"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nothing_is_asked_without_a_manifest_or_for_vendored_code() {
        let d = temp_dir("none");
        let rs = put(&d, "scratch.rs", "");
        let py = put(&d, "tool.py", "");
        let md = put(&d, "README.md", "");
        assert!(need(&d, &[rs, py, md]).is_empty());
        put(&d, "go.mod", "module x\n");
        let vendored = put(&d, "vendor/y/y.go", "");
        assert!(need(&d, &[vendored]).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn typescript_resolves_package_scripts() {
        let d = temp_dir("ts");
        put(&d, "tsconfig.json", "{}");
        let f = put(&d, "src/a.ts", "");
        // No compiler installed: there is nothing to ask for.
        assert!(need(&d, std::slice::from_ref(&f)).is_empty());
        put(
            &d,
            "package.json",
            r#"{"scripts":{"typecheck":"tsc --noEmit","ci":"npm run lint && npm run typecheck","lint":"eslint .","loose":"tsc --noEmit || true"}}"#,
        );
        put(&d, "pnpm-lock.yaml", "");
        let reqs = need(&d, &[f]);
        assert_eq!(reqs[0].ask, "`pnpm run typecheck`");
        for yes in ["pnpm typecheck", "npm run ci", "npx tsc -p .", "yarn tsc"] {
            assert!(covers(&reqs[0], yes, &d), "{yes} should count");
        }
        assert!(!covers(&reqs[0], "npm run lint", &d));
        assert!(!covers(&reqs[0], "npx tsc src/a.ts", &d));
        assert_eq!(judge(&reqs[0], "npm run ci", &d, 0, ""), Verdict::Pass);
        assert_eq!(
            judge(&reqs[0], "npm run loose", &d, 0, "a.ts(1,1): error TS2322"),
            Verdict::Fail
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn make_targets_expand_with_prerequisites() {
        let d = temp_dir("make");
        put(&d, "go.mod", "module x\n");
        put(
            &d,
            "Makefile",
            "GO := go\nall: build\n\nci: lint vet ## all\n\t@echo ok\n\nlint:\n\tgolint\nvet:\n\tgo vet ./...\nloose:\n\t-go vet ./...\n",
        );
        let f = put(&d, "pkg/a.go", "");
        let reqs = need(&d, &[f]);
        assert!(covers(&reqs[0], "make ci", &d));
        assert!(!covers(&reqs[0], "make lint", &d));
        assert!(!covers(&reqs[0], "make loose", &d));
        assert!(covers(&reqs[0], "go test ./...", &d));
        assert!(!covers(&reqs[0], "go test ./other", &d));
        assert!(!covers(&reqs[0], "go test", &d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn python_checks_follow_the_project_setup() {
        let d = temp_dir("py");
        put(
            &d,
            "pyproject.toml",
            "[tool.pytest.ini_options]\n[tool.mypy]\n",
        );
        put(&d, "uv.lock", "");
        let f = put(&d, "pkg/a.py", "");
        let reqs = need(&d, &[f]);
        let ids: Vec<&str> = reqs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["mypy-check", "pytest-check"]);
        assert!(reqs[1].ask.contains("uv run pytest"));
        assert!(covers(&reqs[1], "uv run pytest tests/test_a.py -q", &d));
        assert!(!covers(&reqs[1], "pytest --collect-only", &d));
        assert!(covers(&reqs[0], "mypy pkg", &d));
        assert!(covers(&reqs[0], "mypy pkg/a.py", &d));
        assert!(!covers(&reqs[0], "mypy other.py", &d));
        assert_eq!(
            judge(&reqs[1], "pytest -k nothing", &d, 5, "no tests ran"),
            Verdict::Unknown
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn piped_runs_are_judged_by_their_totals() {
        let d = temp_dir("piped");
        put(&d, "Cargo.toml", "[package]\nname='a'\n");
        let f = put(&d, "src/lib.rs", "");
        let r = &need(&d, &[f])[0];
        let ok = "    Finished `dev` profile in 1s\n";
        let tests = "test result: ok. 3 passed; 0 failed";
        assert_eq!(judge(r, "cargo check | tail -5", &d, 0, ok), Verdict::Pass);
        assert_eq!(
            judge(r, "cargo test | tail -5", &d, 0, tests),
            Verdict::Pass
        );
        // A build that finished is not a test run that passed.
        assert_eq!(
            judge(r, "cargo test | head -5", &d, 0, ok),
            Verdict::Unknown
        );
        assert_eq!(
            judge(
                r,
                "cargo check | tail -5",
                &d,
                0,
                "error[E0308]: mismatched types"
            ),
            Verdict::Fail
        );
        assert_eq!(
            judge(r, "cargo check -q | tail", &d, 0, ""),
            Verdict::Unknown
        );
        assert_eq!(judge(r, "cargo check", &d, 101, ""), Verdict::Fail);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn custom_checks_match_files_and_commands() {
        let d = temp_dir("custom");
        let f = put(&d, "docs/a.md", "");
        let spec: CheckSpec = serde_json::from_str(
            r#"{"id":"docs","files":["docs/**/*.md"],"commands":["npm run docs:check","mkdocs build*"]}"#,
        )
        .unwrap();
        let reqs = requirements(std::slice::from_ref(&f), &d, &d, &[spec], |_| true);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].ask, "`npm run docs:check` or `mkdocs build*`");
        assert!(covers(&reqs[0], "npm run docs:check -- --all", &d));
        assert!(covers(&reqs[0], "mkdocs build --strict", &d));
        assert!(!covers(&reqs[0], "npm run docs", &d));
        let _ = std::fs::remove_dir_all(&d);
    }
}
