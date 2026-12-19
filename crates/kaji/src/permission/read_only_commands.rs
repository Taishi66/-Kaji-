//! Shell command lines SmartApprove lets run without asking, decided locally
//! and without a model: a narrow list of commands that only read, joined by
//! `&&`, `;` or `|`, whose paths all stay inside the working directory and
//! name no credential file.
//!
//! `git` is left out on purpose: the repository's own configuration
//! (`core.fsmonitor`, `diff.external`, textconv drivers, `pager.<cmd>`,
//! `log.showSignature` with `gpg.program`, trace2 targets) can make any git
//! command run a program or write a file, so no form of it can be vouched for
//! from the command line alone.
//!
//! Anything the analysis cannot vouch for answers `false`, which keeps the
//! question for the user: a construct it does not parse, an option it does
//! not know to be harmless, a path it cannot resolve.

use std::path::{Component, Path, PathBuf};

use crate::permission::grants::split_shell_stages;
use crate::permission::secret_files::looks_like_a_secret;

const READ_ONLY_COMMANDS: [&str; 13] = [
    "ls", "cat", "head", "tail", "wc", "pwd", "find", "grep", "rg", "stat", "file", "which", "tree",
];

/// Shells whose `-c` syntax the analysis follows.
const POSIX_SHELLS: [&str; 5] = ["bash", "sh", "zsh", "dash", "ksh"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Separator {
    And,
    Semicolon,
    Pipe,
}

/// Whether `command`, run by the shell tool in `working_dir`, only reads
/// files inside `working_dir`.
pub fn is_read_only_command_line(command: &str, working_dir: &Path) -> bool {
    if cfg!(windows) || !runs_under_a_posix_shell() {
        return false;
    }
    let Ok(root) = working_dir.canonicalize() else {
        return false;
    };
    let Some((stages, separators)) = split_line(command) else {
        return false;
    };
    if split_shell_stages(command).as_deref() != Some(stages.as_slice()) {
        return false;
    }

    let mut cwd = root.clone();
    for (index, stage) in stages.iter().enumerate() {
        let Ok(tokens) = shell_words::split(stage) else {
            return false;
        };
        let Some(name) = tokens.first() else {
            return false;
        };
        if name == "cd" {
            let prefix = index == 0 && separators.first() == Some(&Separator::And);
            let [_, target] = tokens.as_slice() else {
                return false;
            };
            if !prefix || target.starts_with('-') {
                return false;
            }
            match readable_inside(target, &cwd, &root) {
                Some(directory) if directory.is_dir() => cwd = directory,
                _ => return false,
            }
            continue;
        }
        if !reads_only(name, &tokens[1..]) {
            return false;
        }
        if !tokens[1..]
            .iter()
            .all(|token| argument_stays_inside(token, &cwd, &root))
        {
            return false;
        }
    }
    true
}

/// Whether `path`, relative to `working_dir` unless absolute, names a place
/// inside `working_dir` once symbolic links are followed, and no credential
/// file either as written or once resolved.
pub fn path_reads_freely(path: &str, working_dir: &Path) -> bool {
    let Ok(root) = working_dir.canonicalize() else {
        return false;
    };
    readable_inside(path, &root, &root).is_some()
}

/// [`resolve_inside`], refusing a credential file as written or resolved.
fn readable_inside(path: &str, cwd: &Path, root: &Path) -> Option<PathBuf> {
    if looks_like_a_secret(Path::new(path)) {
        return None;
    }
    resolve_inside(path, cwd, root).filter(|resolved| !looks_like_a_secret(resolved))
}

fn runs_under_a_posix_shell() -> bool {
    match std::env::var("KAJI_SHELL") {
        Ok(shell) => Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| POSIX_SHELLS.contains(&name)),
        Err(_) => true,
    }
}

/// Cuts the line into stages and the separators between them, refusing every
/// construct beyond plain words, quotes and `&&`, `;`, `|`: expansions,
/// substitutions, redirections, globs, subshells, background jobs, comments,
/// escapes, line breaks.
fn split_line(command: &str) -> Option<(Vec<String>, Vec<Separator>)> {
    let mut stages = Vec::new();
    let mut separators = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    while let Some(c) = chars.next() {
        if matches!(c, '\n' | '\r' | '\0') {
            return None;
        }
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
                current.push(c);
            }
            Some(_) => {
                if matches!(c, '$' | '`' | '\\' | '!') {
                    return None;
                }
                if c == '"' {
                    quote = None;
                }
                current.push(c);
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    current.push(c);
                }
                '&' if chars.peek() == Some(&'&') => {
                    chars.next();
                    stages.push(std::mem::take(&mut current));
                    separators.push(Separator::And);
                }
                '|' if !matches!(chars.peek(), Some('|') | Some('&')) => {
                    stages.push(std::mem::take(&mut current));
                    separators.push(Separator::Pipe);
                }
                ';' => {
                    stages.push(std::mem::take(&mut current));
                    separators.push(Separator::Semicolon);
                }
                '&' | '|' | '$' | '`' | '\\' | '>' | '<' | '(' | ')' | '{' | '}' | '*' | '?'
                | '[' | ']' | '#' | '!' => return None,
                '~' => {
                    let previous = current.chars().last();
                    if !matches!(previous, Some(p) if !p.is_whitespace() && p != '=' && p != ':') {
                        return None;
                    }
                    current.push(c);
                }
                _ => current.push(c),
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    stages.push(current);
    let stages: Vec<String> = stages
        .into_iter()
        .map(|stage| stage.trim().to_string())
        .collect();
    if stages.iter().any(String::is_empty) {
        return None;
    }
    Some((stages, separators))
}

fn reads_only(name: &str, arguments: &[String]) -> bool {
    if !READ_ONLY_COMMANDS.contains(&name) {
        return false;
    }
    let options: Vec<&str> = arguments
        .iter()
        .map(String::as_str)
        .take_while(|argument| *argument != "--")
        .filter(|argument| argument.starts_with('-'))
        .collect();
    let short_cluster_has = |letters: &[char]| {
        options.iter().any(|option| {
            !option.starts_with("--") && option.chars().skip(1).any(|c| letters.contains(&c))
        })
    };
    let long_option_is = |names: &[&str]| {
        options.iter().any(|option| {
            names
                .iter()
                .any(|name| *option == *name || option.starts_with(&format!("{name}=")))
        })
    };
    match name {
        "find" => !arguments.iter().any(|argument| {
            matches!(
                argument.as_str(),
                "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-delete"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "grep" => !short_cluster_has(&['R']) && !long_option_is(&["--dereference-recursive"]),
        "rg" => {
            !short_cluster_has(&['L'])
                && !long_option_is(&["--follow", "--pre", "--pre-glob", "--hostname-bin"])
        }
        "tail" => !short_cluster_has(&['f', 'F']) && !long_option_is(&["--follow", "--retry"]),
        "tree" => !short_cluster_has(&['o', 'R', 'H']) && !long_option_is(&["--fromfile"]),
        "file" => !short_cluster_has(&['C']) && !long_option_is(&["--compile"]),
        _ => true,
    }
}

/// A word naming a path must stay inside the working directory and name no
/// credential file; an option is checked on the value it carries after `=`,
/// a short option that glues a path to itself is refused outright, and one
/// that glues a credential file name is refused too.
fn argument_stays_inside(argument: &str, cwd: &Path, root: &Path) -> bool {
    if argument == "-" || argument == "--" {
        return true;
    }
    if let Some(option) = argument.strip_prefix("--") {
        return match option.split_once('=') {
            Some((_, value)) if !value.is_empty() => readable_inside(value, cwd, root).is_some(),
            _ => true,
        };
    }
    if argument.starts_with('-') {
        let glued = argument.get(2..).unwrap_or_default();
        return !argument.contains('/') && !looks_like_a_secret(Path::new(glued));
    }
    readable_inside(argument, cwd, root).is_some()
}

/// Resolves `path` against `cwd`, following links in the part that exists,
/// and returns it when it lies inside `root`. A `..` in the part that does not
/// exist cannot be resolved and answers `None`.
fn resolve_inside(path: &str, cwd: &Path, root: &Path) -> Option<PathBuf> {
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    let mut missing = Vec::new();
    let mut existing = candidate.as_path();
    while existing.symlink_metadata().is_err() {
        missing.push(existing.file_name()?.to_os_string());
        existing = existing.parent()?;
    }
    let mut resolved = existing.canonicalize().ok()?;
    for name in missing.iter().rev() {
        match Path::new(name).components().next() {
            Some(Component::Normal(_)) => resolved.push(name),
            Some(Component::CurDir) => {}
            _ => return None,
        }
    }
    resolved.starts_with(root).then_some(resolved)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use test_case::test_case;

    struct Workspace {
        _root: tempfile::TempDir,
        dir: PathBuf,
    }

    fn workspace() -> Workspace {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("project");
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("README.md"), "readme").unwrap();
        std::fs::write(dir.join("app/server.py"), "print(1)").unwrap();
        std::fs::write(root.path().join("secret"), "outside").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret"), dir.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.path(), dir.join("up")).unwrap();
        std::fs::write(dir.join(".env"), "TOKEN=x").unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::os::unix::fs::symlink(dir.join(".env"), dir.join("innocent.txt")).unwrap();
        std::fs::create_dir_all(dir.join(".ssh")).unwrap();
        let dir = dir.canonicalize().unwrap();
        Workspace { _root: root, dir }
    }

    fn classify(command: &str) -> bool {
        let _shell = env_lock::lock_env([("KAJI_SHELL", None::<&str>)]);
        let workspace = workspace();
        let command = command.replace("{wd}", workspace.dir.to_str().unwrap());
        is_read_only_command_line(&command, &workspace.dir)
    }

    #[test_case("ls"; "ls")]
    #[test_case("ls -la app"; "ls_with_flags")]
    #[test_case("cat README.md"; "cat")]
    #[test_case("head -n 20 app/server.py"; "head")]
    #[test_case("tail -n 5 README.md"; "tail")]
    #[test_case("wc -l app/server.py README.md"; "wc")]
    #[test_case("pwd"; "pwd")]
    #[test_case("find . -name '*.py' -type f"; "find_quoted_glob")]
    #[test_case("grep -rn \"title\" app | head -20"; "grep_piped_to_head")]
    #[test_case("rg -n validate app; pwd"; "rg_then_pwd")]
    #[test_case("cd {wd} && cat README.md"; "cd_working_dir_prefix")]
    #[test_case("cd app && ls -la && cat server.py"; "cd_subdirectory_prefix")]
    #[test_case("stat README.md && file README.md"; "stat_and_file")]
    #[test_case("which python3"; "which")]
    #[test_case("tree app"; "tree")]
    #[test_case("cat {wd}/README.md"; "absolute_path_inside")]
    #[test_case("  ls    app  "; "irregular_spacing")]
    #[test_case("cat a.txt"; "plain_file_next_to_secrets")]
    #[test_case("grep -rn TOKEN ."; "recursive_grep_of_the_working_directory")]
    #[test_case("rg TOKEN"; "rg_without_a_path")]
    fn reads_inside_the_working_directory(command: &str) {
        assert!(classify(command), "{command} should run without asking");
    }

    #[test_case("cat README.md > copy.md"; "redirect_out")]
    #[test_case("cat README.md >> copy.md"; "append_out")]
    #[test_case("cat < README.md"; "redirect_in")]
    #[test_case("ls | tee listing.txt"; "tee")]
    #[test_case("find . -delete"; "find_delete")]
    #[test_case("find . -name x -exec rm {} \\;"; "find_exec")]
    #[test_case("find . -execdir rm x ;"; "find_execdir")]
    #[test_case("find . -fprint out.txt"; "find_fprint")]
    #[test_case("find . -ok rm x ;"; "find_ok")]
    #[test_case("git status; rm -rf ."; "chained_rm")]
    #[test_case("ls && rm -rf ."; "and_rm")]
    #[test_case("ls || rm x"; "or_rm")]
    #[test_case("ls & rm x"; "background_rm")]
    #[test_case("ls $(rm x)"; "substitution")]
    #[test_case("ls `rm x`"; "backticks")]
    #[test_case("cat \"$(rm x)\""; "quoted_substitution")]
    #[test_case("cat $HOME/.ssh/id_rsa"; "variable")]
    #[test_case("cat ~/.ssh/id_rsa"; "tilde")]
    #[test_case("cat /etc/shadow"; "absolute_outside")]
    #[test_case("cat ../secret"; "parent_outside")]
    #[test_case("cat escape"; "symlink_to_outside")]
    #[test_case("cat up/secret"; "directory_symlink_to_outside")]
    #[test_case("cat app/../../secret"; "parent_through_subdirectory")]
    #[test_case("cat missing/../../secret"; "parent_through_missing")]
    #[test_case("cd / && ls"; "cd_root")]
    #[test_case("cd .. && ls"; "cd_parent")]
    #[test_case("cd up && cat secret"; "cd_through_symlink")]
    #[test_case("ls && cd / && ls"; "cd_not_first")]
    #[test_case("cd app; ls"; "cd_without_and")]
    #[test_case("cd app"; "cd_alone")]
    #[test_case("grep -r x . | xargs rm"; "xargs_rm")]
    #[test_case("sudo ls"; "sudo")]
    #[test_case("FOO=1 ls"; "env_prefix")]
    #[test_case("echo hi"; "not_listed")]
    #[test_case("cat *"; "glob")]
    #[test_case("ls app/*.py"; "glob_in_path")]
    #[test_case("ls\nrm x"; "newline")]
    #[test_case("ls # && rm x"; "comment")]
    #[test_case("cat 'unbalanced"; "unbalanced_quote")]
    #[test_case("cat \\/etc/shadow"; "escape")]
    #[test_case("tail -f README.md"; "tail_follow")]
    #[test_case("tail -nf 5 README.md"; "tail_follow_in_cluster")]
    #[test_case("grep -R x ."; "grep_follows_links")]
    #[test_case("grep -f/etc/shadow README.md"; "glued_option_path")]
    #[test_case("grep --file=/etc/shadow README.md"; "long_option_path")]
    #[test_case("rg --pre ./run.sh x"; "rg_preprocessor")]
    #[test_case("rg -L x"; "rg_follow")]
    #[test_case("tree -o out.txt"; "tree_output")]
    #[test_case("file -C -m magic"; "file_compile")]
    #[test_case("git status"; "git_status")]
    #[test_case("git status --short"; "git_status_short")]
    #[test_case("git diff HEAD~1 -- app"; "git_diff_revision")]
    #[test_case("git log --oneline -5"; "git_log")]
    #[test_case("git show HEAD:app/server.py"; "git_show")]
    #[test_case("git branch --list"; "git_branch_list")]
    #[test_case("git branch -a -v"; "git_branch_all")]
    #[test_case("git rev-parse --show-toplevel"; "git_rev_parse")]
    #[test_case("git branch new-feature"; "git_branch_create")]
    #[test_case("git branch -D main"; "git_branch_delete")]
    #[test_case("git diff --output=patch.txt"; "git_diff_output")]
    #[test_case("git diff --ext-diff"; "git_ext_diff")]
    #[test_case("git -C / status"; "git_global_option")]
    #[test_case("git commit -m x"; "git_commit")]
    #[test_case("git push"; "git_push")]
    #[test_case("git diff /etc/passwd README.md"; "git_diff_outside")]
    #[test_case("/bin/ls"; "command_by_path")]
    #[test_case("ls |& cat"; "pipe_stderr")]
    #[test_case("ls &&"; "dangling_operator")]
    #[test_case("cat {app,README.md}"; "brace_expansion")]
    #[test_case("cat .env"; "dotenv")]
    #[test_case("cat .ENV"; "dotenv_other_case")]
    #[test_case("cat a.txt .env"; "dotenv_after_another_file")]
    #[test_case("cat app/.env.local"; "dotenv_variant")]
    #[test_case("cat innocent.txt"; "symlink_to_dotenv")]
    #[test_case("head -n 3 certs/server.pem"; "pem")]
    #[test_case("tail Credentials.json"; "credentials_other_case")]
    #[test_case("grep token config/secrets.yaml"; "grep_secrets_file")]
    #[test_case("rg password .aws"; "rg_cloud_credentials")]
    #[test_case("find .ssh"; "find_ssh_directory")]
    #[test_case("grep -f.env README.md"; "glued_secret_file")]
    #[test_case("grep --file=.npmrc README.md"; "long_option_secret_file")]
    #[test_case("cd .ssh && ls"; "cd_into_ssh")]
    #[test_case("cat id_ed25519"; "ssh_key")]
    #[test_case("cat .docker/config.json"; "docker_config")]
    fn still_asks(command: &str) {
        assert!(!classify(command), "{command} must still ask");
    }

    #[test]
    fn a_non_posix_shell_is_not_analysed() {
        let _shell = env_lock::lock_env([("KAJI_SHELL", Some("/usr/bin/fish"))]);
        let workspace = workspace();
        assert!(!is_read_only_command_line("ls", &workspace.dir));
    }

    #[test]
    fn a_posix_shell_set_by_path_is_analysed() {
        let _shell = env_lock::lock_env([("KAJI_SHELL", Some("/bin/zsh"))]);
        let workspace = workspace();
        assert!(is_read_only_command_line("ls", &workspace.dir));
    }

    #[test]
    fn a_working_directory_that_does_not_exist_answers_no() {
        assert!(!is_read_only_command_line(
            "ls",
            Path::new("/kaji-no-such-working-directory")
        ));
    }

    #[test]
    fn paths_resolve_through_links_for_the_read_tool() {
        let workspace = workspace();
        assert!(path_reads_freely("app/server.py", &workspace.dir));
        assert!(path_reads_freely("app/new.py", &workspace.dir));
        assert!(!path_reads_freely("escape", &workspace.dir));
        assert!(!path_reads_freely("up/secret", &workspace.dir));
        assert!(!path_reads_freely("/etc/hosts", &workspace.dir));
        assert!(!path_reads_freely("../secret", &workspace.dir));
    }

    #[test]
    fn the_read_tool_does_not_read_credential_files_freely() {
        let workspace = workspace();
        for path in [
            ".env",
            ".Env",
            "innocent.txt",
            "config/secrets.yaml",
            ".ssh/known_hosts",
            "certs/server.pem",
        ] {
            assert!(!path_reads_freely(path, &workspace.dir), "{path}");
        }
    }
}
