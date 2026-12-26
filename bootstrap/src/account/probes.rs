//! One race per install. Only public client metadata is requested here.
//! All identity reads, provisioning, and Apple requests run on the caller.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use isideload::anisette::{
    remote_v3::RemoteV3AnisetteProvider, AnisetteDataGenerator, AnisetteProvider,
};
use isideload::util::{fs_storage::FsStorage, storage::InMemoryStorage};
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};

use super::{host_of, no_server, ui, Result};

// A slow service in the field needed 14s. This limit runs concurrently for
// all candidates. A working one never waits for that deadline.
const PROBE_LIMIT: Duration = Duration::from_secs(16);
const PREFERENCE: Duration = Duration::from_millis(250);

type Checked = std::result::Result<RemoteV3AnisetteProvider, String>;

async fn check(server: &str) -> Checked {
    let provider = RemoteV3AnisetteProvider::new(server, Box::new(InMemoryStorage::new()), "0".into())
        .map_err(|_| "could not create anisette client".to_string())?;
    let info = provider.get_client_info().await.map_err(|e| {
        let text = crate::error_text::report_text(&e);
        format!("anisette client info: {}", super::failure_kind(&text))
    })?;
    if info.client_info.trim().is_empty() || info.user_agent.trim().is_empty() {
        return Err("anisette client info: empty response".into());
    }
    Ok(provider)
}

pub(super) struct Probes {
    servers: Vec<String>,
    pending: JoinSet<(usize, Checked)>,
    ready: Vec<(usize, RemoteV3AnisetteProvider)>,
    last_error: String,
    first: bool,
}

impl Probes {
    pub(super) fn start(servers: Vec<String>) -> Self {
        Self::with_limit(servers, PROBE_LIMIT)
    }

    fn with_limit(servers: Vec<String>, limit: Duration) -> Self {
        let mut pending = JoinSet::new();
        let deadline = Instant::now() + limit;
        for (rank, server) in servers.iter().cloned().enumerate() {
            pending.spawn(async move {
                let result = timeout_at(deadline, check(&server))
                    .await
                    .unwrap_or_else(|_| Err("anisette client info: timed out".into()));
                (rank, result)
            });
        }
        Self {
            servers,
            pending,
            ready: Vec::new(),
            last_error: String::new(),
            first: true,
        }
    }

    async fn collect_one(&mut self) {
        match self.pending.join_next().await {
            Some(Ok((rank, Ok(provider)))) => self.ready.push((rank, provider)),
            Some(Ok((rank, Err(error)))) => {
                self.last_error = error;
                ui::detail(&format!("{}: {}", host_of(&self.servers[rank]), self.last_error));
            }
            _ => self.last_error = "anisette client info: probe interrupted".into(),
        }
    }

    // Only a short grace for the last good / default server. Preserve
    // candidate order among those already available. Never restart the race.
    pub(super) async fn next(&mut self, storage: &Path) -> Result<(String, AnisetteDataGenerator)> {
        while self.ready.is_empty() && !self.pending.is_empty() {
            self.collect_one().await;
        }
        if self.ready.is_empty() {
            return Err(no_server(self.servers.len(), self.last_error.clone()));
        }
        if self.first {
            self.first = false;
            let until = Instant::now() + PREFERENCE;
            while !self.pending.is_empty() && !self.ready.iter().any(|(rank, _)| *rank == 0) {
                if timeout_at(until, self.collect_one()).await.is_err() {
                    break;
                }
            }
        }
        self.ready.sort_unstable_by_key(|(rank, _)| *rank);
        let (rank, provider) = self.ready.remove(0);
        let provider = provider.set_storage(Box::new(FsStorage::new(storage.to_owned())));
        let generator = AnisetteDataGenerator::new(Arc::new(RwLock::new(provider)));
        Ok((self.servers[rank].clone(), generator))
    }
}