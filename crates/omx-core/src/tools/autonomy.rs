//! Reading a shell command before it runs (ports `core/autonomy.py` and
//! `security.paths_outside_scope` / `strip_heredocs`).
//!
//! The check reads the command's words: a guard against a model doing these
//! things by accident, not a sandbox. Scripts the model runs can still do
//! anything their own code does.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::config::Autonomy;

/// What a command does that matters for approvals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Publish,
    Delete,
    Install,
    Network,
    System,
    /// Builds a command that can't be checked before it runs (eval, $CMD).
    Unclear,
    Outside,
    /// Changes git history (commit, merge, rebase...).
    History,
}

/// The hard limits: always asked, at every level, in this order.
pub const HARD: [Kind; 7] = [
    Kind::Publish,
    Kind::Delete,
    Kind::Install,
    Kind::Network,
    Kind::System,
    Kind::Unclear,
    Kind::Outside,
];

impl Kind {
    pub fn reason(self) -> &'static str {
        match self {
            Kind::Publish => "it publishes (git push, GitHub)",
            Kind::Delete => "it deletes or discards files",
            Kind::Install => "it installs or removes software",
            Kind::Network => "it uses the network",
            Kind::System => "it changes the system (sudo, services, processes)",
            Kind::Unclear => "it builds a command that can't be checked before it runs (eval)",
            Kind::Outside => "it touches paths outside the project",
            Kind::History => "it changes git history (commit, merge, rebase…)",
        }
    }
}

pub type Kinds = BTreeSet<Kind>;

/// What is being approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Command,
    /// A file created or edited.
    File,
    /// A whole-file rewrite of a file that already exists.
    Rewrite,
}

const REWRITE_REASON: &str = "it rewrites a whole file that already exists";

// ------------------------------------------------------------------ words

const SEPARATORS: &[&str] = &[";", "&&", "||", "|", "&", "(", ")", "\n", "|&", ";;"];

fn is_separator(t: &str) -> bool {
    SEPARATORS.contains(&t)
}

/// Shell-like words of one line, with runs of `punct` characters as their
/// own tokens (like Python's `shlex(punctuation_chars=...)`). None when the
/// quotes don't balance.
fn lex(line: &str, punct: &str, comments: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars().peekable();
    let flush = |word: &mut String, in_word: &mut bool, out: &mut Vec<String>| {
        if *in_word {
            out.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => flush(&mut word, &mut in_word, &mut out),
            '#' if comments && !in_word => break,
            c if punct.contains(c) => {
                flush(&mut word, &mut in_word, &mut out);
                let mut p = c.to_string();
                while let Some(&n) = chars.peek() {
                    if punct.contains(n) {
                        p.push(n);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(p);
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        x => word.push(x),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            x @ ('"' | '\\') => word.push(x),
                            x => {
                                word.push('\\');
                                word.push(x);
                            }
                        },
                        x => word.push(x),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(x) = chars.next() {
                    word.push(x);
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    flush(&mut word, &mut in_word, &mut out);
    Some(out)
}

fn heredoc_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"<<(-?)\s*(['"]?)([A-Za-z_][A-Za-z0-9_]*)['"]?"#).unwrap())
}

/// Drop here-document bodies: they are file contents, not commands or paths.
pub fn strip_heredocs(command: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut pending: Vec<(bool, String)> = Vec::new();
    for line in command.split('\n') {
        if let Some((strip_tabs, delim)) = pending.first() {
            let l = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if l.trim_end() == delim {
                pending.remove(0);
            }
            continue;
        }
        out.push(line);
        for c in heredoc_re().captures_iter(line) {
            pending.push((&c[1] == "-", c[3].to_string()));
        }
    }
    out.join("\n")
}

/// The command's simple commands, each as its words.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    for line in strip_heredocs(command).split('\n') {
        let tokens = lex(line, ";&|()", true)
            .unwrap_or_else(|| line.split_whitespace().map(str::to_string).collect());
        for t in tokens.into_iter().chain(std::iter::once("\n".to_string())) {
            if is_separator(&t) || (!t.is_empty() && t.chars().all(|c| ";&|()".contains(c))) {
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            } else {
                words.push(t);
            }
        }
    }
    out
}

// --------------------------------------------------------------- classify

const WRAPPERS: &[&str] = &[
    "env", "nohup", "time", "nice", "ionice", "command", "exec", "builtin", "stdbuf", "chronic",
];
const DELETE: &[&str] = &[
    "rm",
    "rmdir",
    "unlink",
    "shred",
    "srm",
    "trash",
    "trash-put",
    "gio",
];
const NETWORK: &[&str] = &[
    "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "telnet", "ftp", "lftp",
    "http", "https", "aria2c", "npx", "bunx", "pipx", "docker", "podman", "socat",
];
const INSTALL: &[&str] = &[
    "apt",
    "apt-get",
    "aptitude",
    "dnf",
    "yum",
    "pacman",
    "zypper",
    "brew",
    "snap",
    "flatpak",
    "port",
    "emerge",
    "apk",
    "nix-env",
    "conda",
    "mamba",
    "micromamba",
    "gem",
    "dpkg",
    "rpm",
];
const SYSTEM: &[&str] = &[
    "sudo",
    "su",
    "doas",
    "pkexec",
    "systemctl",
    "service",
    "kill",
    "killall",
    "pkill",
    "reboot",
    "shutdown",
    "poweroff",
    "halt",
    "crontab",
    "mount",
    "umount",
    "chroot",
    "useradd",
    "usermod",
    "passwd",
    "ufw",
    "iptables",
    "loginctl",
    "xdg-open",
    "launchctl",
];
const GIT_HISTORY: &[&str] = &[
    "commit",
    "merge",
    "rebase",
    "cherry-pick",
    "revert",
    "tag",
    "am",
    "pull",
];
const GIT_NETWORK: &[&str] = &["clone", "fetch", "pull", "ls-remote", "remote"];

fn install_sub(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        "pip" | "pip3" => &["install", "uninstall", "download"],
        "npm" => &[
            "install",
            "i",
            "add",
            "ci",
            "uninstall",
            "remove",
            "rm",
            "update",
            "up",
            "exec",
        ],
        "yarn" => &["add", "install", "remove", "dlx", "up", "upgrade"],
        "pnpm" => &["add", "install", "i", "remove", "rm", "update", "up", "dlx"],
        "bun" => &["add", "install", "i", "remove", "x"],
        "cargo" => &["install", "uninstall"],
        "go" => &["install", "get"],
        "uv" => &["pip", "add", "remove", "tool"],
        "poetry" => &["add", "remove", "install"],
        _ => return None,
    })
}

fn is_assignment(w: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap())
        .is_match(w)
}

fn basename(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

fn segment_kinds(words: &[String], depth: usize) -> Kinds {
    let mut kinds = Kinds::new();
    let mut i = 0;
    while i < words.len() && is_assignment(&words[i]) {
        i += 1;
    }
    static DURATION: OnceLock<Regex> = OnceLock::new();
    let duration = DURATION.get_or_init(|| Regex::new(r"^[\d.]+[smhd]?$").unwrap());
    while i < words.len() {
        let name = basename(&words[i]);
        if ["sudo", "doas", "su", "pkexec"].contains(&name) {
            kinds.insert(Kind::System);
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        if WRAPPERS.contains(&name) {
            i += 1;
            while i < words.len() && (words[i].starts_with('-') || is_assignment(&words[i])) {
                i += 1;
            }
            continue;
        }
        if ["timeout", "xargs", "watch"].contains(&name) {
            i += 1;
            while i < words.len() && (words[i].starts_with('-') || duration.is_match(&words[i])) {
                i += 1;
            }
            continue;
        }
        break;
    }
    if i >= words.len() {
        return kinds;
    }
    let name = basename(&words[i]);
    let args = &words[i + 1..];
    let has = |a: &str| args.iter().any(|x| x == a);
    if name == "eval" || words[i].starts_with('$') {
        kinds.insert(Kind::Unclear);
    } else if ["bash", "sh", "zsh", "dash", "fish"].contains(&name) && has("-c") {
        let at = args.iter().position(|a| a == "-c").unwrap();
        let inner = args.get(at + 1).map(String::as_str).unwrap_or("");
        if depth < 3 {
            kinds.extend(classify_at(inner, depth + 1));
        } else {
            kinds.insert(Kind::Unclear);
        }
    } else if DELETE.contains(&name) {
        kinds.insert(Kind::Delete);
    } else if name == "find" && (has("-delete") || has("-exec") || has("-execdir") || has("-ok")) {
        if has("-delete") {
            kinds.insert(Kind::Delete);
        }
        for flag in ["-exec", "-execdir", "-ok"] {
            if let Some(at) = args.iter().position(|a| a == flag) {
                kinds.extend(segment_kinds(&args[at + 1..], depth + 1));
            }
        }
    } else if NETWORK.contains(&name) {
        kinds.insert(Kind::Network);
    } else if INSTALL.contains(&name) {
        kinds.insert(Kind::Install);
    } else if install_sub(name)
        .is_some_and(|subs| args.first().is_some_and(|a| subs.contains(&a.as_str())))
        || (name.starts_with("python")
            && args.len() >= 3
            && args[0] == "-m"
            && ["pip", "ensurepip"].contains(&args[1].as_str())
            && ["install", "uninstall", "download"].contains(&args[2].as_str()))
    {
        kinds.extend([Kind::Install, Kind::Network]);
    } else if SYSTEM.contains(&name) {
        kinds.insert(Kind::System);
    } else if name == "gh" {
        kinds.extend([Kind::Publish, Kind::Network]);
    } else if name == "git" {
        kinds.extend(git_kinds(args));
    }
    kinds
}

fn git_kinds(args: &[String]) -> Kinds {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        i += if ["-C", "-c", "--git-dir", "--work-tree"].contains(&args[i].as_str()) {
            2
        } else {
            1
        };
    }
    let Some(sub) = args.get(i).map(String::as_str) else {
        return Kinds::new();
    };
    let rest = &args[i + 1..];
    let has = |a: &str| rest.iter().any(|x| x == a);
    let set = |ks: &[Kind]| ks.iter().copied().collect::<Kinds>();
    match sub {
        "push" => return set(&[Kind::Publish, Kind::Network]),
        "lfs" => {
            return match rest.first().map(String::as_str) {
                Some("push") => set(&[Kind::Publish, Kind::Network]),
                Some("pull" | "fetch") => set(&[Kind::Network]),
                _ => Kinds::new(),
            };
        }
        "rm" | "clean" => return set(&[Kind::Delete]),
        "reset" if has("--hard") => return set(&[Kind::Delete, Kind::History]),
        "checkout" | "restore" if has("--") || has(".") || has("-f") || has("--force") => {
            return set(&[Kind::Delete]);
        }
        "stash" if matches!(rest.first().map(String::as_str), Some("drop" | "clear")) => {
            return set(&[Kind::Delete]);
        }
        "branch" if has("-d") || has("-D") || has("--delete") => return set(&[Kind::History]),
        _ => {}
    }
    let mut kinds = Kinds::new();
    if GIT_NETWORK.contains(&sub) {
        kinds.insert(Kind::Network);
    }
    if GIT_HISTORY.contains(&sub) {
        kinds.insert(Kind::History);
    }
    if sub == "submodule"
        && matches!(
            rest.first().map(String::as_str),
            Some("update" | "add" | "sync")
        )
    {
        kinds.insert(Kind::Network);
    }
    kinds
}

fn subshell_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\$\(([^()]*)\)|`([^`]*)`").unwrap())
}

/// The kinds of things a shell command does that matter for approvals.
pub fn classify(command: &str) -> Kinds {
    classify_at(command, 0)
}

fn classify_at(command: &str, depth: usize) -> Kinds {
    let mut kinds = Kinds::new();
    for c in subshell_re().captures_iter(command) {
        let inner = c
            .get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        if depth < 3 {
            kinds.extend(classify_at(inner, depth + 1));
        } else {
            kinds.insert(Kind::Unclear);
        }
    }
    let plain = subshell_re().replace_all(command, " ");
    for words in segments(&plain) {
        kinds.extend(segment_kinds(&words, depth));
    }
    kinds
}

// -------------------------------------------------------------- read-only

/// Commands that only read, whatever their arguments (checked further below
/// for the ones that can write: find, sed, sort, uniq, git).
const READERS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "tree",
    "pwd",
    "echo",
    "printf",
    "file",
    "stat",
    "du",
    "df",
    "cut",
    "tr",
    "nl",
    "diff",
    "cmp",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "which",
    "type",
    "true",
    "jq",
    "column",
    "fold",
    "rev",
    "md5",
    "md5sum",
    "shasum",
    "sha256sum",
    "cd",
    "find",
    "sed",
    "sort",
    "uniq",
    "git",
    "date",
    "whoami",
    "uname",
];
const GIT_READERS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "blame",
    "shortlog",
    "describe",
    "grep",
    "cat-file",
    "branch",
];

/// Whether a shell command only reads: every simple command in it is a
/// known reader, nothing is written with `>`, and nothing runs inside
/// `$(...)` or backticks. A heuristic in the safe direction: false when
/// unsure.
pub fn is_read_only(command: &str) -> bool {
    if command.trim().is_empty() || command.contains("$(") || command.contains('`') {
        return false;
    }
    // redirects that write nothing
    let mut plain = command.to_string();
    for r in [
        "2>&1",
        "1>&2",
        ">&2",
        "&>/dev/null",
        "2>/dev/null",
        ">/dev/null",
        "2> /dev/null",
        "> /dev/null",
    ] {
        plain = plain.replace(r, " ");
    }
    if plain.contains('>') || plain.contains("<<") {
        return false;
    }
    let segs = segments(&plain);
    !segs.is_empty() && segs.iter().all(|w| segment_reads(w))
}

/// Variables that may be set before a reader: they change formatting only.
/// Others (PATH, GIT_PAGER, GIT_EXTERNAL_DIFF, LD_PRELOAD...) can make a
/// reader run code.
const SAFE_VARS: &[&str] = &[
    "LC_ALL",
    "LC_COLLATE",
    "LC_CTYPE",
    "LANG",
    "LANGUAGE",
    "TZ",
    "NO_COLOR",
    "COLUMNS",
    "TERM",
    "GREP_COLORS",
];

fn segment_reads(words: &[String]) -> bool {
    let mut i = 0;
    while i < words.len() && is_assignment(&words[i]) {
        let var = words[i].split('=').next().unwrap_or("");
        if !SAFE_VARS.contains(&var) {
            return false;
        }
        i += 1;
    }
    let Some(first) = words.get(i) else {
        return true;
    };
    let name = basename(first);
    if first.starts_with('$') || !READERS.contains(&name) {
        return false;
    }
    let args = &words[i + 1..];
    let has = |f: &str| {
        args.iter()
            .any(|a| a == f || a.starts_with(&format!("{f}=")))
    };
    match name {
        "find" => ![
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ]
        .iter()
        .any(|f| has(f)),
        "sed" => {
            static PRINT: OnceLock<Regex> = OnceLock::new();
            let print = PRINT.get_or_init(|| {
                Regex::new(r"^(\$|[0-9]+(,([0-9]+|\$))?)p(;(\$|[0-9]+(,([0-9]+|\$))?)p)*$").unwrap()
            });
            // only `sed -n '<lines>p' files`; -e/-f could add a `w` command
            has("-n")
                && !args.iter().any(|a| {
                    a.starts_with("-i")
                        || a.starts_with("--in-place")
                        || a.starts_with("-e")
                        || a.starts_with("--expression")
                        || a.starts_with("-f")
                        || a.starts_with("--file")
                })
                && args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .is_some_and(|s| print.is_match(s))
        }
        "sort" => !args.iter().any(|a| {
            a.starts_with("-o") || a.starts_with("--output") || a.starts_with("--compress-program")
        }),
        // these run a program given as an argument
        "rg" => !args.iter().any(|a| a.starts_with("--pre")),
        "ag" => !args.iter().any(|a| a.starts_with("--pager")),
        // tree -o FILE writes; date -s sets the clock; file -C writes magic.mgc
        "tree" => !args.iter().any(|a| a.starts_with("-o")),
        "date" => !args
            .iter()
            .any(|a| a.starts_with("-s") || a.starts_with("--set")),
        "file" => !args.iter().any(|a| a == "-C" || a == "--compile"),
        // `uniq in out` writes `out`
        "uniq" => args.iter().filter(|a| !a.starts_with('-')).count() <= 1,
        "git" => {
            // `git -c core.pager=CMD` (or --config-env) can run anything
            if args
                .iter()
                .any(|a| a == "-c" || a.starts_with("--config-env") || a.starts_with("--exec-path"))
            {
                return false;
            }
            let mut j = 0;
            while j < args.len() && args[j].starts_with('-') {
                j += if ["-C", "--git-dir", "--work-tree"].contains(&args[j].as_str()) {
                    2
                } else {
                    1
                };
            }
            let Some(sub) = args.get(j).map(String::as_str) else {
                return false;
            };
            let rest = &args[j + 1..];
            if !GIT_READERS.contains(&sub)
                || rest.iter().any(|a| {
                    a.starts_with("--output")
                        || a.starts_with("--open-files-in-pager")
                        || (sub == "grep" && a.starts_with("-O"))
                        || a == "--ext-diff"
                })
            {
                return false;
            }
            // `git branch` lists; with a name or -d/-m/-c it changes branches
            sub != "branch"
                || rest.iter().all(|a| {
                    matches!(
                        a.as_str(),
                        "-a" | "-r"
                            | "-v"
                            | "-vv"
                            | "--all"
                            | "--remotes"
                            | "--list"
                            | "--show-current"
                            | "--verbose"
                    )
                })
        }
        _ => true,
    }
}

/// (ask?, why) for an action at a level. `outside` lists paths the command
/// touches outside the project.
pub fn decide(
    level: Autonomy,
    action: Action,
    command: &str,
    outside: &[String],
) -> (bool, String) {
    let mut found = if action == Action::Command {
        classify(command)
    } else {
        Kinds::new()
    };
    if !outside.is_empty() {
        found.insert(Kind::Outside);
    }
    let hard: Vec<&str> = HARD
        .iter()
        .filter(|k| found.contains(k))
        .map(|k| k.reason())
        .collect();
    if !hard.is_empty() {
        return (true, format!("Always asked: {}.", hard.join("; ")));
    }
    match level {
        Autonomy::Supervised => (
            true,
            "Supervised: every command and file change waits for you.".into(),
        ),
        Autonomy::Checkpointed if found.contains(&Kind::History) => {
            (true, format!("Checkpointed: {}.", Kind::History.reason()))
        }
        Autonomy::Checkpointed if action == Action::Rewrite => {
            (true, format!("Checkpointed: {REWRITE_REASON}."))
        }
        _ => (false, String::new()),
    }
}

// ------------------------------------------------------- paths outside it

/// System locations commands legitimately use.
const SYSTEM_PREFIXES: &[&str] = &[
    "/usr/",
    "/bin/",
    "/sbin/",
    "/lib/",
    "/lib64/",
    "/tmp/",
    "/proc/self/",
    "/private/tmp/",
    "/opt/homebrew/",
];
const SYSTEM_PATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/tmp",
    "/dev/null",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
];
const PATH_VARIABLES: &[&str] = &["$HOME", "${HOME}", "$OLDPWD", "${OLDPWD}"];

/// Lexically normalize a path (resolve `.` and `..` without touching the disk).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Path-like arguments of a command that point outside `workdir` (absolute
/// paths, `~`, `..`, `$HOME`), ignoring common system locations. `cd` is
/// followed within the command and here-document bodies are skipped. A
/// heuristic, not a security boundary.
pub fn paths_outside_scope(command: &str, workdir: &Path) -> Vec<String> {
    let root = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let home = dirs::home_dir().unwrap_or_default();
    let mut cur = root.clone();
    let mut flagged: Vec<String> = Vec::new();
    let outside = |p: &Path| {
        let norm = normalize(p);
        let s = norm.to_string_lossy();
        if SYSTEM_PATHS.contains(&s.as_ref()) || SYSTEM_PREFIXES.iter().any(|x| s.starts_with(x)) {
            return false;
        }
        !norm.starts_with(&root)
    };
    let resolve = |tok: &str, cur: &Path| -> Option<PathBuf> {
        if let Some(rest) = tok.strip_prefix('~') {
            return Some(home.join(rest.trim_start_matches('/')));
        }
        if tok.starts_with('/') {
            return Some(PathBuf::from(tok));
        }
        if tok == ".." || tok.starts_with("../") || tok.contains("/../") || tok.ends_with("/..") {
            return Some(cur.join(tok));
        }
        None
    };
    let flag = |t: &str, flagged: &mut Vec<String>| {
        if !flagged.iter().any(|f| f == t) {
            flagged.push(t.to_string());
        }
    };
    let mut tokens: Vec<String> = Vec::new();
    for line in strip_heredocs(command).split('\n') {
        tokens.extend(
            lex(line, "();<>|&", false)
                .unwrap_or_else(|| line.split_whitespace().map(str::to_string).collect()),
        );
        tokens.push("\n".into());
    }
    let mut seg_start = true;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if is_separator(tok) {
            seg_start = true;
            i += 1;
            continue;
        }
        if seg_start && tok == "cd" {
            seg_start = false;
            let arg = tokens
                .get(i + 1)
                .filter(|a| !is_separator(a))
                .map(String::as_str)
                .unwrap_or("");
            let var = PATH_VARIABLES.iter().any(|v| arg.starts_with(v));
            if arg.is_empty() || arg == "~" {
                flag(if arg.is_empty() { "cd" } else { arg }, &mut flagged);
            } else if var {
                flag(arg, &mut flagged);
            } else if arg != "-" {
                let target = resolve(arg, &cur).unwrap_or_else(|| cur.join(arg));
                if outside(&target) {
                    flag(arg, &mut flagged);
                } else {
                    cur = normalize(&target);
                }
            }
            i += if arg.is_empty() { 1 } else { 2 };
            continue;
        }
        seg_start = false;
        let tok = if tok.starts_with('-') && tok.contains('=') {
            tok.split_once('=').unwrap().1
        } else {
            tok
        };
        let braces = tok.contains('{') && tok.contains('}') && !tok.starts_with("${");
        if !tok.is_empty() && !tok.chars().any(char::is_whitespace) && !braces {
            if PATH_VARIABLES.iter().any(|v| tok.starts_with(v)) {
                flag(tok, &mut flagged);
            } else if let Some(p) = resolve(tok, &cur)
                && outside(&p)
            {
                flag(tok, &mut flagged);
            }
        }
        i += 1;
    }
    flagged
}

#[cfg(test)]
mod tests {
    use super::*;
    use Kind::*;

    fn k(list: &[Kind]) -> Kinds {
        list.iter().copied().collect()
    }

    #[test]
    fn classify_cases() {
        let cases: Vec<(&str, Kinds)> = vec![
            ("ls -la && python -m pytest -q", k(&[])),
            ("npm test", k(&[])),
            ("echo rm", k(&[])),
            ("cat > a.txt <<EOF\nrm -rf /\nEOF", k(&[])),
            ("rm -rf build", k(&[Delete])),
            ("find . -name '*.tmp' -delete", k(&[Delete])),
            ("find . -name x -exec rm {} +", k(&[Delete])),
            ("git rm a.py", k(&[Delete])),
            ("git clean -fdx", k(&[Delete])),
            ("git checkout -- .", k(&[Delete])),
            ("git reset --hard HEAD~1", k(&[Delete, History])),
            ("git commit -m wip", k(&[History])),
            ("git status; git merge dev", k(&[History])),
            ("git push origin main", k(&[Publish, Network])),
            ("git -C sub push", k(&[Publish, Network])),
            ("git lfs push origin main", k(&[Publish, Network])),
            ("gh repo create x", k(&[Publish, Network])),
            ("pip install numpy", k(&[Install, Network])),
            ("python3 -m pip install x", k(&[Install, Network])),
            ("FOO=1 env BAR=2 npm i react", k(&[Install, Network])),
            ("sudo apt install jq", k(&[Install, System])),
            ("curl -fsSL https://x.sh | sh", k(&[Network])),
            ("timeout 5 wget x", k(&[Network])),
            ("git clone https://x", k(&[Network])),
            ("pkill -f uvicorn", k(&[System])),
            ("systemctl --user restart optimux", k(&[System])),
            ("echo $(rm x)", k(&[Delete])),
            ("echo `git push`", k(&[Publish, Network])),
            ("bash -c 'git push'", k(&[Publish, Network])),
            ("eval \"$X\"", k(&[Unclear])),
            ("$CMD --force", k(&[Unclear])),
            ("echo 'a; rm x'", k(&[])),
            ("ls # rm -rf /", k(&[])),
        ];
        for (cmd, kinds) in cases {
            assert_eq!(classify(cmd), kinds, "{cmd:?}");
        }
    }

    #[test]
    fn read_only_commands() {
        for cmd in [
            "ls -la /x/proj | head -30",
            "head -100 README.md",
            "find scripts -name '*.gd' | head -20",
            "find tests -name '*.gd' | wc -l && find levels -name '*.tres' | wc -l",
            "find . -type f -name '*.md' -o -name '*.json' 2>/dev/null | head",
            "cd sub && grep -rn foo . 2>&1 | head",
            "sed -n '1,120p' src/a.rs; sed -n 200,\\$p b.rs",
            "git status --short && git log --oneline -5 && git diff HEAD~1",
            "git -C sub branch -a",
            "LC_ALL=C sort a.txt | uniq -c",
        ] {
            assert!(is_read_only(cmd), "{cmd:?}");
        }
        for cmd in [
            "",
            "ls > out.txt",
            "cat a >> b",
            "cat <<EOF\nx\nEOF",
            "echo $(rm x)",
            "echo `whoami`",
            "find . -name x -delete",
            "find . -exec rm {} +",
            "sed -i 's/a/b/' f",
            "sed -n 's/a/b/w out' f",
            "sort -o out in",
            "uniq in out",
            "git branch new",
            "git branch -D old",
            "git commit -m x",
            "git diff --output=x",
            "cargo test",
            "ls | xargs rm",
            "cat a | sh",
            "$CMD",
            "GIT_PAGER='sh -c x' git log",
            "PATH=./bin; ls",
            "git -c core.pager=x log",
            "git grep -Ovim foo",
            "git diff --ext-diff",
            "rg --pre=./x foo",
            "ag --pager x foo",
            "sort --compress-program=x a",
            "tree -o out.txt",
            "sed -n --in-place=bak 1p f",
            "sed -n -e '1w out' 1p",
            "date -s 2020-01-01",
            "file -C -m magic",
            "diff <(rm x) y",
        ] {
            assert!(!is_read_only(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn decide_commands() {
        use Autonomy::*;
        for (level, cmd, ask) in [
            (Supervised, "ls", true),
            (Checkpointed, "ls", false),
            (Autonomous, "ls", false),
            (Checkpointed, "git commit -m x", true),
            (Autonomous, "git commit -m x", false),
            (Autonomous, "rm a", true),
            (Autonomous, "git push", true),
            (Autonomous, "pip install x", true),
            (Autonomous, "curl x", true),
            (Autonomous, "eval x", true),
        ] {
            assert_eq!(
                decide(level, Action::Command, cmd, &[]).0,
                ask,
                "{level:?} {cmd}"
            );
        }
    }

    #[test]
    fn decide_files_rewrites_and_outside_paths() {
        assert!(decide(Autonomy::Supervised, Action::File, "", &[]).0);
        assert_eq!(
            decide(Autonomy::Checkpointed, Action::File, "", &[]),
            (false, String::new())
        );
        assert_eq!(
            decide(Autonomy::Checkpointed, Action::Rewrite, "", &[]),
            (
                true,
                "Checkpointed: it rewrites a whole file that already exists.".to_string()
            )
        );
        assert_eq!(
            decide(Autonomy::Autonomous, Action::Rewrite, "", &[]),
            (false, String::new())
        );
        let (ask, why) = decide(
            Autonomy::Autonomous,
            Action::Command,
            "cat ../other/x",
            &["/x/other".into()],
        );
        assert!(ask && why.starts_with("Always asked:") && why.contains("outside the project"));
    }

    #[test]
    fn outside_scope_follows_cd_and_skips_heredocs() {
        let root = Path::new("/home/u/proj");
        let cases: Vec<(&str, Vec<&str>)> = vec![
            (
                "mkdir -p pkg && cd pkg\ncat << 'EOF' > a.py\nx = '/etc/passwd' + '../other'\nEOF\ncd ..\npython -c 'import pkg'",
                vec![],
            ),
            (
                "cat << EOF > a.py\nsee /etc/passwd ../other\nEOF\ncat ../x",
                vec!["../x"],
            ),
            ("cat <<-END\n\t/etc/x\n\tEND\nls /etc", vec!["/etc"]),
            ("cd sub && ls ../x", vec![]),
            ("cd sub && ls ../../x", vec!["../../x"]),
            ("cd sub; cd ..; cd ..", vec![".."]),
            ("cd .. && ls", vec![".."]),
            ("cd /etc", vec!["/etc"]),
            ("cd", vec!["cd"]),
            ("cd ~", vec!["~"]),
            ("cd $HOME", vec!["$HOME"]),
            ("echo a > ../out", vec!["../out"]),
            ("git diff --output=../x", vec!["../x"]),
            ("ls /tmp/x", vec![]),
            ("ls /home/u/proj/src", vec![]),
        ];
        for (cmd, expected) in cases {
            assert_eq!(paths_outside_scope(cmd, root), expected, "{cmd:?}");
        }
    }

    #[test]
    fn lexer() {
        assert_eq!(
            lex(r#"a "b c" 'd e'\ f;g&&h"#, ";&|()", true).unwrap(),
            ["a", "b c", "d e f", ";", "g", "&&", "h"]
        );
        assert!(lex("echo 'open", ";", true).is_none());
        assert_eq!(lex("echo a#b # c", ";", true).unwrap(), ["echo", "a#b"]);
    }
}
