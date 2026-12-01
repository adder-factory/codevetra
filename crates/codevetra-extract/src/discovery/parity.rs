//! Differential coverage against the public walker and admission contract of v4.0.12.
use super::{
    DiscoveredSource, DiscoveryLimits, SourceDiscoveryError, SourceDiscoveryOptions,
    SourceExclusionEvidence,
};
use crate::{DiscoveryPolicy, NestedRepositoryPolicy, QueryDiscovery, SourceRoot};
use std::{
    error::Error,
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

mod reference;
mod rescues;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type Outcome = Result<(Vec<DiscoveredSource>, SourceExclusionEvidence), SourceDiscoveryError>;
const TRACKED: &[&str] = &["generated/tracked.rs", "omit.rs", "tracked.rs"];
const SEED: u64 = 0x61f3_4e52_8dba_701c;
const RANDOM_TREES: usize = 256;

struct Case {
    label: String,
    source: SourceRoot,
}

fn write(root: &Path, name: &str, contents: &[u8]) -> TestResult {
    let path = root.join(name);
    fs::create_dir_all(path.parent().ok_or("fixture has no parent")?)?;
    fs::write(path, contents)?;
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> TestResult {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()?;
    if !status.success() {
        return Err("fixture Git command failed".into());
    }
    Ok(())
}

// Git only mutates fixture indexes during setup. Copy two complete tiny
// repositories so the generator does not launch git init/add per tree.
fn repo_template(directory: &Path, files: &[&str]) -> TestResult {
    fs::create_dir_all(directory)?;
    git(directory, &["init", "--quiet", "--template="])?;
    for name in files {
        write(directory, name, format!("// {name}\n").as_bytes())?;
    }
    let mut add = vec!["add", "--force", "--"];
    add.extend_from_slice(files);
    git(directory, &add)
}

fn copy_repository(source: &Path, target: &Path) -> TestResult {
    fs::create_dir(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let dest = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_repository(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn template(root: &Path, repo: bool, nested: bool, templates: &Path) -> TestResult {
    for name in [
        "keep.rs",
        "before.rs",
        "after.rs",
        "tracked.rs",
        "omit.rs",
        ".hidden.rs",
        "plain.txt",
        "branch/deep/keep.rs",
        "branch/deep/drop.rs",
        "branch/leaf.rs",
        "other/deep/keep.rs",
        "engine/deep/keep.rs",
        "engine/tracked.rs",
        "engine/omit.rs",
        "generated/keep.rs",
        "generated/tracked.rs",
    ] {
        write(root, name, format!("// {name}\n").as_bytes())?;
    }
    if repo {
        copy_repository(&templates.join("root/.git"), &root.join(".git"))?;
    }
    if nested {
        copy_repository(&templates.join("engine/.git"), &root.join("engine/.git"))?;
    }
    Ok(())
}

fn policy(negate: bool, submodules: bool, embedded: bool) -> TestResult<DiscoveryPolicy> {
    let mut excludes = vec![
        "generated/**".to_owned(),
        "omit.rs".to_owned(),
        "**/omit.rs".to_owned(),
    ];
    if negate {
        excludes.push("!generated/keep.rs".to_owned());
    }
    Ok(DiscoveryPolicy::new(
        &excludes,
        NestedRepositoryPolicy::new(submodules, embedded),
    )?)
}

type RuleFiles = &'static [(&'static str, &'static [u8])];
type MatrixRow = (&'static str, RuleFiles);

const REPOSITORY_RULES: RuleFiles = &[
    (".gitignore", b"engine/\nkeep.rs\n"),
    ("engine/.gitignore", b"tracked.rs\n!deep/keep.rs\n"),
    ("engine/.git/info/exclude", b"omit.rs\n"),
];

// "../" in this fixed table denotes the fixture's own parent directory.
const MATRIX: &[MatrixRow] = &[
    ("evidence", &[]),
    ("directory-whitelists", &[
        (".gitignore", b"branch/\nother/\n"),
        (".codevetraignore", b"!branch/\n"),
        ("branch/.ignore", b"deep/\n"),
        ("branch/.cartographignore", b"!deep/\n"),
        ("branch/deep/.gitignore", b"drop.rs\n"),
    ]),
    ("git-negations", &[(".gitignore", b"branch/*\n!branch/deep/\nbranch/deep/*\n!branch/deep/keep.rs\nother/\n!other/deep/keep.rs\n")]),
    ("ignore-precedence", &[
        (".gitignore", b"before.rs\n!after.rs\n!keep.rs\n"),
        (".ignore", b"!before.rs\nafter.rs\nkeep.rs\n"),
        (".cartographignore", b"before.rs\n"),
        (".codevetraignore", b"!keep.rs\n"),
    ]),
    ("repository-excludes", &[
        (".git/info/exclude", b"after.rs\ntracked.rs\nother/\n"),
        (".gitignore", b"!after.rs\n"),
    ]),
    ("inherited", &[
        ("../.ignore", b"before.rs\n"),
        ("../.codevetraignore", b"after.rs\n"),
        (".ignore", b"!before.rs\n"),
    ]),
    ("nested-git", REPOSITORY_RULES),
    ("multiple-git-boundaries", REPOSITORY_RULES),
    ("disabled-embedded", REPOSITORY_RULES),
    ("submodule", REPOSITORY_RULES),
    ("malformed-root", &[
        (".ignore", b"before.rs\nbroken\\\nafter.rs\n"),
        ("branch/.codevetraignore", b"leaf.rs\nbroken\\\ndrop.rs\n"),
    ]),
    ("partial-utf8", &[
        (".cartographignore", b"\xef\xbb\xbfbefore.rs\r\n\xff\r\nafter.rs\n"),
        (".codevetraignore", b"unused.rs\n"),
        ("branch/.ignore", b"leaf.rs\n\xfe\ndrop.rs\n"),
    ]),
    ("controlling-utf8", &[("branch/.codevetraignore", b"keep.rs\n\xff\ndrop.rs\n")]),
    ("inherited-invalid-glob", &[("../.cartographignore", b"before.rs\nbroken\\\nafter.rs\n")]),
    ("inherited-single-utf8", &[("../.cartographignore", b"before.rs\n\xff\nafter.rs\n")]),
    ("inherited-two-utf8", &[("../.codevetraignore", b"before.rs\n\xff\n\xfe\nafter.rs\n")]),
    ("inherited-two-files-single-utf8", &[
        ("../.cartographignore", b"before.rs\n\xff\nafter.rs\n"),
        ("../.codevetraignore", b"tracked.rs\n\xfe\nunused.rs\n"),
    ]),
    ("tree-markers", &[("branch/.cartographignore", b"# tree\n"), ("engine/.codevetraignore", b"")]),
    ("configured-negation", &[]),
    #[cfg(unix)]
    ("symlinks", &[]),
    #[cfg(unix)]
    ("normalization", &[(r"branch\leaf.rs", b"short")]),
    ("file-size", &[]),
    ("global-excludes", &[("global-hidden.rs", b"fn hidden() {}\n")]),
    ("enclosing-repository", &[(".gitignore", b"parent-tracked.rs\n"), ("parent-tracked.rs", b"fn tracked() {}")]),
    #[cfg(unix)]
    ("tracked-normalized-marker", &[("excluded/.codevetraignore", b""), (".ignore", b"*.rs\n"), (r"excluded\leaf.rs", b"fn tracked() {}")]),
];

fn fixed(batch: &Path, templates: &Path, (label, files): MatrixRow) -> TestResult<Case> {
    let root = batch.join(label).join("project");
    let nested = matches!(
        label,
        "nested-git" | "multiple-git-boundaries" | "disabled-embedded" | "submodule"
    );
    let submodule = label == "submodule";
    template(&root, label != "enclosing-repository", nested, templates)?;
    for &(path, contents) in files {
        if let Some(name) = path.strip_prefix("../") {
            write(&batch.join(label), name, contents)?;
        } else {
            write(&root, path, contents)?;
        }
    }
    if label == "enclosing-repository" {
        let parent = batch.join(label);
        git(&parent, &["init", "--quiet", "--template="])?;
        git(
            &parent,
            &["add", "--force", "--", "project/parent-tracked.rs"],
        )?;
    }
    #[cfg(unix)]
    if label == "tracked-normalized-marker" {
        git(
            &root,
            &[
                "--literal-pathspecs",
                "add",
                "--force",
                "--",
                r"excluded\leaf.rs",
            ],
        )?;
    }
    if label == "multiple-git-boundaries" {
        for prefix in ["engine/components/core", "other/module"] {
            let nested = root.join(prefix);
            write(&nested, "tracked.rs", b"fn tracked() {}")?;
            copy_repository(&templates.join("engine/.git"), &nested.join(".git"))?;
        }
        write(
            &root,
            ".gitmodules",
            b"[submodule \"core\"]\npath = engine/components/core\n",
        )?;
        write(&root, "engine/.ignore", b"components/\n")?;
    }
    if submodule {
        write(
            &root,
            ".gitmodules",
            b"[submodule \"engine\"]\npath = engine\n",
        )?;
    }
    #[cfg(unix)]
    if label == "symlinks" {
        symlinks(&root)?;
    }
    if label == "file-size" {
        fs::File::create(root.join("large.rs"))?.set_len(32 * 1_048_576 + 1)?;
    }
    let policy = policy(
        label == "configured-negation",
        true,
        label != "disabled-embedded",
    )?;
    Ok(Case {
        label: label.to_owned(),
        source: SourceRoot::open_with_policy(&root, policy)?,
    })
}

#[cfg(unix)]
fn symlinks(root: &Path) -> TestResult {
    use std::os::unix::fs::symlink;
    write(root, "patterns", b"after.rs\n")?;
    symlink("patterns", root.join(".codevetraignore"))?;
    symlink("keep.rs", root.join("alias.rs"))?;
    symlink("branch", root.join("linked"))?;
    symlink("missing", root.join("dangling.rs"))?;
    Ok(())
}

// Fixed-width LCG with an independently printed per-tree seed for replay.
struct Generator(u64);
impl Generator {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn pick(&mut self, upper: usize) -> usize {
        usize::try_from(self.next() >> 32)
            .unwrap_or_else(|_| panic!("generator word exceeded usize"))
            % upper
    }

    fn rule(&mut self, malformed: bool) -> &'static [u8] {
        let index = self.pick(VALID_PATTERNS.len() + usize::from(malformed));
        VALID_PATTERNS.get(index).copied().unwrap_or(b"broken\\")
    }
}

const VALID_PATTERNS: &[&[u8]] = &[
    b"keep.rs",
    b"!keep.rs",
    b"/branch/",
    b"!branch/",
    b"deep/",
    b"!deep/",
    b"branch/*",
    b"!branch/deep/",
    b"**/drop.rs",
    b"!*/",
    b"*.rs",
    b"!*.rs",
    b"tracked.rs",
    b"!tracked.rs",
    b"omit.rs",
    b"generated/",
    b"!generated/",
    b".hidden.rs",
    b"after.rs",
    b"!after.rs",
    b"engine/",
    b"!engine/",
    b"# comment",
    b"\\#literal",
    b"\\!literal",
    b"trailing\\ ",
];

fn random_case(batch: &Path, templates: &Path, index: usize, seed: u64) -> TestResult<Case> {
    let mut rng = Generator(seed);
    let rescue = rescues::Rescue::for_index(index);
    let label = format!("generated-{index:03}-{seed:016x}");
    let parent = batch.join(&label);
    let root = parent.join("project");
    let repo = rng.pick(4) != 0;
    let nested = rng.pick(4) == 0;
    let submodule = nested && rng.pick(2) == 0;
    template(&root, repo, nested, templates)?;
    if nested && rng.pick(3) == 0 {
        let second = root.join("other/deep");
        write(&second, "tracked.rs", b"fn tracked() {}")?;
        copy_repository(&templates.join("engine/.git"), &second.join(".git"))?;
    }
    if submodule {
        write(
            &root,
            ".gitmodules",
            b"[submodule \"engine\"]\npath = engine\n",
        )?;
    }
    for i in 0..=rng.pick(5) {
        let dir = ["branch", "other", "engine", "generated"][rng.pick(4)];
        let sub = ["more", "deep", "deep/inner", "left/right"][rng.pick(4)];
        write(
            &root,
            &format!("{dir}/{sub}/item_{i}.rs"),
            b"fn item() {}\n",
        )?;
    }
    let links = rng.pick(8);
    #[cfg(unix)]
    if links == 0 {
        symlinks(&root)?;
    }
    if links == 1 {
        write(&root, ".cartographignore", b"!branch/\n")?;
    }
    write_random_rules(&root, &parent, &mut rng, repo, rescue.is_some())?;
    if let Some(rescue) = rescue {
        rescue.install(&root)?;
    }
    let policy = policy(rng.pick(3) == 0, rng.pick(3) != 0, rng.pick(3) != 0)?;
    Ok(Case {
        label,
        source: SourceRoot::open_with_policy(&root, policy)?,
    })
}

// Malformed ancestor rules deliberately stop some unrestricted walks. The
// scheduled rescues use valid rules so every such tree yields an admitted set.
fn write_random_rules(
    root: &Path,
    parent: &Path,
    rng: &mut Generator,
    repo: bool,
    rescue: bool,
) -> TestResult {
    for dir in [
        "",
        "branch",
        "branch/deep",
        "other",
        "engine",
        "engine/deep",
    ] {
        let at = root.join(dir);
        for name in [
            ".ignore",
            ".gitignore",
            ".cartographignore",
            ".codevetraignore",
        ] {
            if rng.pick(4) != 0
                || (rescue
                    && dir.is_empty()
                    && matches!(name, ".cartographignore" | ".codevetraignore"))
            {
                continue;
            }
            write(&at, name, &random_rule_bytes(rng, rescue))?;
        }
    }
    if repo {
        write(root, ".git/info/exclude", rng.rule(!rescue))?;
    }
    if rng.pick(2) == 0 {
        write(
            parent,
            [".ignore", ".codevetraignore"][rng.pick(2)],
            rng.rule(!rescue),
        )?;
    }
    Ok(())
}

fn random_rule_bytes(rng: &mut Generator, rescue: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for _ in 0..=rng.pick(5) {
        bytes.extend_from_slice(rng.rule(!rescue));
        bytes.extend_from_slice(if rng.pick(3) == 0 { b"\r\n" } else { b"\n" });
        if rng.pick(36) == 0 && !rescue {
            bytes.extend_from_slice(b"\xff\n");
        }
    }
    bytes
}

// The intentional admission change has its own release comparison. Keep it
// out of the normal parity assertions and never feed arbitrary input to the oracle.
fn oversized_exception(batch: &Path, templates: &Path) -> TestResult {
    let case = fixed(batch, templates, MATRIX[0])?;
    let root = case.source.canonical_path();
    let limits = DiscoveryLimits::new(256, 524_288)?;
    let canonical = root.join(".codevetraignore");
    let legacy = root.join(".cartographignore");
    fs::write(&canonical, "unused.rs\n")?;
    let mut content = vec![b'#'; 1_048_576];
    content.extend_from_slice(b"\nafter.rs\n");
    fs::write(&legacy, content)?;
    let previous = reference::discover(&case, limits)?.0;
    assert!(previous.iter().any(|f| f.path().as_str() == "before.rs"));
    assert!(!previous.iter().any(|f| f.path().as_str() == "after.rs"));
    let error = case
        .source
        .discover(limits)
        .err()
        .ok_or("oversized shadowed marker admitted")?;
    assert!(error.to_string().contains(".cartographignore"));
    fs::remove_file(&canonical)?;
    let previous = reference::discover(&case, limits)?.0;
    assert_eq!(previous, [] as [DiscoveredSource; 0]);
    let error = case
        .source
        .discover(limits)
        .err()
        .ok_or("oversized controlling marker was silently pruned")?;
    assert!(error.to_string().contains("1 MiB"));
    Ok(())
}

fn compare(case: &Case, limits: DiscoveryLimits) -> TestResult<Outcome> {
    let expected = reference::discover(case, limits);
    let full = case
        .source
        .discover_with_evidence(SourceDiscoveryOptions::new(limits, || false));
    assert_eq!(full, expected, "{} full sorted walk", case.label);
    let query = QueryDiscovery::new(case.source.clone(), limits);
    let opening = query.observe(|| false);
    let got = opening
        .as_ref()
        .map(|(files, evidence, _, _)| (files.clone(), evidence.clone()))
        .map_err(Clone::clone);
    assert_eq!(got, expected, "{} query opening", case.label);
    if let Ok((_, _, next, witness)) = opening {
        let (warm_files, warm_evidence, warm) = next.discover(|| false)?;
        #[cfg(unix)]
        assert_eq!(
            warm.reads, 0,
            "{} should reuse every settled listing",
            case.label
        );
        assert_eq!(
            Ok((warm_files, warm_evidence)),
            expected,
            "{} warm discovery",
            case.label
        );
        let verified = warm
            .verify(&witness, || false)
            .map(|(files, evidence, checked)| {
                if cfg!(unix) {
                    assert_eq!(checked.reads, 0, "{} closing listing reads", case.label);
                }
                (files, evidence)
            });
        assert_eq!(verified, expected, "{} query closing", case.label);
    }
    Ok(expected)
}

fn check_fixed(case: &Case, limits: DiscoveryLimits) -> TestResult {
    let expected = compare(case, limits)?;
    if limits.max_files() == 1 || limits.max_retained_path_bytes() == 32 {
        assert_eq!(expected, Err(SourceDiscoveryError::Limit));
    } else if case.label == "procfs-controlling-marker" {
        assert!(
            !expected?
                .0
                .iter()
                .any(|row| row.path().as_str().starts_with("branch/"))
        );
    } else if case.label == "enclosing-repository" {
        assert!(
            expected?
                .0
                .iter()
                .any(|row| row.path().as_str() == "parent-tracked.rs")
        );
    } else if case.label == "tracked-normalized-marker" {
        assert!(
            !expected?
                .0
                .iter()
                .any(|row| row.path().as_str() == "excluded/leaf.rs")
        );
    } else if case.label == "file-size" {
        assert!(expected?.0.iter().any(
            |file| file.path().as_str() == "large.rs" && file.byte_size() == 32 * 1_048_576 + 1
        ));
    } else if case.label == "global-excludes" {
        assert!(
            !expected?
                .0
                .iter()
                .any(|file| file.path().as_str() == "global-hidden.rs")
        );
    } else if matches!(
        case.label.as_str(),
        "inherited-two-utf8" | "inherited-invalid-glob"
    ) {
        assert_eq!(expected, Err(SourceDiscoveryError::Walk));
    } else if case.label == "evidence"
        && limits.max_files() > 1
        && limits.max_retained_path_bytes() > 1024
    {
        let (_, evidence) = expected?;
        assert_eq!(
            (evidence.excluded_trees(), evidence.excluded_paths()),
            (1, 2)
        );
    } else if matches!(
        case.label.as_str(),
        "partial-utf8" | "inherited-single-utf8" | "inherited-two-files-single-utf8"
    ) {
        let (rows, _) = expected?;
        assert!(rows.iter().any(|r| r.path().as_str() == "keep.rs"));
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r.path().as_str(), "before.rs" | "after.rs"))
        );
    }
    Ok(())
}

const CHILD: &str = "CODEVETRA_DISCOVERY_ORACLE_CHILD";

fn run_in_isolated_git_environment() -> TestResult {
    let home = tempfile::tempdir()?;
    let receipt = home.path().join("complete");
    let config = home.path().join("gitconfig");
    // A relative excludesFile resolves from the child working directory
    // even when the temporary volume's absolute path contains spaces.
    fs::write(home.path().join("global-rules"), "global-hidden.rs\n")?;
    fs::write(&config, "[core]\nexcludesFile = global-rules\n")?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "discovery::parity::v4012_walker_matches_full_warm_and_closing_discovery",
            "--nocapture",
        ])
        .current_dir(home.path())
        .env(CHILD, "1")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", home.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CONFIG_COUNT")
        .spawn()?;
    let mut child = std::mem::DropGuard::new(child, |mut child| {
        let _ = child.kill();
        let _ = child.wait();
    });
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait()?.is_some() {
            let status = std::mem::DropGuard::dismiss(child).wait()?;
            assert!(
                status.success(),
                "differential subprocess failed, seed={SEED:#018x}"
            );
            assert_eq!(fs::read_to_string(&receipt)?, RANDOM_TREES.to_string());
            return Ok(());
        }
        if Instant::now() >= until {
            return Err("differential subprocess timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn v4012_walker_matches_full_warm_and_closing_discovery() -> TestResult {
    if std::env::var_os(CHILD).is_none() {
        return run_in_isolated_git_environment();
    }
    println!(
        "discovery oracle seed={SEED:#018x}, fixed={}, generated={RANDOM_TREES}",
        MATRIX.len()
    );
    let batch = tempfile::tempdir_in(std::env::current_dir()?)?;
    let templates = tempfile::tempdir_in(std::env::current_dir()?)?;
    repo_template(&templates.path().join("root"), TRACKED)?;
    repo_template(&templates.path().join("engine"), &["tracked.rs"])?;
    let mut cases = MATRIX
        .iter()
        .map(|&row| fixed(batch.path(), templates.path(), row))
        .collect::<TestResult<Vec<_>>>()?;
    #[cfg(target_os = "linux")]
    {
        use std::io::Read as _;
        let virtual_file = Path::new("/proc/sys/kernel/ostype");
        if fs::metadata(virtual_file).is_ok_and(|meta| meta.is_file() && meta.len() == 0)
            && fs::File::open(virtual_file)
                .is_ok_and(|mut file| file.read(&mut [0]).ok() == Some(1))
        {
            let case = fixed(
                batch.path(),
                templates.path(),
                ("procfs-controlling-marker", &[]),
            )?;
            std::os::unix::fs::symlink(
                virtual_file,
                case.source.canonical_path().join("branch/.codevetraignore"),
            )?;
            cases.push(case);
            println!("included zero-length, nonempty procfs controlling marker");
        }
    }
    let fixed_count = cases.len();
    let mut seeds = Generator(SEED);
    for index in 0..RANDOM_TREES {
        cases.push(random_case(
            batch.path(),
            templates.path(),
            index,
            seeds.next(),
        )?);
    }
    #[cfg(unix)]
    super::test_settle::settled_directories(batch.path())?;
    let limits = DiscoveryLimits::new(256, 524_288)?;
    let (fixed, generated) = cases.split_at(fixed_count);
    for case in fixed {
        check_fixed(case, limits)?;
    }
    let mut coverage = rescues::Coverage::default();
    for (index, case) in generated.iter().enumerate() {
        coverage.record(index, case, limits, compare(case, limits)?)?;
    }
    coverage.verify();
    check_fixed(&cases[0], DiscoveryLimits::new(1, 524_288)?)?;
    check_fixed(&cases[0], DiscoveryLimits::new(256, 32)?)?;
    let exceptions = tempfile::tempdir_in(std::env::current_dir()?)?;
    oversized_exception(exceptions.path(), templates.path())?;
    fs::write(
        std::env::current_dir()?.join("complete"),
        RANDOM_TREES.to_string(),
    )?;
    Ok(())
}
