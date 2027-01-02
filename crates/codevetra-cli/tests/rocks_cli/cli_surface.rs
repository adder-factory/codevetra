use super::{TestResult, cli, json, project};

#[test]
fn explicit_json_works_with_real_tool_and_operator_reports() -> TestResult {
    let root = project()?;
    let other = tempfile::tempdir()?;
    let path = root.path().to_str().ok_or("project path")?;
    json(
        other.path(),
        &["index", "--project-path", path, "--format", "json"],
    )?;
    assert!(!other.path().join(".codevetra").exists());
    let doctor = json(other.path(), &["doctor", "-p", path, "--format", "json"])?;
    assert_eq!(doctor["projectReadiness"]["index"], "ready");
    let node = json(root.path(), &["node", "target", "--format", "json"])?;
    assert_eq!(node["freshness"], "current");
    assert_eq!(
        node["evidence"]["results"][0]["symbol"]["path"],
        "src/provider.rs"
    );
    let files = json(root.path(), &["files", "--format", "json"])?;
    assert_eq!(files["evidence"]["format"], "tree");
    assert_eq!(files, json(root.path(), &["files", "--json"])?);
    let playbook = json(root.path(), &["playbook", "--format", "json"])?;
    let guide = json(other.path(), &["guide", "--format", "json"])?;
    assert_eq!(playbook["text"], guide["text"]);
    assert!(
        guide["text"]
            .as_str()
            .is_some_and(|text| text.contains("codevetra_status"))
    );
    for command in [&["backend", "status"][..], &["mcp-budget"]] {
        let report = json(root.path(), &[command, &["--format", "json"]].concat())?;
        assert_eq!(report, json(root.path(), &[command, &["--json"]].concat())?);
        assert_eq!(
            report,
            json(
                root.path(),
                &[command, &["--json", "--format", "text"]].concat()
            )?
        );
    }
    Ok(())
}

#[test]
fn manual_covers_nested_and_generated_commands_without_hidden_adapters() -> TestResult {
    let root = tempfile::tempdir()?;
    let output = cli(root.path(), &["man"])?;
    assert!(output.status.success());
    let page = String::from_utf8(output.stdout)?;
    assert!(page.starts_with(".TH CODEVETRA 1 "));
    assert_eq!(
        page.lines().filter(|line| line.starts_with(".TH ")).count(),
        1
    );
    assert!(page.contains(".SH \"EXIT STATUS\""));
    assert_eq!(
        json(root.path(), &["man", "--format", "json"])?["text"],
        page
    );
    let visible = page.replace(r"\-", "-");
    let reference = include_str!("../../../../docs/CLI-REFERENCE.md").replace('`', "");
    let (_, statuses) = page
        .split_once(".SH \"EXIT STATUS\"")
        .ok_or("missing exit table")?;
    for row in statuses.split(".TP\n").skip(1) {
        let (code, meaning) = row
            .trim()
            .split_once('\n')
            .ok_or("missing status meaning")?;
        let number = code.trim_start_matches(r"\fB").trim_end_matches(r"\fR");
        assert!(reference.contains(&format!("| {number} | {meaning} |")));
    }
    for expected in [
        "codevetra db usage",
        "codevetra find",
        "--overlay-path",
        "--format",
    ] {
        assert!(visible.contains(expected), "{expected}");
    }
    assert!(!visible.contains("find-native"));
    assert!(!page.contains("__complete"));
    assert!(!root.path().join(".codevetra").exists());
    Ok(())
}

#[test]
fn manual_lists_short_options_and_visible_aliases_in_their_sections() -> TestResult {
    let root = tempfile::tempdir()?;
    let page = String::from_utf8(cli(root.path(), &["man"])?.stdout)?.replace(r"\-", "-");
    for (command, label) in [
        ("review", "-p, --project-path"),
        ("review", "--base-ref, --ref"),
        ("graph", "-l, --limit"),
        ("graph", "-k, --k, --top-k"),
        ("export", "-o, --out"),
        ("sync-if-dirty", "-q, --quiet"),
    ] {
        let section = page
            .split_once(&format!(".SS \"codevetra {command}\"\n"))
            .ok_or(command)?
            .1
            .split(".SS ")
            .next()
            .ok_or(command)?;
        assert!(
            section.contains(&format!(".TP\n\\fB{label}")),
            "{command} {label}"
        );
    }
    for alias in ["quickstart", "completion", "update", "uninstall"] {
        assert!(
            page.contains(&format!("Also available as {alias}.\n")),
            "{alias}"
        );
    }
    Ok(())
}

#[test]
fn manual_uses_the_release_date_for_the_package_version() -> TestResult {
    let root = tempfile::tempdir()?;
    let page = String::from_utf8(cli(root.path(), &["man"])?.stdout)?;
    let date = page.split_whitespace().nth(3).ok_or("missing date field")?;
    let index = include_str!("../../../../docs/RELEASES.md");
    let version = env!("CARGO_PKG_VERSION");
    let link = format!("[v{version}](releases/v{version}.md)");
    if index.contains(&link) {
        assert!(index.contains(&format!("| {link} | {date} |")), "{date}");
    } else {
        assert_eq!(date, "\"\"");
    }
    Ok(())
}

#[test]
fn redirected_help_and_suggestions_are_plain_and_keep_exit_codes() -> TestResult {
    let root = tempfile::tempdir()?;
    let plain = cli(root.path(), &["--no-color", "find", "--help"])?;
    assert!(plain.status.success());
    for (key, value) in [
        ("NO_COLOR", "1"),
        ("CLICOLOR", "0"),
        ("CLICOLOR", "1"),
        ("CLICOLOR_FORCE", "1"),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_codevetra"))
            .current_dir(root.path())
            .env(key, value)
            .args(["find", "--help"])
            .output()?;
        assert!(output.status.success());
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert!(!output.stdout.contains(&0x1b));
        assert_eq!(output.stdout, plain.stdout);
    }
    let mistake = cli(root.path(), &["find", "--project-pth", "."])?;
    assert_eq!(mistake.status.code(), Some(1));
    assert_eq!(mistake.stdout, [] as [u8; 0]);
    let diagnostic = String::from_utf8(mistake.stderr)?;
    assert!(diagnostic.contains("--project-path"), "{diagnostic}");
    assert!(!diagnostic.contains('\x1b'));
    Ok(())
}

#[test]
fn misplaced_search_values_suggest_the_correct_flag() -> TestResult {
    let root = tempfile::tempdir()?;
    for (flag, value, hint) in [
        ("--by", "fuzzy", "--by name --mode fuzzy"),
        ("--mode", "bm25", "--by bm25"),
    ] {
        let output = cli(root.path(), &["find", "entry", flag, value])?;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout, [] as [u8; 0]);
        let message = String::from_utf8(output.stderr)?;
        assert!(message.contains(hint), "{message}");
    }
    let context = cli(root.path(), &["context", "entry", "--mode", "bm25"])?;
    assert_eq!(context.status.code(), Some(1));
    assert!(!String::from_utf8(context.stderr)?.contains("--by bm25"));
    Ok(())
}

#[test]
fn shell_scripts_complete_the_word_at_the_cursor() -> TestResult {
    let root = tempfile::tempdir()?;
    for (shell, cursor) in [
        ("bash", "COMP_CWORD"),
        ("zsh", "CURRENT"),
        ("fish", "commandline -ct"),
        ("powershell", "$wordToComplete"),
    ] {
        let output = cli(root.path(), &["completions", shell])?;
        assert!(output.status.success());
        let script = String::from_utf8(output.stdout)?;
        assert!(script.contains(cursor), "{shell}");
        assert!(!script.contains("Invoke-Expression"));
    }
    let result = cli(
        root.path(),
        &["__complete", "--", "codevetra", "find", "--by", ""],
    )?;
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)?
            .lines()
            .any(|value| value == "bm25")
    );
    Ok(())
}

#[test]
fn completion_new_word_returns_values_after_a_space() -> TestResult {
    let root = tempfile::tempdir()?;
    let result = cli(
        root.path(),
        &["__complete", "--new-word", "--", "find", "--by"],
    )?;
    assert!(result.status.success());
    assert_eq!(result.stderr, [] as [u8; 0]);
    let values = String::from_utf8(result.stdout)?;
    assert_eq!(
        values.lines().collect::<Vec<_>>(),
        [
            "auto",
            "bm25",
            "build",
            "content",
            "env",
            "hybrid",
            "name",
            "path",
            "reference",
            "sql",
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn bash_completion_handles_split_equals_and_mid_line_values() -> TestResult {
    let root = tempfile::tempdir()?;
    let executable = std::path::Path::new(env!("CARGO_BIN_EXE_codevetra"));
    let output = std::process::Command::new("/bin/bash")
        .env(
            "PATH",
            executable.parent().ok_or("missing binary directory")?,
        )
        .current_dir(root.path())
        .args([
            "--noprofile",
            "--norc",
            "-c",
            r#"
set -e
codevetra completions bash > cli.bash
source ./cli.bash
COMP_WORDS=(codevetra find --by = hy --limit 1)
COMP_CWORD=4
_codevetra_completion
printf '%s\n' "${COMPREPLY[@]}"
COMP_WORDS=(codevetra serve --profile read --mcp)
COMP_CWORD=3
_codevetra_completion
printf '%s\n' "${COMPREPLY[@]}"
"#,
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout)?, "hybrid\nread-only\n");
    Ok(())
}
