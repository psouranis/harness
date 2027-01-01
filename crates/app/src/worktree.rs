//! `harn worktree`: one Git worktree per parallel agent task.
//!
//! A lightweight companion to boxes for agents that run inside an existing
//! session (such as the architect/coder subagents). Worktrees live outside
//! the repository, under `<worktrees_dir>/<repository>/<name>`.

use harnesser_core::{Core, Error, Result, Roots};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn run(core: &Core, args: &[String]) -> Result<i32> {
    let Some(command) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(2);
    };
    if matches!(command, "help" | "-h" | "--help") {
        print_usage();
        return Ok(0);
    }
    let rest = &args[1..];
    let repo = repo_root()?;
    let roots = core.roots();
    match command {
        "new" => {
            let name = rest
                .first()
                .ok_or_else(|| Error::InvalidInput("worktree new needs a name".into()))?;
            let base = rest.get(1).map(String::as_str).unwrap_or("HEAD");
            let dir = create(roots, &repo, name, base)?;
            println!("{}", dir.display());
            Ok(0)
        }
        "path" => {
            let name = rest
                .first()
                .ok_or_else(|| Error::InvalidInput("worktree path needs a name".into()))?;
            println!("{}", worktree_path(roots, &repo, name)?.display());
            Ok(0)
        }
        "list" => list(&repo),
        "rm" => {
            let name = rest
                .first()
                .ok_or_else(|| Error::InvalidInput("worktree rm needs a name".into()))?;
            remove(roots, &repo, name)?;
            Ok(0)
        }
        "run" => {
            let name = rest
                .first()
                .ok_or_else(|| Error::InvalidInput("worktree run needs a name".into()))?;
            let mut command = &rest[1..];
            if command.first().map(String::as_str) == Some("--") {
                command = &command[1..];
            }
            if command.is_empty() {
                return Err(Error::InvalidInput(
                    "worktree run needs a command after --".into(),
                ));
            }
            run_in(roots, &repo, name, command)
        }
        other => Err(Error::InvalidInput(format!(
            "worktree expects new, path, list, rm or run, not {other:?}"
        ))),
    }
}

fn print_usage() {
    println!(
        "usage:\n  harn worktree new <name> [base]   create branch+worktree, print its path\n  harn worktree path <name>          print a worktree's path\n  harn worktree list                 git worktree list for this repo\n  harn worktree rm <name>            remove a clean worktree\n  harn worktree run <name> -- cmd    run a command inside the worktree"
    );
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(Error::InvalidInput(format!(
            "bad worktree name {name:?} (use letters, digits, . _ -)"
        )));
    }
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| Error::io("run git", err))
}

fn repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().map_err(|err| Error::io("current directory", err))?;
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cwd)
        .output()
        .map_err(|err| Error::io("run git", err))?;
    if !output.status.success() {
        return Err(Error::InvalidInput(
            "not in a git repository (worktree needs one)".into(),
        ));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

fn worktree_path(roots: &Roots, repo: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    let repo_name = repo
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| Error::InvalidInput(format!("no name for {}", repo.display())))?;
    Ok(roots.worktrees_dir.join(repo_name).join(name))
}

fn create(roots: &Roots, repo: &Path, name: &str, base: &str) -> Result<PathBuf> {
    let dir = worktree_path(roots, repo, name)?;
    if dir.exists() {
        return Err(Error::Conflict(format!(
            "worktree already exists: {}",
            dir.display()
        )));
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| Error::io(format!("create {}", parent.display()), err))?;
    }
    let path = dir.display().to_string();
    let output = git(repo, &["worktree", "add", "-q", "-b", name, &path, base])?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(&dir);
        return Err(Error::InvalidInput(format!(
            "cannot create worktree {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(dir)
}

fn list(repo: &Path) -> Result<i32> {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "list"])
        .status()
        .map_err(|err| Error::io("run git", err))?;
    Ok(status.code().unwrap_or(1))
}

fn remove(roots: &Roots, repo: &Path, name: &str) -> Result<()> {
    let dir = worktree_path(roots, repo, name)?;
    if !dir.is_dir() {
        return Err(Error::InvalidInput(format!(
            "no worktree: {}",
            dir.display()
        )));
    }
    let path = dir.display().to_string();
    let output = git(repo, &["worktree", "remove", &path])?;
    if !output.status.success() {
        return Err(Error::InvalidInput(format!(
            "cannot remove worktree {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if let Some(parent) = dir.parent() {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

fn run_in(roots: &Roots, repo: &Path, name: &str, command: &[String]) -> Result<i32> {
    let dir = worktree_path(roots, repo, name)?;
    if !dir.is_dir() {
        return Err(Error::InvalidInput(format!(
            "no worktree: {}",
            dir.display()
        )));
    }
    let status = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(&dir)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| Error::io(format!("run {}", command[0]), err))?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        repo: PathBuf,
        roots: Roots,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "harn-worktree-{name}-{}-{}",
                std::process::id(),
                harnesser_core::util::now_unix()
            ));
            let _ = fs::remove_dir_all(&root);
            let home = root.join("home");
            let repo = home.join("code/api");
            fs::create_dir_all(&repo).unwrap();
            fs::write(repo.join("README"), "hello\n").unwrap();
            for args in [
                vec!["init", "-q", "-b", "main"],
                vec!["config", "user.name", "t"],
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "core.hooksPath", "/dev/null"],
                vec!["add", "README"],
                vec!["commit", "-q", "-m", "first"],
            ] {
                assert!(git(&repo, &args).unwrap().status.success(), "{args:?}");
            }
            let mut roots = Roots::for_home(&home);
            roots.worktrees_dir = root.join("worktrees");
            Self { root, repo, roots }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn creates_runs_and_removes_a_worktree() {
        let fixture = Fixture::new("workflow");
        let path = create(&fixture.roots, &fixture.repo, "task-1", "HEAD").unwrap();
        assert!(path.ends_with("api/task-1"));
        assert!(path.join("README").is_file());
        assert_eq!(
            worktree_path(&fixture.roots, &fixture.repo, "task-1").unwrap(),
            path
        );
        let code = run_in(
            &fixture.roots,
            &fixture.repo,
            "task-1",
            &["git".into(), "status".into(), "--short".into()],
        )
        .unwrap();
        assert_eq!(code, 0);

        fs::write(path.join("dirty.txt"), "x").unwrap();
        assert!(remove(&fixture.roots, &fixture.repo, "task-1").is_err());
        fs::remove_file(path.join("dirty.txt")).unwrap();
        remove(&fixture.roots, &fixture.repo, "task-1").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn rejects_bad_names_and_duplicates() {
        let fixture = Fixture::new("names");
        assert!(create(&fixture.roots, &fixture.repo, "a/b", "HEAD").is_err());
        assert!(create(&fixture.roots, &fixture.repo, ".", "HEAD").is_err());
        assert!(create(&fixture.roots, &fixture.repo, "..", "HEAD").is_err());
        assert!(create(&fixture.roots, &fixture.repo, "task", "HEAD").is_ok());
        let err = create(&fixture.roots, &fixture.repo, "task", "HEAD").unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }
}
