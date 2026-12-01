//! Count effective directory rescues and file-set changes in the seeded corpus.
use super::{
    Case, DiscoveredSource, DiscoveryLimits, Outcome, RANDOM_TREES, TestResult, reference,
};
use std::{fs::OpenOptions, io::Write as _, path::Path};

pub(super) struct Rescue {
    outer: &'static str,
    inner: Option<&'static str>,
}

impl Rescue {
    pub(super) fn for_index(index: usize) -> Option<Self> {
        let outer = ["branch", "other"][index / 4 % 2];
        match index % 4 {
            0 => Some(Self { outer, inner: None }),
            1 => Some(Self {
                outer,
                inner: Some(["service", "module"][index / 8 % 2]),
            }),
            _ => None,
        }
    }

    fn directory(&self) -> String {
        self.inner.map_or_else(
            || self.outer.to_owned(),
            |inner| format!("{}/{inner}", self.outer),
        )
    }

    pub(super) fn install(&self, root: &Path) -> TestResult {
        let outer = root.join(self.outer);
        append_standard_rule(root, &format!("/{}/", self.outer))?;
        super::write(
            root,
            ".codevetraignore",
            format!("!/{}/\n", self.outer).as_bytes(),
        )?;
        let custom = if let Some(inner) = self.inner {
            append_standard_rule(&outer, &format!("/{inner}/"))?;
            format!("!/{inner}/\nprivate.ts\n")
        } else {
            "private.ts\n".to_owned()
        };
        super::write(&outer, ".codevetraignore", custom.as_bytes())?;
        let target = root.join(self.directory());
        for file in ["public.ts", "private.ts"] {
            super::write(&target, file, b"export const value = 1;\n")?;
        }
        // Other generated standard rules still apply. The selected source
        // needs a standard decision inside the directory rescued by CodeVetra.
        append_standard_rule(&target, "!public.ts")
    }

    fn effective(
        &self,
        root: &Path,
        admitted: &[DiscoveredSource],
        plain: &[DiscoveredSource],
    ) -> TestResult<bool> {
        let target = self.directory();
        let public = format!("{target}/public.ts");
        let private = format!("{target}/private.ts");
        let has = |rows: &[DiscoveredSource], path: &str| {
            rows.iter().any(|row| row.path().as_str() == path)
        };
        if !has(admitted, &public)
            || has(admitted, &private)
            || !has(plain, &public)
            || !has(plain, &private)
        {
            return Ok(false);
        }
        if !standard_prunes(root, self.outer)? {
            return Ok(false);
        }
        match self.inner {
            Some(inner) => standard_prunes(&root.join(self.outer), inner),
            None => Ok(true),
        }
    }
}

fn append_standard_rule(directory: &Path, rule: &str) -> TestResult {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(".ignore"))?;
    writeln!(file, "\n{rule}")?;
    Ok(())
}

// Probe each boundary from its immediate parent, without custom whitelists.
// The outer exclusion cannot satisfy the check for the inner one.
fn standard_prunes(parent: &Path, name: &str) -> TestResult<bool> {
    let mut matcher = ignore::WalkBuilder::new(parent)
        .standard_filters(true)
        .hidden(false)
        .follow_links(false)
        .build_matchers()
        .pop()
        .ok_or("missing standard matcher")?;
    Ok(matcher.matched(name, true).is_ignore())
}

#[derive(Default)]
pub(super) struct Coverage {
    single: usize,
    nested: usize,
    different: usize,
}

impl Coverage {
    pub(super) fn record(
        &mut self,
        index: usize,
        case: &Case,
        limits: DiscoveryLimits,
        expected: Outcome,
    ) -> TestResult {
        // A traversal error supplies no admitted set to compare.
        let Ok((admitted, _)) = expected else {
            return Ok(());
        };
        let (plain, _) = reference::without_ignore_files(case, limits)?;
        if !admitted
            .iter()
            .map(DiscoveredSource::path)
            .eq(plain.iter().map(DiscoveredSource::path))
        {
            self.different += 1;
        }
        if let Some(rescue) = Rescue::for_index(index)
            && rescue.effective(case.source.canonical_path(), &admitted, &plain)?
        {
            if rescue.inner.is_some() {
                self.nested += 1;
            } else {
                self.single += 1;
            }
        }
        Ok(())
    }

    pub(super) fn verify(&self) {
        println!(
            "generated tree coverage: single rescues={}, nested rescues={}, admitted sets differing from ignore-free={}/{}",
            self.single, self.nested, self.different, RANDOM_TREES
        );
        assert_eq!(
            (self.single, self.nested),
            (RANDOM_TREES / 4, RANDOM_TREES / 4)
        );
        // The two rescue groups plus at least half of the unforced group.
        assert!(self.different >= RANDOM_TREES * 3 / 4);
    }
}
