use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, anyhow};

/// One checkout of one repository. Outside git, the directory itself plays both parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// The shared git directory, the same for every worktree.
    pub repo: String,
    /// The root of this checkout.
    pub tree: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub workspace: Workspace,
    /// Relative to the checkout, separated by `/` on every platform.
    pub path: String,
}

impl Workspace {
    pub fn containing(dir: &Path) -> Result<Self> {
        let (repo, tree) = locate(&dunce::canonicalize(dir)?)?;
        Ok(Self { repo: utf8(&repo)?, tree: utf8(&tree)? })
    }
}

impl Target {
    /// The file does not have to exist, and may be in a different repository from `cwd`.
    pub fn new(cwd: &Path, path: &Path) -> Result<Self> {
        let file = resolve(&cwd.join(path))?;
        let folder = file
            .ancestors()
            .skip(1)
            .find(|dir| dir.is_dir())
            .ok_or_else(|| anyhow!("{} is not a file path", file.display()))?;
        let (repo, tree) = locate(folder)?;
        let mut path = utf8(file.strip_prefix(&tree).unwrap_or(&file))?;
        if cfg!(windows) {
            path = path.replace('\\', "/");
        }
        Ok(Self { workspace: Workspace { repo: utf8(&repo)?, tree: utf8(&tree)? }, path })
    }
}

/// Returns the shared git directory and the checkout root for a canonical directory.
fn locate(dir: &Path) -> io::Result<(PathBuf, PathBuf)> {
    for tree in dir.ancestors() {
        let dot_git = tree.join(".git");
        let Ok(meta) = fs::metadata(&dot_git) else { continue };
        let git_dir = if meta.is_dir() {
            dot_git
        } else {
            let pointer = fs::read_to_string(&dot_git)?;
            let Some(target) = pointer.strip_prefix("gitdir:") else { continue };
            tree.join(target.trim())
        };
        if !git_dir.join("HEAD").exists() {
            continue;
        }
        // Only linked worktrees have `commondir`.
        let common = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(shared) => git_dir.join(shared.trim()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => git_dir,
            Err(e) => return Err(e),
        };
        return Ok((dunce::canonicalize(common)?, tree.to_path_buf()));
    }
    Ok((dir.to_path_buf(), dir.to_path_buf()))
}

/// Like [`fs::canonicalize`], but trailing components may be missing.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    match dunce::canonicalize(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut parts = path.components();
            let Some(last) = parts.next_back() else { return Err(e) };
            let mut base = resolve(parts.as_path())?;
            match last {
                Component::Normal(name) => base.push(name),
                Component::ParentDir => {
                    base.pop();
                }
                _ => {}
            }
            Ok(base)
        }
        done => done,
    }
}

fn utf8(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn assert_agrees_with_git(dir: &Path) {
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"];
        let out = git(dir, &args);
        let expected: Vec<_> = out.lines().map(|l| dunce::canonicalize(l).unwrap()).collect();
        let (repo, tree) = locate(&dunce::canonicalize(dir).unwrap()).unwrap();
        assert_eq!([repo, tree], *expected, "in {}", dir.display());
    }

    #[test]
    fn finds_the_same_workspace_as_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (repo, other) = (root.join("repo"), root.join("other"));
        fs::create_dir_all(repo.join("a/b")).unwrap();
        fs::create_dir(&other).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&repo, &["worktree", "add", "-q", "../linked"]);
        git(&other, &["init", "-q"]);
        git(&other, &["submodule", "--quiet", "add", "../repo", "sub"]);

        for dir in [&repo, &repo.join("a/b"), &root.join("linked"), &other, &other.join("sub")] {
            assert_agrees_with_git(dir);
        }
    }

    #[test]
    fn targets_may_not_exist_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("a")).unwrap();
        git(&repo, &["init", "-q"]);

        let target = Target::new(tmp.path(), Path::new("repo/a/../new/deep/../x.rs")).unwrap();
        assert_eq!(target.path, "new/x.rs");
        assert_eq!(target.workspace, Workspace::containing(&repo).unwrap());
    }

    #[test]
    fn a_plain_folder_is_its_own_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = Workspace::containing(tmp.path()).unwrap();
        assert_eq!(plain.repo, plain.tree);
    }
}
