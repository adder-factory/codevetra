use std::{collections::BTreeSet, env::VarError};

use super::{ProjectLlmConfigError, ProjectLlmTier};

const DISABLE_TIERS: &str = "CODEVETRA_DISABLE_TIERS";

#[derive(Default)]
pub(crate) struct DisabledTiers(BTreeSet<ProjectLlmTier>);

impl DisabledTiers {
    pub(crate) fn from_env() -> Result<Self, ProjectLlmConfigError> {
        match codevetra_config::product_var(DISABLE_TIERS) {
            Ok(raw) => Self::parse(&raw),
            Err(VarError::NotPresent) => Ok(Self::default()),
            Err(VarError::NotUnicode(_)) => Err(ProjectLlmConfigError::InvalidConfig),
        }
    }

    fn parse(raw: &str) -> Result<Self, ProjectLlmConfigError> {
        let mut disabled = Self::default();
        if raw.is_empty() {
            return Ok(disabled);
        }
        if raw.len() > 128 {
            return Err(ProjectLlmConfigError::InvalidConfig);
        }
        for word in raw.split(',') {
            let tier = match word.trim() {
                "embedding" | "embed" => ProjectLlmTier::Embedding,
                "summarize" | "chat" => ProjectLlmTier::Summarize,
                "local" => ProjectLlmTier::Local,
                "ask" => ProjectLlmTier::Ask,
                "classify" => ProjectLlmTier::Classify,
                "rerank" | "reranker" => ProjectLlmTier::Reranker,
                "decision" => ProjectLlmTier::Decision,
                _ => return Err(ProjectLlmConfigError::InvalidConfig),
            };
            disabled.0.insert(tier);
        }
        Ok(disabled)
    }

    pub(crate) fn contains(&self, tier: ProjectLlmTier) -> bool {
        self.0.contains(&tier)
    }
}

#[cfg(test)]
mod tests {
    use super::DisabledTiers;
    use std::{env, error::Error, fs, process::Command};

    use crate::{
        ChatSettings, EmbeddingSettings, JevSettings, ProjectLlmTier, RerankSettings,
        load_project_llm_tier,
    };

    #[test]
    fn malformed_host_override_fails_closed() {
        for invalid in ["decision,unknown", "ask,,rerank", &"x".repeat(129)] {
            assert!(DisabledTiers::parse(invalid).is_err());
        }
    }
    #[test]
    fn disabled_tiers_precede_credentials_environment_and_fallback() -> Result<(), Box<dyn Error>> {
        const TEST_NAME: &str = concat!(
            module_path!(),
            "::disabled_tiers_precede_credentials_environment_and_fallback"
        );
        const CHILD: &str = "CODEVETRA_TEST_DISABLED_TIERS_CHILD";
        if env::var_os(CHILD).is_none() {
            let result = Command::new(env::current_exe()?)
                .arg("--exact")
                .arg(
                    TEST_NAME
                        .strip_prefix("codevetra_llm::")
                        .ok_or("unexpected unit test namespace")?,
                )
                .arg("--nocapture")
                .env(CHILD, "1")
                .env(
                    "CODEVETRA_DISABLE_TIERS",
                    "decision,rerank,summarize,ask,embedding",
                )
                .env("CODEVETRA_EMBEDDING_ENDPOINT", "invalid")
                .env("CODEVETRA_CHAT_ENDPOINT", "invalid")
                .output()?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join(".codevetra"))?;
        let config = r#"{"llm":{"decisionLlm":{"provider":"typesafe","apiKeyCommand":{}},"rerankerLlm":{},"summarizeLlm":{},"localLlm":{"provider":"openai-compat","endpoint":"https://example.org/v1","model":"local"}}}"#;
        let file = root.path().join(".codevetra/config.json");
        fs::write(&file, config)?;
        assert!(JevSettings::try_from_project(root.path())?.is_none());
        assert!(RerankSettings::try_from_project(root.path())?.is_none());
        assert!(EmbeddingSettings::try_from_project(root.path())?.is_none());
        assert!(ChatSettings::try_from_project(root.path(), ProjectLlmTier::Ask)?.is_none());
        assert!(load_project_llm_tier(root.path(), ProjectLlmTier::Classify)?.is_none());
        assert!(load_project_llm_tier(root.path(), ProjectLlmTier::Local)?.is_some());
        assert_eq!(fs::read_to_string(file)?, config);
        Ok(())
    }
}
