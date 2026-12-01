//! A registered service's process identity authorizes a restart. Its build
//! identity determines whether the restart is needed or would be a downgrade.

use super::{
    OwnerClient, OwnerPeer, ProjectCommand, ProjectProcessInput, contract_number,
    newer_than_target, reported_version, run_project_json_before,
};
use crate::rocks_cli::service::{ManagedBinary, ManagedOwnerConflict};
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) struct ManagedTarget<'a> {
    executable: &'a Path,
    version: &'a str,
    pub(crate) contract: Option<u16>,
}

impl<'a> ManagedTarget<'a> {
    pub(crate) fn new(executable: &'a Path, version: &'a str) -> Self {
        let contract = if version == env!("CARGO_PKG_VERSION") {
            u16::try_from(codevetra_domain::GenerationDigestVersion::CURRENT.database_value()).ok()
        } else {
            None
        };
        Self {
            executable,
            version,
            contract,
        }
    }

    pub(crate) async fn inspect(
        self,
        client: OwnerClient,
        project: &Path,
        deadline: tokio::time::Instant,
    ) -> ManagedBinary {
        let peer = client.peer();
        let Ok(binary) = tokio::time::timeout_at(deadline, client.binary()).await else {
            return ManagedBinary::Unverified;
        };
        if let (Some(required), Some(binary)) = (self.contract, &binary) {
            return classify(
                peer,
                Some(binary.version.as_str()),
                Some(binary.contract),
                self.version,
                required,
            );
        }

        // Pre-probe owners expose their version in ordinary status. During a
        // release install the new CLI also supplies its own required contract.
        let Ok(status) = run_project_json_before(
            ProjectProcessInput {
                executable: self.executable,
                project_path: project,
                command: ProjectCommand::Status,
            },
            deadline,
        )
        .await
        else {
            return ManagedBinary::Unverified;
        };
        let cli = &status["client"];
        let Some(required) = contract_number(&cli["generationDigestVersion"]) else {
            return ManagedBinary::Unverified;
        };
        if self.contract.is_some_and(|target| target != required)
            || cli["version"].as_str() != Some(self.version)
            || serde_json::from_value::<OwnerPeer>(cli["owner"].clone()).ok() != Some(peer)
        {
            return ManagedBinary::Unverified;
        }
        let version = status["version"].as_str().and_then(reported_version);
        if binary
            .as_ref()
            .is_some_and(|identity| Some(identity.version.as_str()) != version)
        {
            return ManagedBinary::Unverified;
        }
        let published =
            contract_number(&status["project"]["snapshot"]["current"]["digest_version"]);
        let observed = if published.is_some_and(|contract| contract > required) {
            published
        } else {
            binary.map(|identity| identity.contract).or(published)
        };
        classify(peer, version, observed, self.version, required)
    }
}

fn classify(
    peer: OwnerPeer,
    version: Option<&str>,
    observed: Option<u16>,
    installed: &str,
    required: u16,
) -> ManagedBinary {
    if newer_than_target(version, observed, installed, required) {
        ManagedBinary::Newer(ManagedOwnerConflict {
            peer,
            version: version.map(str::to_owned),
            observed,
            required,
        })
    } else if version == Some(installed) && observed == Some(required) {
        ManagedBinary::Current(required)
    } else {
        ManagedBinary::NeedsUpgrade(required)
    }
}
