//! Built-in sandbox for the shell commands rift runs on the model's behalf.
//!
//! `"permissions": {"sandbox": "workspace"}` confines those commands at the
//! OS level: a confined command reads the filesystem as before, but it can
//! WRITE only inside the project root (the session's working directory),
//! the system temp directories, and a handful of device nodes.
//!
//! - **Linux**: Landlock. The ruleset is built in the rift process; the
//!   forked child applies it to itself just before `exec`, so rift is never
//!   restricted and every descendant of the command is.
//! - **macOS**: Seatbelt, through `/usr/bin/sandbox-exec -p <profile>`.
//! - **Everything else** (Windows included): unsupported.
//!
//! The rule that shapes this module is **fail closed**: when the sandbox is
//! switched on and cannot be enforced, the command is refused. It never
//! runs unconfined, because a sandbox that silently does nothing is worse
//! than no sandbox. [`plan`] is the single place that decision is made;
//! enforcement and the `/permissions` display both go through it, so what
//! rift says and what rift does cannot drift apart.
//!
//! What this is not: a container. Reads are unrestricted, the network is
//! unrestricted unless `sandbox_network` is `false` (macOS only), and a
//! confined command can still talk to other processes of the same user
//! (a Docker daemon, a systemd user manager, an ssh server on localhost)
//! that are not confined. On Linux it can also still change the mode,
//! owner, timestamps and extended attributes of files outside the project:
//! Landlock has no access right for those (checked against a real kernel —
//! `chmod`, `chown` and `touch -d` on an outside file all succeed).
//! See the README section "Built-in sandbox".

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// The Seatbelt launcher on macOS.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The oldest Landlock ABI rift accepts. ABI 3 (Linux 6.2) is the first
/// that can deny `truncate(2)`; on ABI 1 and 2 a confined command could
/// still empty any file the user owns, which breaks the one promise this
/// module makes. So older kernels are refused rather than half-enforced.
pub const LANDLOCK_MIN_ABI: i64 = 3;

/// `permissions.sandbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// No sandbox: commands run with the user's full access.
    #[default]
    Off,
    /// Writes confined to the project root, temp directories and devices.
    Workspace,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::Off => "off",
            SandboxMode::Workspace => "workspace",
        }
    }
}

/// The resolved sandbox settings of a session (config, after the
/// tighten-only project merge).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    /// `"sandbox_network": false` — deny all network access too.
    pub block_network: bool,
    /// Extra writable directories from the USER config
    /// (`sandbox_writable`), already `~`-expanded and absolute.
    pub extra_writable: Vec<PathBuf>,
    /// The project `.rift.json` turned the sandbox on (the user config
    /// alone would have left it off). Only used to word messages.
    pub by_project: bool,
}

impl SandboxPolicy {
    /// The policy `"sandbox": "workspace"` alone resolves to.
    pub fn workspace() -> Self {
        Self {
            mode: SandboxMode::Workspace,
            ..Self::default()
        }
    }

    pub fn enabled(&self) -> bool {
        self.mode != SandboxMode::Off
    }
}

/// What the OS sandbox on this machine can enforce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    /// For display: "Landlock (kernel ABI 7)", "Seatbelt (sandbox-exec)".
    pub name: String,
    /// Whether `sandbox_network: false` can be enforced completely.
    pub blocks_network: bool,
    /// Whether changing the mode, owner, timestamps or extended attributes
    /// of a file outside the writable directories is denied too. Landlock
    /// has no access right for those, so on Linux it is not — which the
    /// status display has to say.
    pub guards_metadata: bool,
}

/// How a shell command is going to run. Produced by [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Sandbox off, no wrapper: run directly, as rift always has.
    Direct,
    /// `bash_wrapper` is set. The wrapper and the built-in sandbox are
    /// alternatives: the wrapper wins and the sandbox is not applied.
    Wrapper,
    /// Confine with this backend.
    Confine(Backend),
    /// The sandbox is on and cannot be enforced: refuse to run. The text
    /// says why and what the user can do about it.
    Refuse(String),
}

/// Decide how shell commands run. Pure: `probed` is the result of
/// [`probe`], passed in so every branch is testable on every OS.
pub fn plan(policy: &SandboxPolicy, wrapper_set: bool, probed: &Result<Backend, String>) -> Plan {
    if wrapper_set {
        return Plan::Wrapper;
    }
    if !policy.enabled() {
        return Plan::Direct;
    }
    let backend = match probed {
        Ok(b) => b,
        Err(why) => return Plan::Refuse(why.clone()),
    };
    if policy.block_network && !backend.blocks_network {
        return Plan::Refuse(format!(
            "\"sandbox_network\": false cannot be enforced by {}: Landlock can deny TCP but not \
             UDP or raw sockets, so the network would only look blocked. Remove sandbox_network, \
             or use permissions.bash_wrapper with a tool that drops the network \
             (bwrap --unshare-net, firejail --net=none, docker run --network none)",
            backend.name
        ));
    }
    Plan::Confine(backend.clone())
}

/// The tool error for a refused command. Written for the model as much as
/// for the user: it must not read as something to retry or route around.
pub fn refusal(policy: &SandboxPolicy, why: &str) -> String {
    format!(
        "command NOT run: permissions.sandbox is \"{}\"{} but the sandbox cannot be enforced here \
         — {why}. rift refuses to run it unsandboxed. This is a configuration problem only the \
         user can fix; do not retry and do not try another way to run the command.",
        policy.mode.as_str(),
        if policy.by_project {
            " (turned on by this project's .rift.json)"
        } else {
            ""
        },
    )
}

/// Probe the OS sandbox. `Err` carries the reason it is unavailable plus
/// the way out, ready to show to the user.
#[cfg(target_os = "linux")]
pub fn probe() -> Result<Backend, String> {
    const FIX: &str = "Use permissions.bash_wrapper (Docker, firejail, bwrap) or set \
                       permissions.sandbox to \"off\"";
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    // creates nothing; it returns the ABI version the kernel implements.
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    // SAFETY: a read-only query; with a null attr and size 0 the kernel
    // touches no memory of ours.
    let abi: libc::c_long = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0 as libc::size_t,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ENOSYS) => {
                format!("this kernel has no Landlock (it needs Linux 6.2 or newer). {FIX}")
            }
            Some(libc::EOPNOTSUPP) => format!(
                "Landlock is built into this kernel but disabled at boot (add landlock to the \
                 lsm= kernel parameter). {FIX}"
            ),
            _ => format!(
                "the Landlock system calls are blocked here ({err}), usually by a container's \
                 seccomp profile. {FIX}"
            ),
        });
    }
    // c_long is i32 on 32-bit targets, i64 on the rest.
    let abi = abi as i64;
    if abi < LANDLOCK_MIN_ABI {
        return Err(format!(
            "this kernel implements Landlock ABI {abi} and rift needs ABI {LANDLOCK_MIN_ABI} \
             (Linux 6.2 or newer): older Landlock cannot stop a command from truncating files \
             outside the project. {FIX}"
        ));
    }
    Ok(Backend {
        name: format!("Landlock (kernel ABI {abi})"),
        blocks_network: false,
        guards_metadata: false,
    })
}

/// Probe the OS sandbox. `Err` carries the reason it is unavailable plus
/// the way out, ready to show to the user.
#[cfg(target_os = "macos")]
pub fn probe() -> Result<Backend, String> {
    // One real launch of /usr/bin/true under the profile rift generates
    // (every construct it can emit, network rule included), cached. A
    // missing binary, "rift is itself inside a sandbox that forbids
    // nesting", and a macOS release that rejects part of the profile all
    // show up here — as an honest "unavailable" — instead of as a cryptic
    // failure on every command.
    static PROBED: std::sync::OnceLock<Result<Backend, String>> = std::sync::OnceLock::new();
    const FIX: &str = "Use permissions.bash_wrapper (Docker) or set permissions.sandbox to \"off\"";
    PROBED
        .get_or_init(|| {
            if !Path::new(SANDBOX_EXEC).is_file() {
                return Err(format!("{SANDBOX_EXEC} is missing. {FIX}"));
            }
            let profile = match seatbelt_profile(&[PathBuf::from("/private/tmp")], true) {
                Ok(p) => p,
                Err(e) => return Err(format!("could not build a Seatbelt profile ({e:#}). {FIX}")),
            };
            let run = std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", profile.as_str(), "/usr/bin/true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .output();
            match run {
                Ok(out) if out.status.success() => Ok(Backend {
                    name: "Seatbelt (sandbox-exec)".into(),
                    blocks_network: true,
                    guards_metadata: true,
                }),
                Ok(out) => Err(format!(
                    "{SANDBOX_EXEC} cannot apply rift's profile here ({}); rift may itself be \
                     running inside a sandbox, which cannot be nested. {FIX}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
                Err(e) => Err(format!("{SANDBOX_EXEC} cannot be run ({e}). {FIX}")),
            }
        })
        .clone()
}

/// Probe the OS sandbox. `Err` carries the reason it is unavailable plus
/// the way out, ready to show to the user.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn probe() -> Result<Backend, String> {
    if cfg!(windows) {
        Err(
            "the built-in sandbox is not supported on Windows. Route commands through WSL or \
             Docker with permissions.bash_wrapper in your user config (for example \
             \"wsl -e sh -c '{cmd}'\"), or set permissions.sandbox to \"off\""
                .into(),
        )
    } else {
        Err(format!(
            "the built-in sandbox is not supported on {}. Use permissions.bash_wrapper or set \
             permissions.sandbox to \"off\"",
            std::env::consts::OS
        ))
    }
}

/// The directories a confined command may write under: the project root
/// first, then the temp directories that exist on this machine, then the
/// user's `sandbox_writable` entries that exist. Shared by enforcement and
/// display.
///
/// On macOS each directory is listed as written AND as resolved. Seatbelt
/// matches the path the kernel resolved (`/tmp` is really `/private/tmp`),
/// so the resolved form is the one that counts; the written form is kept
/// because allowing a path that turns out never to match costs nothing,
/// while missing the one that does breaks every write.
pub fn writable_dirs(policy: &SandboxPolicy, root: &Path) -> Vec<PathBuf> {
    fn push(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
        let resolved = if cfg!(target_os = "macos") {
            std::fs::canonicalize(&dir).ok()
        } else {
            None
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
        if let Some(resolved) = resolved {
            if !dirs.contains(&resolved) {
                dirs.push(resolved);
            }
        }
    }
    let mut dirs = vec![];
    push(&mut dirs, root.to_path_buf());
    let mut candidates = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    if let Some(tmp) = std::env::var_os("TMPDIR") {
        candidates.push(PathBuf::from(tmp));
    }
    candidates.extend(policy.extra_writable.iter().cloned());
    for dir in candidates {
        if dir.is_absolute() && dir.is_dir() {
            push(&mut dirs, dir);
        }
    }
    dirs
}

/// Device nodes a confined command may write to on Linux.
#[cfg(target_os = "linux")]
const LINUX_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
    // Pseudo-terminal slaves, and POSIX shared memory (shm_open, named
    // semaphores): a world-writable tmpfs, a temp directory in all but name.
    "/dev/pts",
    "/dev/shm",
];

/// Device nodes a confined command may write to on macOS.
const SEATBELT_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/dtracehelper",
];

/// A path as a Seatbelt (SBPL) string literal. The project path is
/// attacker-influenced — a cloned repo can sit in a directory with any
/// name — so this is the one place a path could break out of its filter
/// and rewrite the profile. `"` and `\` are escaped; anything that is not
/// plain absolute UTF-8 without control characters is refused outright
/// rather than guessed at.
fn sbpl_string(path: &Path) -> Result<String> {
    let s = path
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    if !s.starts_with('/') {
        bail!("{s} is not an absolute path");
    }
    if s.chars().any(|c| c.is_control()) {
        bail!("the path {s:?} contains a control character");
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

/// The Seatbelt profile for a confined command. Pure, so it is unit-tested
/// on every OS even though only macOS runs it.
///
/// Everything is allowed except what is denied below; a filtered rule
/// beats an unfiltered one and a later rule beats an earlier one, and the
/// profile is laid out so both readings agree. All file writes are denied,
/// then re-allowed under `writable_dirs` and on the device nodes.
/// Hard links and clones are not part of `file-write*`, so they are denied
/// and re-allowed the same way: otherwise a hard link made inside the
/// project to a file outside it would be a writable alias of that file.
/// With `block_network` every socket operation is denied as well:
/// internet, LAN, loopback and unix-domain alike.
pub fn seatbelt_profile(writable_dirs: &[PathBuf], block_network: bool) -> Result<String> {
    let mut profile =
        String::from("(version 1)\n(allow default)\n(deny file-write* file-link file-clone)\n");
    // An allow rule with no filter matches every path, so this rule is
    // only written when there is at least one directory to put in it.
    if !writable_dirs.is_empty() {
        profile.push_str("(allow file-write* file-link file-clone");
        for dir in writable_dirs {
            profile.push_str(&format!("\n    (subpath {})", sbpl_string(dir)?));
        }
        profile.push_str(")\n");
    }
    profile.push_str("(allow file-write*");
    for dev in SEATBELT_DEVICES {
        profile.push_str(&format!("\n    (literal \"{dev}\")"));
    }
    // /dev/fd/N is how `> /dev/stderr` reaches an inherited pipe; ttysNNN
    // are pseudo-terminal slaves.
    profile.push_str("\n    (subpath \"/dev/fd\")\n    (regex #\"^/dev/ttys[0-9]+$\"))\n");
    if block_network {
        profile.push_str("(deny network*)\n");
    }
    Ok(profile)
}

/// `sh -c <command>`, confined. Only called after [`plan`] said
/// [`Plan::Confine`]; any error here means the command must not run.
#[cfg(target_os = "linux")]
pub fn confined_shell(
    policy: &SandboxPolicy,
    root: &Path,
    command: &str,
) -> Result<tokio::process::Command> {
    use std::os::fd::AsRawFd;

    let ruleset = landlock_ruleset(policy, root)?;
    let ruleset_fd = ruleset.as_raw_fd();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    // SAFETY: the closure runs in the forked child, between fork and exec,
    // in a process that was multi-threaded a moment ago — so it must stay
    // async-signal-safe. It makes two raw system calls and nothing else: no
    // allocation, no locks, no Rust runtime. Everything that allocates (the
    // ruleset and its rules) was done above, in the parent. A failure
    // returns the raw OS error, which std reports through its own pipe and
    // turns into a failed `spawn` — the command never executes unconfined.
    unsafe {
        cmd.pre_exec(move || {
            // Owned by the closure so the descriptor stays open for as long
            // as the Command (and so any spawn from it) exists. It is
            // close-on-exec: the command itself never sees it.
            let _keep_open = &ruleset;
            // Landlock refuses an unprivileged caller that could still gain
            // privileges through a setuid binary.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

/// Build the Landlock ruleset for a confined command, in the parent.
///
/// It handles the write-side access rights of ABI 3 and nothing else, as a
/// hard requirement: the kernel either enforces all of them or the ruleset
/// is not created. Read and execute rights are not handled, so they stay
/// unrestricted everywhere. Landlock has no right at all for chmod, chown,
/// utime or setxattr, so those stay unrestricted too (see the module doc). Rights that newer ABIs add are deliberately
/// left alone — TCP (ABI 4) because a TCP-only block is not a network
/// block, device ioctls (ABI 5), signal and abstract-socket scoping
/// (ABI 6) and pathname-socket connects (ABI 9) because each one changes
/// what ordinary commands can do and none has been tested here.
#[cfg(target_os = "linux")]
fn landlock_ruleset(policy: &SandboxPolicy, root: &Path) -> Result<std::os::fd::OwnedFd> {
    use landlock::{
        AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, ABI,
    };

    let write = AccessFs::from_write(ABI::V3);
    // A rule on a file (a device node) may only carry the rights that
    // apply to files: open-for-write and truncate.
    let file_write = write & AccessFs::from_file(ABI::V3);

    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(write)
        .context("this kernel's Landlock cannot enforce the sandbox's write rules")?
        .create()
        .context("creating the Landlock ruleset")?;

    let dirs = writable_dirs(policy, root);
    for (i, dir) in dirs.iter().enumerate() {
        let fd = match PathFd::new(dir) {
            Ok(fd) => fd,
            // The project root is not optional: without it the command
            // could write nowhere useful, and saying why beats a mystery.
            Err(e) if i == 0 => {
                return Err(e).with_context(|| {
                    format!("opening the project root {} for the sandbox", dir.display())
                })
            }
            // A temp directory that vanished since it was listed.
            Err(_) => continue,
        };
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, write))
            .with_context(|| format!("allowing writes under {}", dir.display()))?;
    }
    for dev in LINUX_DEVICES {
        let Ok(meta) = std::fs::metadata(dev) else {
            continue;
        };
        let Ok(fd) = PathFd::new(dev) else {
            continue;
        };
        let access = if meta.is_dir() { write } else { file_write };
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .with_context(|| format!("allowing writes to {dev}"))?;
    }

    let fd: Option<std::os::fd::OwnedFd> = ruleset.into();
    fd.context("the kernel did not create a Landlock ruleset")
}

/// `sh -c <command>`, confined. Only called after [`plan`] said
/// [`Plan::Confine`]; any error here means the command must not run.
#[cfg(target_os = "macos")]
pub fn confined_shell(
    policy: &SandboxPolicy,
    root: &Path,
    command: &str,
) -> Result<tokio::process::Command> {
    let profile = seatbelt_profile(&writable_dirs(policy, root), policy.block_network)?;
    // sandbox-exec applies the profile to itself and then execs the shell
    // in place: same pid, so the process-group kill still reaches it.
    let mut cmd = tokio::process::Command::new(SANDBOX_EXEC);
    cmd.arg("-p")
        .arg(profile)
        .arg("/bin/sh")
        .arg("-c")
        .arg(command);
    Ok(cmd)
}

/// `sh -c <command>`, confined. Unreachable where no backend exists
/// ([`probe`] fails first); it refuses rather than assume.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn confined_shell(
    _policy: &SandboxPolicy,
    _root: &Path,
    _command: &str,
) -> Result<tokio::process::Command> {
    bail!("the built-in sandbox has no backend on this OS")
}

/// A project root so broad that confining writes to it protects little.
fn broad_root(root: &Path) -> Option<&'static str> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if root.parent().is_none() {
        return Some("the filesystem root");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    (home == root).then_some("your home directory")
}

/// The sandbox state, worded for the user (`/permissions`, startup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// One line that is true on its own.
    pub headline: String,
    /// What is enforced, or why nothing is. Empty when the sandbox is off.
    pub details: Vec<String>,
    /// The configuration asks for something that is not happening:
    /// commands are being refused, or the sandbox is set but not applied.
    pub problem: bool,
}

impl Status {
    /// Headline and details, one per line.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.headline.clone()];
        lines.extend(self.details.iter().cloned());
        lines
    }
}

/// Describe the sandbox state on this machine.
pub fn status(policy: &SandboxPolicy, wrapper: Option<&str>, root: &Path) -> Status {
    status_for(policy, wrapper, root, &probe())
}

/// [`status`] with the probe result passed in (testable on every OS).
pub fn status_for(
    policy: &SandboxPolicy,
    wrapper: Option<&str>,
    root: &Path,
    probed: &Result<Backend, String>,
) -> Status {
    let mode = policy.mode.as_str();
    let origin = if policy.by_project {
        " (turned on by this project's .rift.json)"
    } else {
        ""
    };
    match plan(policy, wrapper.is_some(), probed) {
        Plan::Direct => Status {
            headline: "sandbox: off — shell commands run with your full user access (set \
                       permissions.sandbox to \"workspace\" to confine their writes to the \
                       project, or permissions.bash_wrapper to route them through \
                       WSL/Docker/firejail)"
                .into(),
            details: vec![],
            problem: false,
        },
        Plan::Wrapper => {
            let headline = format!(
                "sandbox wrapper (permissions.bash_wrapper): {}",
                wrapper.unwrap_or_default()
            );
            if policy.enabled() {
                Status {
                    headline,
                    details: vec![format!(
                        "! permissions.sandbox is \"{mode}\"{origin} but the built-in sandbox is \
                         NOT applied: bash_wrapper is set and the two are alternatives, so the \
                         wrapper wins. bash routes through the wrapper; post_edit hooks and \
                         plugin tools run directly, unconfined. Remove bash_wrapper to use the \
                         built-in sandbox."
                    )],
                    problem: true,
                }
            } else {
                Status {
                    headline,
                    details: vec!["built-in sandbox (permissions.sandbox): off".into()],
                    problem: false,
                }
            }
        }
        Plan::Refuse(why) => Status {
            headline: format!("sandbox: {mode}{origin} — UNAVAILABLE, commands are REFUSED"),
            details: vec![
                format!("  why: {why}"),
                "  bash, post_edit hooks and plugin tools do not run at all until this is fixed: \
                 rift never falls back to running them unsandboxed"
                    .into(),
            ],
            problem: true,
        },
        Plan::Confine(backend) => {
            let dirs = writable_dirs(policy, root);
            let mut writable: Vec<String> = dirs
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    if i == 0 {
                        format!("{} (project)", d.display())
                    } else {
                        d.display().to_string()
                    }
                })
                .collect();
            writable.push("device nodes (/dev/null, /dev/tty, …)".into());
            let mut details = vec![
                "  confined: bash (foreground and background), post_edit hooks and plugin tools \
                 — in this session, its sub-agents and /swarm candidates"
                    .into(),
                format!("  writable: {}", writable.join(" · ")),
                format!(
                    "  network: {}",
                    if policy.block_network {
                        "blocked (all sockets, loopback included)"
                    } else {
                        "not restricted"
                    }
                ),
                "  not restricted: reading files — Read(...) deny rules bind rift's own tools, \
                 not what a shell command reads"
                    .into(),
                "  not covered: the write/edit tools (permission rules and approval govern \
                 those), MCP servers, LSP servers"
                    .into(),
            ];
            if !backend.guards_metadata {
                details.insert(
                    4,
                    "  not restricted: chmod, chown, timestamps and extended attributes of \
                     files outside the project — Landlock has no control for them (their \
                     contents, creation, deletion and renaming are confined)"
                        .into(),
                );
            }
            let missing: Vec<String> = policy
                .extra_writable
                .iter()
                .filter(|p| !p.is_dir())
                .map(|p| p.display().to_string())
                .collect();
            if !missing.is_empty() {
                details.push(format!(
                    "  ! sandbox_writable entries skipped (not an existing directory): {}",
                    missing.join(", ")
                ));
            }
            if let Some(what) = broad_root(root) {
                details.push(format!(
                    "  ! the project root is {what}, so the sandbox protects very little here — \
                     start rift inside a project directory"
                ));
            }
            Status {
                headline: format!("sandbox: {mode}{origin} — ENFORCED by {}", backend.name),
                details,
                problem: false,
            }
        }
    }
}

/// Appended to the output of a confined command that failed on what looks
/// like a denied write. Local models read "Permission denied" as a file
/// mode problem and burn turns on chmod; this says what actually happened.
pub fn denial_hint(output: &str, root: &Path) -> Option<String> {
    let lower = output.to_lowercase();
    let denied = ["permission denied", "operation not permitted"]
        .iter()
        .any(|needle| lower.contains(needle));
    denied.then(|| {
        format!(
            "[sandbox: this command ran with file writes confined to {} and the temp \
             directories. A \"permission denied\" on a path outside them is the sandbox, not a \
             file-mode problem: chmod and sudo will not help. Write inside the project, or tell \
             the user what has to be written elsewhere.]",
            root.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(blocks_network: bool) -> Result<Backend, String> {
        Ok(Backend {
            name: "TestBackend".into(),
            blocks_network,
            guards_metadata: true,
        })
    }

    #[test]
    fn mode_parses_and_defaults_to_off() {
        assert_eq!(SandboxMode::default(), SandboxMode::Off);
        let m: SandboxMode = serde_json::from_str("\"workspace\"").unwrap();
        assert_eq!(m, SandboxMode::Workspace);
        let m: SandboxMode = serde_json::from_str("\"off\"").unwrap();
        assert_eq!(m, SandboxMode::Off);
        // A typo must be a parse error, never a silent "off".
        assert!(serde_json::from_str::<SandboxMode>("\"workspce\"").is_err());
        assert!(serde_json::from_str::<SandboxMode>("true").is_err());
    }

    #[test]
    fn plan_runs_directly_only_when_the_sandbox_is_off() {
        let off = SandboxPolicy::default();
        assert_eq!(plan(&off, false, &backend(false)), Plan::Direct);
        // Off stays off on a machine with no sandbox at all.
        assert_eq!(plan(&off, false, &Err("no sandbox".into())), Plan::Direct);
    }

    #[test]
    fn plan_fails_closed_when_the_sandbox_cannot_be_enforced() {
        let on = SandboxPolicy::workspace();
        let unavailable = Err("old kernel".to_string());
        // The heart of the feature: on + unenforceable = refuse, with the
        // reason carried through. Never Direct.
        assert_eq!(
            plan(&on, false, &unavailable),
            Plan::Refuse("old kernel".into())
        );
        assert!(matches!(
            plan(&on, false, &backend(false)),
            Plan::Confine(_)
        ));
    }

    #[test]
    fn plan_refuses_a_network_block_the_backend_cannot_do() {
        let no_net = SandboxPolicy {
            block_network: true,
            ..SandboxPolicy::workspace()
        };
        match plan(&no_net, false, &backend(false)) {
            Plan::Refuse(why) => assert!(why.contains("sandbox_network"), "{why}"),
            other => panic!("a half-enforced network block must refuse, got {other:?}"),
        }
        assert!(matches!(
            plan(&no_net, false, &backend(true)),
            Plan::Confine(_)
        ));
        // The switch means nothing while the sandbox itself is off.
        let off = SandboxPolicy {
            block_network: true,
            ..SandboxPolicy::default()
        };
        assert_eq!(plan(&off, false, &backend(false)), Plan::Direct);
    }

    #[test]
    fn plan_lets_the_wrapper_win() {
        let on = SandboxPolicy::workspace();
        // Alternatives, not layers: with a wrapper set the built-in sandbox
        // is out of the picture, even where it could not have been enforced.
        assert_eq!(plan(&on, true, &backend(false)), Plan::Wrapper);
        assert_eq!(plan(&on, true, &Err("no sandbox".into())), Plan::Wrapper);
        assert_eq!(
            plan(&SandboxPolicy::default(), true, &backend(false)),
            Plan::Wrapper
        );
    }

    #[test]
    fn refusal_tells_the_model_not_to_work_around_it() {
        let msg = refusal(&SandboxPolicy::workspace(), "old kernel");
        assert!(
            msg.contains("NOT run") && msg.contains("old kernel"),
            "{msg}"
        );
        assert!(msg.contains("do not retry"), "{msg}");
        assert!(!msg.contains(".rift.json"), "{msg}");
        let by_project = SandboxPolicy {
            by_project: true,
            ..SandboxPolicy::workspace()
        };
        assert!(refusal(&by_project, "x").contains("this project's .rift.json"));
    }

    #[test]
    fn seatbelt_profile_has_the_expected_shape() {
        let dirs = [
            PathBuf::from("/Users/me/proj"),
            PathBuf::from("/private/tmp"),
        ];
        let profile = seatbelt_profile(&dirs, false).unwrap();
        // Order is the semantics: allow everything, deny all writes, then
        // re-allow the few places. A later rule wins.
        let allow_default = profile.find("(allow default)").unwrap();
        let deny_writes = profile
            .find("(deny file-write* file-link file-clone)")
            .unwrap();
        let allow_writes = profile.find("(allow file-write*").unwrap();
        assert!(allow_default < deny_writes && deny_writes < allow_writes);
        // Hard links and clones are re-allowed only where writes are.
        assert!(profile.contains("(allow file-write* file-link file-clone\n    (subpath"));
        assert!(profile.starts_with("(version 1)\n"));
        assert!(profile.contains("(subpath \"/Users/me/proj\")"));
        assert!(profile.contains("(subpath \"/private/tmp\")"));
        assert!(profile.contains("(literal \"/dev/null\")"));
        assert!(profile.contains("(literal \"/dev/tty\")"));
        // Network untouched unless asked.
        assert!(!profile.contains("network"));
        // Every paren closes: a profile that does not parse runs nothing.
        assert_eq!(
            profile.matches('(').count(),
            profile.matches(')').count(),
            "{profile}"
        );
    }

    #[test]
    fn seatbelt_profile_never_emits_an_unfiltered_allow() {
        // `(allow file-write*)` with no filter would allow every write. With
        // no directories at all the directory rule must simply be absent.
        let profile = seatbelt_profile(&[], false).unwrap();
        assert!(!profile.contains("(allow file-write* file-link file-clone"));
        for line in profile.lines() {
            let rule = line.trim();
            assert!(
                !(rule.starts_with("(allow file-write") && rule.ends_with(')')),
                "unfiltered allow rule: {rule}"
            );
        }
        // The device rule still carries its filters.
        assert!(profile.contains("(allow file-write*\n    (literal \"/dev/null\")"));
    }

    #[test]
    fn seatbelt_profile_blocks_the_network_only_on_request() {
        let dirs = [PathBuf::from("/p")];
        let profile = seatbelt_profile(&dirs, true).unwrap();
        assert!(profile.trim_end().ends_with("(deny network*)"), "{profile}");
        // After the write rules, so it cannot be shadowed by them.
        assert!(
            profile.find("(deny network*)").unwrap() > profile.find("(allow file-write*").unwrap()
        );
    }

    #[test]
    fn seatbelt_profile_escapes_hostile_paths() {
        // A directory name chosen to close the string and the filter and
        // then allow every write: `x") (subpath "/`.
        let hostile = PathBuf::from("/Users/me/x\") (subpath \"/");
        let profile = seatbelt_profile(&[hostile], false).unwrap();
        assert!(
            profile.contains(r#"(subpath "/Users/me/x\") (subpath \"/")"#),
            "{profile}"
        );
        // The escaped quotes stay inside ONE string: no bare `(subpath "/")`
        // filter appears, which is what the attack was after.
        assert!(!profile.contains("(subpath \"/\")"), "{profile}");

        // A backslash must not be able to eat the closing quote.
        let profile = seatbelt_profile(&[PathBuf::from("/Users/me/back\\")], false).unwrap();
        assert!(
            profile.contains(r#"(subpath "/Users/me/back\\")"#),
            "{profile}"
        );

        // Spaces and non-ASCII need no escaping and must survive intact.
        let profile =
            seatbelt_profile(&[PathBuf::from("/Users/me/My Projects/café")], false).unwrap();
        assert!(profile.contains("(subpath \"/Users/me/My Projects/café\")"));
    }

    #[test]
    fn seatbelt_profile_refuses_what_it_cannot_quote_safely() {
        // Control characters (a newline could start a new rule) and
        // relative paths are refused, which fails the command closed.
        for bad in [
            "/Users/me/a\nb",
            "/Users/me/a\u{0}b",
            "/Users/me/a\tb",
            "relative/dir",
            "",
        ] {
            assert!(
                seatbelt_profile(&[PathBuf::from(bad)], false).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn status_reports_each_state_truthfully() {
        let root = Path::new("/work/proj");
        let on = SandboxPolicy::workspace();

        let off = status_for(&SandboxPolicy::default(), None, root, &backend(false));
        assert!(off.headline.starts_with("sandbox: off"), "{}", off.headline);
        assert!(!off.problem && off.details.is_empty());

        let enforced = status_for(&on, None, root, &backend(false));
        assert!(
            enforced.headline.contains("ENFORCED by TestBackend"),
            "{}",
            enforced.headline
        );
        assert!(!enforced.problem);
        let text = enforced.lines().join("\n");
        assert!(text.contains("(project)"), "{text}");
        assert!(text.contains("network: not restricted"), "{text}");
        assert!(text.contains("write/edit tools"), "{text}");

        let refused = status_for(&on, None, root, &Err("old kernel".into()));
        assert!(refused.problem);
        assert!(
            refused.headline.contains("UNAVAILABLE"),
            "{}",
            refused.headline
        );
        assert!(refused.lines().join("\n").contains("old kernel"));

        // Wrapper + sandbox: the wrapper is shown, and so is the fact that
        // the sandbox the user asked for is not in effect.
        let both = status_for(&on, Some("wsl -e sh -c '{cmd}'"), root, &backend(false));
        assert!(both.problem);
        assert!(both.headline.contains("wsl -e sh -c"), "{}", both.headline);
        assert!(both.lines().join("\n").contains("NOT applied"));

        let wrapper_only = status_for(
            &SandboxPolicy::default(),
            Some("firejail sh -c '{cmd}'"),
            root,
            &backend(false),
        );
        assert!(!wrapper_only.problem);
        assert!(wrapper_only.headline.contains("firejail"));
    }

    #[test]
    fn status_admits_what_the_backend_cannot_guard() {
        // Landlock cannot stop chmod/chown/utime on files outside the
        // project. /permissions has to say so wherever that is true, and
        // must not say it where it is not.
        let root = Path::new("/work/proj");
        let on = SandboxPolicy::workspace();
        let leaky = Ok(Backend {
            name: "Landlock (kernel ABI 7)".into(),
            blocks_network: false,
            guards_metadata: false,
        });
        let text = status_for(&on, None, root, &leaky).lines().join("\n");
        assert!(text.contains("chmod, chown, timestamps"), "{text}");

        let text = status_for(&on, None, root, &backend(true))
            .lines()
            .join("\n");
        assert!(!text.contains("chown"), "{text}");
    }

    #[test]
    fn status_names_a_project_that_turned_the_sandbox_on() {
        let by_project = SandboxPolicy {
            by_project: true,
            ..SandboxPolicy::workspace()
        };
        let s = status_for(&by_project, None, Path::new("/w"), &Err("nope".into()));
        assert!(
            s.headline.contains("this project's .rift.json"),
            "{}",
            s.headline
        );
    }

    #[test]
    fn denial_hint_only_fires_on_a_denied_write() {
        let root = Path::new("/work/proj");
        let hint = denial_hint("sh: 1: cannot create /etc/x: Permission denied", root).unwrap();
        assert!(
            hint.contains("/work/proj") && hint.contains("chmod"),
            "{hint}"
        );
        assert!(denial_hint("touch: /etc/x: Operation not permitted", root).is_some());
        assert!(denial_hint("error[E0308]: mismatched types", root).is_none());
    }
}
