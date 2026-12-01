//! Git itself proves when a committed tree still describes the index. A
//! staged or otherwise unprovable index always goes through live ls-files.

use super::{Path, Result};
use crate::discovery::{
    SourceDiscoveryError,
    git::{git_output, proof_output},
};
use std::sync::OnceLock;

pub(super) enum GitInput {
    Outside,
    Live,
    Paths {
        paths: Vec<String>,
        maximum: u64,
        tree: OnceLock<(String, Vec<u8>)>,
    },
}

impl GitInput {
    pub(super) fn record(paths: Vec<String>, maximum: u64, available: &mut u64) -> Self {
        let size = paths.iter().fold(8192_u64, |sum, path| {
            sum.saturating_add(64)
                .saturating_add(u64::try_from(path.len()).unwrap_or(u64::MAX))
        });
        if size > *available {
            return Self::Live;
        }
        *available -= size;
        Self::Paths {
            paths,
            maximum: maximum.min(u64::try_from(super::super::CACHE_BYTES).unwrap_or(u64::MAX)),
            tree: OnceLock::new(),
        }
    }

    pub(super) fn paths(
        &self,
        root: &Path,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Option<&[String]>> {
        match self.proven_paths(root, cancelled) {
            Ok(paths) => Ok(paths),
            Err(SourceDiscoveryError::Cancelled) => Err(SourceDiscoveryError::Cancelled),
            // Optional Git proof failed. The authoritative bounded ls-files read
            // still decides tracked membership under the current repository.
            Err(_) => Ok(None),
        }
    }

    fn proven_paths(
        &self,
        root: &Path,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Option<&[String]>> {
        match self {
            Self::Outside
                if git_output(root, &["rev-parse", "--git-dir"], 8192, cancelled)?.is_none() =>
            {
                Ok(Some(&[]))
            }
            Self::Paths {
                paths,
                maximum,
                tree,
            } => {
                if std::env::var_os("GIT_REPLACE_REF_BASE").is_some()
                    || !proof_output(
                        root,
                        &[
                            "for-each-ref",
                            "--count=1",
                            "--format=%(objectname)",
                            "refs/replace/",
                        ],
                        128,
                        cancelled,
                    )?
                    .is_some_and(|refs| refs.is_empty())
                {
                    return Ok(None);
                }
                if let Some((oid, prefix)) = tree.get() {
                    let same =
                        proof_output(root, &["rev-parse", "--show-prefix"], 4096, cancelled)?
                            .as_ref()
                            == Some(prefix)
                            && matches_index(root, oid, cancelled)?;
                    return Ok(same.then_some(paths.as_slice()));
                }
                if let Some(binding) = bind_tree(root, paths, *maximum, cancelled)? {
                    let _ = tree.set(binding);
                    return Ok(Some(paths));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

// Resolve and verify a tree only when a subsequent temporal fence actually
// needs the tracked set. Bounds and cancellation also cover the Git probes.
fn bind_tree(
    root: &Path,
    paths: &[String],
    maximum: u64,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<(String, Vec<u8>)>> {
    let Some(oid) = proof_output(
        root,
        &["rev-parse", "--verify", "HEAD^{tree}"],
        128,
        cancelled,
    )?
    else {
        return Ok(None);
    };
    let Some(oid) = std::str::from_utf8(&oid)
        .ok()
        .map(str::trim)
        .filter(|v| matches!(v.len(), 40 | 64) && v.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Ok(None);
    };
    if !matches_index(root, oid, cancelled)? {
        return Ok(None);
    }
    let Some(prefix) = proof_output(root, &["rev-parse", "--show-prefix"], 4096, cancelled)? else {
        return Ok(None);
    };
    let Some(tree) = proof_output(
        root,
        &["ls-tree", "-rz", oid, "--", "."],
        maximum,
        cancelled,
    )?
    else {
        return Ok(None);
    };
    // A plain blob tree has no submodule enumeration or path presentation
    // configuration to interpret. Other trees keep Git's live tracked input.
    let mut names = paths.iter();
    for entry in tree
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            return Ok(None);
        };
        let header = &entry[..tab];
        let path = &entry[tab + 1..];
        if !(header.starts_with(b"100644 blob ")
            || header.starts_with(b"100755 blob ")
            || header.starts_with(b"120000 blob "))
            || !path.is_ascii()
            || names.next().is_none_or(|name| name.as_bytes() != path)
        {
            return Ok(None);
        }
    }
    Ok(names.next().is_none().then(|| (oid.to_owned(), prefix)))
}

fn matches_index(root: &Path, oid: &str, cancelled: &mut impl FnMut() -> bool) -> Result<bool> {
    Ok(proof_output(
        root,
        &[
            "diff-index",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "--no-renames",
            "--ignore-submodules=none",
            "--ita-visible-in-index",
            "-r",
            oid,
            "--",
            ".",
        ],
        128,
        cancelled,
    )?
    .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        error::Error,
        fs,
        process::{Command, Output},
    };

    type TestResult = std::result::Result<(), Box<dyn Error>>;
    fn git(root: &Path, args: &[&str]) -> std::io::Result<Output> {
        Command::new("git").arg("-C").arg(root).args(args).output()
    }

    fn run(root: &Path, args: &[&str]) -> std::result::Result<String, Box<dyn Error>> {
        let result = git(root, args)?;
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?.trim_end().to_owned())
    }

    fn committed(root: &Path) -> TestResult {
        run(root, &["init", "--quiet"])?;
        fs::write(root.join("seed.rs"), "pub fn seed() {}\n")?;
        fs::write(root.join(".gitignore"), "hidden.rs\n")?;
        run(root, &["add", ".gitignore", "seed.rs"])?;
        run(
            root,
            &[
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        )?;
        Ok(())
    }

    #[test]
    fn a_replacement_tree_cannot_certify_the_previously_tracked_paths() -> TestResult {
        let project = tempfile::tempdir()?;
        let root = project.path();
        committed(root)?;
        fs::write(root.join("hidden.rs"), "pub fn hidden() {}\n")?;
        let old = run(root, &["rev-parse", "HEAD^{tree}"])?;
        let mut budget = 1_048_576;
        let view = GitInput::record(
            vec![".gitignore".into(), "seed.rs".into()],
            1_048_576,
            &mut budget,
        );
        if git(root, &["--no-lazy-fetch", "--version"])?
            .status
            .success()
        {
            assert_eq!(
                view.paths(root, &mut || false)?.is_some(),
                std::env::var_os("GIT_REPLACE_REF_BASE").is_none()
            );
        }
        run(root, &["add", "--force", "hidden.rs"])?;
        let replacement = run(root, &["write-tree"])?;
        run(root, &["replace", &old, &replacement])?;
        assert!(view.paths(root, &mut || false)?.is_none());
        assert!(
            run(root, &["ls-files", "--cached"])?
                .lines()
                .any(|name| name == "hidden.rs")
        );
        Ok(())
    }

    #[test]
    fn a_custom_git_replacement_namespace_requires_live_tracked_input() -> TestResult {
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", "discovery::query::witness::git::tests::a_replacement_tree_cannot_certify_the_previously_tracked_paths"])
            .env("GIT_REPLACE_REF_BASE", "refs/example-replacements/").output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        Ok(())
    }

    #[test]
    fn missing_promisor_trees_are_never_fetched_by_an_optional_proof() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let origin = fixture.path().join("origin");
        let clone = fixture.path().join("partial");
        fs::create_dir(&origin)?;
        committed(&origin)?;
        run(&origin, &["config", "uploadpack.allowFilter", "true"])?;
        let tree = run(&origin, &["rev-parse", "HEAD^{tree}"])?;
        let output = Command::new("git")
            .args(["clone", "--no-local", "--no-checkout", "--filter=tree:0"])
            .arg(&origin)
            .arg(&clone)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let supported = git(&clone, &["--no-lazy-fetch", "--version"])?
            .status
            .success();
        if supported {
            assert!(
                !git(&clone, &["--no-lazy-fetch", "cat-file", "-e", &tree])?
                    .status
                    .success()
            );
        }
        assert!(proof_output(&clone, &["ls-tree", "-rz", &tree], 4096, &mut || false)?.is_none());
        if supported {
            assert!(
                !git(&clone, &["--no-lazy-fetch", "cat-file", "-e", &tree])?
                    .status
                    .success()
            );
        }
        // The local promisor actually has the object: an intentional regular
        // read hydrates it and makes a subsequent local-only read succeed.
        assert!(git(&clone, &["ls-tree", "-r", &tree])?.status.success());
        if supported {
            assert!(
                git(&clone, &["--no-lazy-fetch", "cat-file", "-e", &tree])?
                    .status
                    .success()
            );
        }
        Ok(())
    }
}
