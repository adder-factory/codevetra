//! The generated CLI must validate its inputs on every platform, before opening storage.
use std::{error::Error, fs, process::Command};

#[test]
fn worktree_scope_cli_rejects_invalid_files_before_opening_a_project() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let paths = dir.path().join("paths.txt");
    let project = dir.path().join("missing-project");
    for contents in [
        b"\n".as_slice(),
        b"a\n\n",
        b"a\rb",
        b"../relative\n",
        b"\xff",
    ] {
        fs::write(&paths, contents)?;
        let output = Command::new(env!("CARGO_BIN_EXE_codevetra"))
            .args(["find", "entry", "--scope-changed-paths-file"])
            .arg(&paths)
            .arg("--project-path")
            .arg(&project)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("scope_invalid"));
        assert!(!project.exists());
    }
    Ok(())
}

#[test]
fn worktree_scope_rejects_competing_stdin_consumers_before_reading() -> Result<(), Box<dyn Error>> {
    for args in [
        &["affected", "--stdin"][..],
        &["review", "context", "-"],
        &["review", "context", "--diff", "-"],
        &["trace-to-culprits"],
        &["summaries", "save"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codevetra"))
            .args(args)
            .args(["--scope-changed-paths-file", "-"])
            .stdin(std::process::Stdio::null())
            .output()?;
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("scope_invalid: stdin already supplies this query"),
            "{args:?}: {:?}",
            output.stderr
        );
    }
    Ok(())
}

#[test]
fn worktree_scope_generated_inputs_open_stdin_only_through_the_shared_reservation()
-> Result<(), Box<dyn Error>> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut pending = vec![root.join("generated_cli"), root.join("generated_cli.rs")];
    let mut readers = Vec::new();
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            for child in fs::read_dir(path)? {
                pending.push(child?.path());
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            for line in fs::read_to_string(&path)?
                .lines()
                .filter(|line| line.contains("stdin()"))
            {
                readers.push((
                    path.strip_prefix(&root)?.to_path_buf(),
                    line.trim().to_owned(),
                ));
            }
        }
    }
    // Each query reader takes the shared reservation. Opening stdin elsewhere bypasses it.
    assert_eq!(
        readers,
        [(
            std::path::PathBuf::from("generated_cli/worktree_scope.rs"),
            "Ok(std::io::stdin().lock())".to_owned()
        )]
    );
    Ok(())
}
