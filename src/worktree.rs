//! Finding, and when needed creating, the checkout of a service's
//! repository that has a given branch checked out.
//!
//! Any checkout of the repository counts: the repository itself when it is
//! on that branch, or a git worktree made by anyone. Only when there is none
//! does stagehand create a worktree, next to the database in
//! `worktrees/<service>/<branch>`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::Store;
use crate::daemon::path_text;
use crate::service::Service;

/// Run git in `repo` and return what it printed.
pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "`git {}` failed in {}: {}",
            args.join(" "),
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The checkouts in `git worktree list --porcelain` output, each with the
/// branch it is on (none when its HEAD is detached).
fn parse_worktrees(output: &str) -> Vec<(PathBuf, Option<String>)> {
    let mut worktrees: Vec<(PathBuf, Option<String>)> = Vec::new();
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktrees.push((PathBuf::from(path), None));
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && let Some((_, current)) = worktrees.last_mut()
        {
            *current = Some(branch.to_string());
        }
    }
    worktrees
}

fn validate_branch(repo: &Path, branch: &str) -> Result<()> {
    // Also keeps a branch from being read as an option or a path outside
    // the worktrees directory.
    if branch.starts_with('-') || git(repo, &["check-ref-format", "--branch", branch]).is_err() {
        bail!("`{branch}` is not a valid branch name");
    }
    Ok(())
}

/// The checkout of `repo` that has `branch` checked out, if there is one
/// (and its directory still exists).
pub fn find(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let listing = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktrees(&listing)
        .into_iter()
        .find(|(path, current)| current.as_deref() == Some(branch) && path.is_dir())
        .map(|(path, _)| path))
}

/// The local branches of `repo`, most recently committed to first.
pub fn branches(repo: &Path) -> Result<Vec<String>> {
    let listing = git(
        repo,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
        ],
    )?;
    Ok(listing.lines().map(str::to_string).collect())
}

/// Where a checkout came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Existing,
    Created,
}

/// The checkout of `service` on `branch`, created as a new worktree if no
/// checkout has that branch. A branch that only exists on a remote is
/// checked out from there; one that exists nowhere is an error.
pub fn ensure(store: &Store, service: &Service, branch: &str) -> Result<(PathBuf, Origin)> {
    let repo = &service.repo;
    validate_branch(repo, branch)?;
    if let Some(path) = find(repo, branch)? {
        return Ok((path, Origin::Existing));
    }
    let path = store
        .dir()
        .join("worktrees")
        .join(&service.name)
        .join(branch);
    // Forget worktrees whose directories were deleted, or git refuses to
    // check their branch out again.
    git(repo, &["worktree", "prune"])?;
    git(repo, &["worktree", "add", path_text(&path)?, branch]).with_context(|| {
        format!(
            "creating a worktree for branch `{branch}` of service `{}`",
            service.name
        )
    })?;
    // As git reports it, so it matches what `find` returns later.
    let path = find(repo, branch)?.unwrap_or(path);
    Ok((path, Origin::Created))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceUpdate;

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        service: Service,
    }

    /// A store and a service whose repository has one commit on `main` and
    /// a second branch, `feature/x`.
    fn fixture() -> Result<Fixture> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "--quiet", "--initial-branch=main"])?;
        git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "first",
            ],
        )?;
        git(&repo, &["branch", "feature/x"])?;

        let store = Store::open(&dir.path().join("state").join("stagehand.db"))?;
        store.service_set(
            "api",
            &ServiceUpdate {
                repo: Some(repo),
                start: Some("run".into()),
                ..Default::default()
            },
        )?;
        let service = store.service_get("api")?.expect("just created");
        Ok(Fixture {
            _dir: dir,
            store,
            service,
        })
    }

    #[test]
    fn lists_local_branches() -> Result<()> {
        let fx = fixture()?;
        let mut branches = branches(&fx.service.repo)?;
        branches.sort();
        assert_eq!(branches, ["feature/x", "main"]);
        Ok(())
    }

    #[test]
    fn the_repository_itself_serves_the_branch_it_is_on() -> Result<()> {
        let fx = fixture()?;
        let (path, origin) = ensure(&fx.store, &fx.service, "main")?;
        assert_eq!(path, fx.service.repo);
        assert_eq!(origin, Origin::Existing);
        Ok(())
    }

    #[test]
    fn another_branch_gets_a_worktree_that_is_reused() -> Result<()> {
        let fx = fixture()?;

        let (path, origin) = ensure(&fx.store, &fx.service, "feature/x")?;
        assert_eq!(origin, Origin::Created);
        assert!(path.ends_with("worktrees/api/feature/x"));
        assert!(path.join(".git").exists());
        assert_eq!(
            git(&path, &["branch", "--show-current"])?.trim(),
            "feature/x"
        );

        let again = ensure(&fx.store, &fx.service, "feature/x")?;
        assert_eq!(again, (path.clone(), Origin::Existing));

        // Deleted by hand: made again rather than tripping over git's record
        // of the old one.
        std::fs::remove_dir_all(&path)?;
        let remade = ensure(&fx.store, &fx.service, "feature/x")?;
        assert_eq!(remade, (path, Origin::Created));
        Ok(())
    }

    #[test]
    fn a_worktree_made_by_someone_else_is_used() -> Result<()> {
        let fx = fixture()?;
        let elsewhere = fx.service.repo.with_file_name("elsewhere");
        git(
            &fx.service.repo,
            &["worktree", "add", path_text(&elsewhere)?, "feature/x"],
        )?;

        let (path, origin) = ensure(&fx.store, &fx.service, "feature/x")?;
        assert_eq!(origin, Origin::Existing);
        assert_eq!(path, elsewhere.canonicalize()?);
        Ok(())
    }

    #[test]
    fn a_missing_or_invalid_branch_is_an_error() -> Result<()> {
        let fx = fixture()?;
        let err = ensure(&fx.store, &fx.service, "nope").expect_err("no such branch");
        assert!(format!("{err:#}").contains("creating a worktree for branch `nope`"));
        for bad in ["-b", "../../escape", "two words", ""] {
            assert!(ensure(&fx.store, &fx.service, bad).is_err(), "{bad}");
        }
        assert!(!fx.store.dir().join("worktrees").join("api").exists());
        Ok(())
    }

    #[test]
    fn parses_the_worktree_listing() {
        let listing = "\
worktree /repos/api
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /trees/api/feature/x
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feature/x

worktree /trees/detached
HEAD 3333333333333333333333333333333333333333
detached
";
        assert_eq!(
            parse_worktrees(listing),
            [
                (PathBuf::from("/repos/api"), Some("main".to_string())),
                (
                    PathBuf::from("/trees/api/feature/x"),
                    Some("feature/x".to_string())
                ),
                (PathBuf::from("/trees/detached"), None),
            ]
        );
    }
}
