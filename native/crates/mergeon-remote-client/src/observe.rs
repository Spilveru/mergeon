//! `ObserveSource` implementation backed by a paired [`RemoteHostClient`].

use anyhow::Result;
use mergeon_git_query::{DiffOptions, DiffPayload, FileChange};
use mergeon_observe::{
    NetBranchDiff, ObserveConnectionState, ObserveDiffTarget, ObserveSnapshot, ObserveSource,
    ObserveSourceKind, WorkingTreeSnapshot,
};
use mergeon_remote_protocol::SseEnvelope;

use crate::client::RemoteHostClient;
use crate::sse::EventSubscription;

/// Read-only [`ObserveSource`] wrapping a [`RemoteHostClient`] and target `repo_id`.
#[derive(Debug, Clone)]
pub struct RemoteObserveSource {
    client: RemoteHostClient,
    repo_id: String,
}

impl RemoteObserveSource {
    /// Creates a new remote observation source for `repo_id` on `client`.
    pub fn new(client: RemoteHostClient, repo_id: impl Into<String>) -> Self {
        Self {
            client,
            repo_id: repo_id.into(),
        }
    }

    /// Returns the underlying [`RemoteHostClient`].
    pub fn client(&self) -> &RemoteHostClient {
        &self.client
    }

    /// Returns the remote opaque `repo_id`.
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// Subscribes to live SSE updates for this observed remote repository.
    pub fn subscribe_events<FE, FS>(&self, on_event: FE, on_state: FS) -> EventSubscription
    where
        FE: FnMut(SseEnvelope) + Send + 'static,
        FS: FnMut(ObserveConnectionState) + Send + 'static,
    {
        self.client
            .subscribe_events(&self.repo_id, on_event, on_state)
    }
}

impl ObserveSource for RemoteObserveSource {
    fn source_kind(&self) -> ObserveSourceKind {
        let creds = self.client.credentials();
        ObserveSourceKind::Remote {
            host_id: creds.host_id,
            host_label: creds.label,
        }
    }

    fn snapshot(&self, commit_limit: u32) -> Result<ObserveSnapshot> {
        self.client.snapshot(&self.repo_id, commit_limit)
    }

    fn commit_files(&self, commit_hash: &str) -> Result<Vec<FileChange>> {
        self.client.commit_files(&self.repo_id, commit_hash)
    }

    fn file_diff(&self, target: &ObserveDiffTarget, options: &DiffOptions) -> Result<DiffPayload> {
        self.client.file_diff(&self.repo_id, target, options)
    }

    fn worktree_working_tree(&self, worktree: &str) -> Result<WorkingTreeSnapshot> {
        self.client.worktree_working_tree(&self.repo_id, worktree)
    }

    fn branch_net_diff(
        &self,
        base_ref: Option<&str>,
        worktree: Option<&str>,
    ) -> Result<NetBranchDiff> {
        self.client
            .branch_net_diff(&self.repo_id, base_ref, worktree)
    }
}
