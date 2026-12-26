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

use super::{directory, host_of, no_server, ui, Result};

// Each public request gets its own clock, including late directory entries.
// The first usable provider can still start while other requests are pending.
const PROBE_LIMIT: Duration = Duration::from_secs(30);
const TIMED_OUT: &str = "anisette client info: timed out";
const DEFAULT_GRACE: Duration = Duration::from_millis(250);
const RETURNING_GRACE: Duration = Duration::from_secs(2);

type Checked = std::result::Result<RemoteV3AnisetteProvider, String>;

async fn check(server: &str, community: bool) -> Checked {
    let provider = RemoteV3AnisetteProvider::new(server, Box::new(InMemoryStorage::new()), "0".into())
        .map_err(|_| "could not create anisette client".to_string())?;
    if community {
        let (client, advertised) = directory::metadata(server).await
            .map_err(|reason| format!("anisette client info: {reason}"))?;
        return Ok(provider.with_public_info(client, advertised));
    }
    let info = provider.get_client_info().await.map_err(|e| {
        let text = crate::error_text::report_text(&e);
        let reason = super::failure_kind(&text);
        if reason == "timeout" {
            return TIMED_OUT.to_owned();
        }
        format!("anisette client info: {reason}")
    })?;
    if info.client_info.trim().is_empty() || info.user_agent.trim().is_empty() {
        return Err("anisette client info: empty response".into());
    }
    Ok(provider)
}

// A slow header or saved-session check must not use up the time available
// to launch newly discovered probes. Poll only this one account operation.
pub(super) async fn during<T>(probes: &mut Probes, work: impl std::future::Future<Output = T>) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result = &mut work => return result,
            () = probes.collect_one(), if !probes.pending.is_empty() => {}
        }
    }
}

// Keep listening for the directory and late probes during the initial
// exchange. A password request irrevocably ends failover and its timeout.
pub(super) async fn initial<T, F>(
    probes: &mut Probes, login: impl FnOnce(super::PromptStarted) -> F,
) -> Result<super::LoginStep<T>>
where
    F: std::future::Future<Output = Result<T>>,
{
    initial_with_limit(probes, login, Duration::from_secs(35)).await
}

pub(super) async fn initial_with_limit<T, F>(
    probes: &mut Probes, login: impl FnOnce(super::PromptStarted) -> F, limit: Duration,
) -> Result<super::LoginStep<T>>
where
    F: std::future::Future<Output = Result<T>>,
{
    let (signal, mut started) = tokio::sync::oneshot::channel();
    let task = login(Box::new(move || { let _ = signal.send(()); }));
    tokio::pin!(task);
    tokio::select! {
        biased;
        result = during(probes, &mut task) => super::login_step(result, started.try_recv().is_ok()),
        Ok(()) = &mut started => {
            probes.pending.abort_all();
            probes.ready.clear();
            task.await.map(super::LoginStep::Opened)
        }
        _ = tokio::time::sleep(limit) => Ok(super::LoginStep::Retry("initial login: timed out".into())),
    }
}

enum Update {
    Directory(Vec<String>),
    Checked(usize, Box<Checked>, bool),
}

async fn check_once(server: &str, community: bool, limit: Duration) -> Checked {
    timeout_at(Instant::now() + limit, check(server, community))
        .await
        .unwrap_or_else(|_| Err(TIMED_OUT.to_owned()))
}

// Retry only the public metadata GET. A provider is queued at most once.
// The same validation and network restrictions apply to both requests.
pub(super) async fn probe(server: &str, community: bool, limit: Duration) -> (Checked, bool) {
    let first = check_once(server, community, limit).await;
    if !matches!(&first, Err(message) if message == TIMED_OUT) {
        return (first, false);
    }
    tracing::info!("Anisette: {} metadata timed out, retrying once", host_of(server));
    (check_once(server, community, limit).await, true)
}

pub(super) struct Probes {
    servers: Vec<String>,
    pending: JoinSet<Update>,
    ready: Vec<(usize, RemoteV3AnisetteProvider)>,
    retried: usize,
    recovered: usize,
    timed_out: usize,
    last_error: String,
    grace: Option<Duration>,
    waiting_for_first: bool,
}

impl Probes {
    pub(super) fn start(servers: Vec<String>, prefer_first: bool, source: Option<&str>) -> Self {
        let mut probes = Self {
            servers: Vec::new(),
            pending: JoinSet::new(),
            ready: Vec::new(),
            retried: 0,
            recovered: 0,
            timed_out: 0,
            last_error: String::new(),
            grace: Some(if prefer_first { RETURNING_GRACE } else { DEFAULT_GRACE }),
            waiting_for_first: true,
        };
        for server in servers {
            let community = source.is_some() && !super::SERVERS.contains(&server.as_str());
            probes.schedule(server, community);
        }
        if let Some(source) = source {
            let url = source.to_owned();
            probes.pending.spawn(async move {
                Update::Directory(directory::fetch(&url).await)
            });
        }
        probes
    }

    pub(super) fn server_count(&self) -> usize {
        self.servers.len()
    }

    fn schedule(&mut self, server: String, community: bool) {
        let rank = self.servers.len();
        self.servers.push(server.clone());
        self.pending.spawn(async move {
            let (result, retried) = probe(&server, community, PROBE_LIMIT).await;
            Update::Checked(rank, Box::new(result), retried)
        });
    }

    async fn collect_one(&mut self) {
        match self.pending.join_next().await {
            Some(Ok(update)) => self.record(update),
            _ => self.last_error = "anisette client info: probe interrupted".into(),
        }
    }

    fn record(&mut self, update: Update) {
        match update {
            Update::Directory(extra) => self.extend(extra),
            Update::Checked(rank, result, retried) => self.checked(rank, *result, retried),
        }
    }

    fn extend(&mut self, extra: Vec<String>) {
        // The directory request has its own limit. Never shorten a newly added probe.
        let limit = self.server_count() + 24;
        for server in extra {
            if self.server_count() >= limit {
                break;
            }
            if !self.servers.iter().any(|s| s.eq_ignore_ascii_case(&server)) {
                self.schedule(server, true);
            }
        }
    }

    fn checked(&mut self, rank: usize, result: Checked, retried: bool) {
        self.retried += usize::from(retried);
        self.recovered += usize::from(retried && result.is_ok());
        self.timed_out += usize::from(matches!(&result, Err(reason) if reason == TIMED_OUT));
        if rank == 0 {
            self.waiting_for_first = false;
        }
        match result {
            Ok(provider) => self.ready.push((rank, provider)),
            Err(error) => {
                self.last_error = error;
                ui::detail(&format!("{}: {}", host_of(&self.servers[rank]), self.last_error));
            }
        }
    }

    // Wait a little longer for a returning account's first provider, but stop
    // immediately on its failure. Keep all other probes running in parallel.
    async fn prefer_first(&mut self) {
        let Some(grace) = self.grace.take() else { return };
        let until = Instant::now() + grace;
        while self.waiting_for_first && !self.pending.is_empty() {
            if timeout_at(until, self.collect_one()).await.is_err() {
                break;
            }
        }
    }

    // Preserve candidate order for results that arrived during an Apple call.
    pub(super) async fn next(&mut self, storage: &Path) -> Result<(String, AnisetteDataGenerator)> {
        while self.ready.is_empty() && !self.pending.is_empty() {
            self.collect_one().await;
        }
        if self.ready.is_empty() {
            tracing::info!(
                "Anisette metadata: {} retried, {} recovered, {} still timed out",
                self.retried, self.recovered, self.timed_out
            );
            return Err(no_server(self.servers.len(), self.last_error.clone()));
        }
        self.prefer_first().await;
        while let Some(result) = self.pending.try_join_next() {
            if let Ok(update) = result {
                self.record(update);
            }
        }
        self.ready.sort_unstable_by_key(|(rank, _)| *rank);
        let (rank, provider) = self.ready.remove(0);
        let provider = provider.set_storage(Box::new(FsStorage::new(storage.to_owned())));
        let generator = AnisetteDataGenerator::new(Arc::new(RwLock::new(provider)));
        Ok((self.servers[rank].clone(), generator))
    }
}