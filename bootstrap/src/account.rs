//! Step 4: sign in to the user's Apple Account, as SideInstaller does.
//!
//! Race public metadata only. Reuse a saved session if possible, or prepare
//! one account before prompting. All Apple requests and identity writes stay
//! sequential, using the same provider throughout that server's attempt.

mod directory;
mod probes;
mod server_history;
#[cfg(test)]
pub(crate) mod route_tests;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use isideload::anisette::AnisetteDataGenerator;
use isideload::auth::apple_account::{
    AppToken, AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse,
};
use isideload::auth::grandslam::GrandSlam;
use isideload::dev::developer_session::DeveloperSession;
use isideload::dev::device_type::{dev_url, DeveloperDeviceType};
use isideload::dev::teams::{DeveloperTeam, TeamsApi};
use isideload::sideload::builder::MaxCertsBehavior;
use isideload::sideload::sideloader::Sideloader;
use isideload::sideload::{SideloaderBuilder, TeamSelection};
use isideload::util::fs_storage::FsStorage;
use rootcause::Report;
use serde::Deserialize;

use crate::apple_session;
use crate::error_text::report_text;
use crate::fail::{Fail, Result};
use crate::saved;
use crate::team::{self, Kind};
use crate::{ui, web, Args, Command};

/// Built-in preferences. Automatic sign-in also loads the SideStore directory.
pub const SERVERS: &[&str] = &[
    "https://ani.iloader.app",
    "https://new.ani.sidestore.io",
    "https://mac-ani.jkcoxson.com",
    "https://ani3.stikstore.app",
    "https://ani.jkcoxson.com",
    "https://ani2.stikstore.app",
    POOL,
    "https://win.ani.sidestore.io",
];

/// Kept after the Mac servers in case this pool comes back online.
/// Its identities are separate from those of the other servers.
const POOL: &str = "https://anisette.lillq.me";

// Also probe this SideStore snapshot if the live directory is slow or offline.
// These are extra routes, not evidence of a successful Apple sign-in.
const SIDESTORE_FALLBACK: &[&str] = &[
    "https://ani.sidestore.io",
    "https://ani.sidestore.app",
    "https://ani.sidestore.zip",
    "https://ani.846969.xyz",
    "https://ani.npeg.us",
];

/// The name the signing certificate is made for, as Xcode names a Mac's.
const MACHINE_NAME: &str = "siboot";

pub struct Session {
    pub sideloader: Sideloader,
    pub apple_id: String,
    pub storage: PathBuf,
    pub anisette_server: String,
    pub developer: DeveloperSession,
    pub selected_team: DeveloperTeam,
    /// The developer team signing for it, as the step's summary: "paid team
    /// Frizzle (ABCDE12345)".
    pub team: String,
    /// Free or paid, when Apple listed more than one team to pick from.
    pub kind: Kind,
    /// Whether it's the first team Apple lists, the one SideInstaller renews
    /// itself with.
    pub first: bool,
}

pub async fn sign_in(args: &Args) -> Result<Session> {
    let storage = args.home.join("isideload");
    std::fs::create_dir_all(&storage).map_err(|e| {
        Fail::new(
            format!("Couldn't create {}.", storage.display()),
            e.to_string(),
        )
    })?;
    // Before this sign-in saves a token, so an account new here is said to
    // be kept.
    start_list(&args.home, &storage);
    let requested = web::page().is_some_and(|page| page.take_account_switch());
    let explicit = args.apple_id.clone().or_else(|| std::env::var("SIBOOT_APPLE_ID").ok());
    let apple_id = match preferred_account(&args.home, explicit, args.choose_account || requested) {
        Some(id) => id,
        None => which_account(&args.home, &storage).unwrap_or_default(),
    };
    // Apple Account names aren't case-sensitive, but GrandSlam's SRP proof
    // hashes the name exactly as sent, so one typed with a capital (a phone
    // keyboard may add one) can fail as a wrong password. Lowercase, it also
    // names one storage folder per account, however it was typed.
    let typed = apple_id.trim().to_string();
    let apple_id = typed.to_lowercase();
    if apple_id.is_empty() {
        return Err(Fail::by_user("No Apple Account given."));
    }
    adopt_folder_typed_as(&storage, &typed, &apple_id);

    let backend = Login { apple_id: &apple_id, storage: &storage };
    let saved = saved_token(&storage, &apple_id, unix_now());
    let (servers, prefer_first) = login_servers(&storage, &apple_id, args.anisette.as_deref(), &saved);
    let source = args.anisette.is_none().then_some(directory::SOURCE);
    let (server, (developer, teams), how) =
        connect(servers, &storage, saved, &backend, prefer_first, source).await?;
    signed_in(args, &storage, &apple_id, &server, developer, teams, how).await
}

/// How the developer session came, for the line that says it's open.
#[derive(Clone, Copy)]
enum Signed {
    WithPassword,
    /// The token saved with the account, so nothing was asked.
    WithoutPassword,
}

/// What's left once Apple has opened a developer session: remembering the
/// server and the Apple Account, the team, and the sideloader that signs.
async fn signed_in(
    args: &Args,
    storage: &Path,
    apple_id: &str,
    server: &str,
    mut developer: DeveloperSession,
    teams: Vec<DeveloperTeam>,
    how: Signed,
) -> Result<Session> {
    let dir = apple_session::account_dir(storage, apple_id);
    let _ = server_history::remember(&dir, server);
    // Before the team, so a sign-in that went through is kept even if no
    // team is picked.
    let new = remember_account(&args.home, apple_id);
    let (picked, kind, first) = pick_team(&mut developer, teams).await?;
    let team = team::summary(picked.name.as_deref(), &picked.team_id, kind);
    let identity_developer = developer.clone();
    let selected_team = picked.clone();
    let mut sideloader = SideloaderBuilder::new(developer, apple_id.to_string())
        .team_selection(TeamSelection::First)
        .max_certs_behavior(MaxCertsBehavior::Error)
        .storage(Box::new(FsStorage::new(storage.to_path_buf())))
        .machine_name(MACHINE_NAME.to_string())
        .build();
    // The session already listed the teams.
    sideloader.set_team(picked);
    ui::ok(&match how {
        Signed::WithPassword => format!("signed in — {team}"),
        Signed::WithoutPassword => format!("signed in without the password — {team}"),
    });
    if new {
        ui::note(saved::SAVED);
    }
    Ok(Session {
        sideloader,
        apple_id: apple_id.to_string(),
        storage: storage.to_path_buf(),
        anisette_server: server.to_string(),
        developer: identity_developer,
        selected_team,
        team,
        kind,
        first,
    })
}

fn stopped(advice: &'static str, error: String) -> Fail {
    let mut f = Fail::new(advice, error);
    f.by_user = advice == CANCELLED;
    f
}

fn no_server(servers: usize, last_error: String) -> Fail {
    Fail::new(
        format!("Couldn't sign in through any of {servers} anisette servers. Try again later."),
        last_error,
    )
}

fn ask_email() -> Option<String> {
    ui::ask_text(
        "sign in to your Apple Account",
        "Email",
        "your Apple Account",
        "Apple Account email: ",
    )
}

fn ask_password() -> Result<String> {
    let password = ui::ask_secret(
        "sign in to your Apple Account",
        "Password",
        "it goes only to Apple",
        "Password (not shown; it goes only to Apple): ",
    )
    .map_err(|e| {
        Fail::new(
            "Couldn't read the password from the terminal.",
            e.to_string(),
        )
    })?
    .unwrap_or_default();
    if password.is_empty() {
        return Err(Fail::by_user("No password given."));
    }
    Ok(password)
}

// ------------------------------------------------- remembered Apple Accounts

/// Optional switching stays available while the connection is prepared. Once
/// sign-in starts, the selected identity cannot change underneath signing.
pub fn offer_account_switch(args: &Args) {
    if args.command != Command::All { return; }
    start_list(&args.home, &args.home.join("isideload"));
    if let Some(page) = web::page() {
        page.offer_account_switch(!args.choose_account && args.apple_id.is_none()
            && std::env::var("SIBOOT_APPLE_ID").is_err() && !saved::list(&args.home).is_empty());
    }
}

fn preferred_account(home: &Path, explicit: Option<String>, choose: bool) -> Option<String> {
    if choose { return None; }
    explicit.or_else(|| saved::list(home).into_iter().next())
}

/// The Apple Account to sign in with when none was given: one of those saved,
/// picked from a menu that can also forget one, or typed. None when the user
/// stops.
fn which_account(home: &Path, storage: &Path) -> Option<String> {
    loop {
        let accounts = saved::list(home);
        if accounts.is_empty() {
            return ask_email();
        }
        let index = ui::choose(saved::QUESTION, &saved::options(&accounts))?;
        match saved::picked(index, accounts.len()) {
            saved::Pick::Account(i) => return accounts.get(i).cloned(),
            saved::Pick::Another => {
                if let Some(email) = ask_email() {
                    return Some(email);
                }
                // Back from the field: to the menu.
            }
            saved::Pick::Forget => forget_one(home, storage, &accounts),
        }
    }
}

/// The first time, the Apple Accounts with a sign-in saved here already
/// (0.19.1 and older kept the token, but no list) start the list.
fn start_list(home: &Path, storage: &Path) {
    if saved::exists(home) {
        return;
    }
    if let Err(e) = saved::start(home, &signed_in_before(storage)) {
        ui::detail(&format!("couldn't save the list of Apple Accounts: {e}"));
    }
}

/// Apple Accounts with a sign-in saved in isideload's store, the latest
/// first. Only a sign-in in its own account's folder counts, so the email it
/// names is that account's.
fn signed_in_before(storage: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(storage) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let token = SavedToken::read(&entry.path().join(SESSION_FILE))?;
            (apple_session::account_dir(storage, &token.apple_id) == entry.path())
                .then_some((token.saved_at, token.apple_id))
        })
        .collect();
    found.sort_by_key(|(saved_at, _)| std::cmp::Reverse(*saved_at));
    found.into_iter().map(|(_, apple_id)| apple_id).collect()
}

/// Puts the Apple Account first on the list. True when it wasn't on it, so
/// the user hears it's kept.
fn remember_account(home: &Path, apple_id: &str) -> bool {
    match saved::remember(home, apple_id) {
        Ok(new) => new,
        Err(e) => {
            ui::detail(&format!(
                "couldn't save the Apple Account for next time: {e}"
            ));
            false
        }
    }
}

/// Forgets one of `accounts`, and the sign-in saved with it, once the user has
/// said which and confirmed. Its signing key stays, as SideInstaller keeps one
/// for an Apple ID it removes: signing in again then needs no new certificate.
fn forget_one(home: &Path, storage: &Path, accounts: &[String]) {
    let index = match accounts {
        [_] => Some(0),
        _ => ui::choose_with_back(saved::FORGET_WHICH, accounts, true),
    };
    let Some(email) = index.and_then(|i| accounts.get(i)) else {
        return;
    };
    if !ui::confirm(&format!("forget {email}?"), false) {
        return;
    }
    match saved::forget(home, email) {
        Ok(_) => {
            server_history::forget(&apple_session::account_dir(storage, email));
            if apple_session::forget(storage, email) {
                ui::ok(&format!("forgot {email} and its saved sign-in"));
            } else {
                ui::ok(&format!("forgot {email}"));
            }
        }
        Err(e) => ui::warn(&format!("couldn't forget {email}: {e}")),
    }
}

// ------------------------------------------------------ the saved sign-in

/// apple_session.rs keeps an account's developer token in this file, in the
/// account's folder beside its signing key.
const SESSION_FILE: &str = "developer_session.json";

/// Signs in again this long before Apple's stated expiry, as apple_session.rs
/// does, rather than race it.
const EXPIRY_MARGIN_SECS: u64 = 10 * 60;

/// The developer token apple_session.rs saved after a sign-in, as it writes it
/// (its `SavedSession`). No `Debug`, so the token can't reach a log line.
#[derive(Deserialize)]
struct SavedToken {
    apple_id: String,
    adsid: String,
    token: String,
    /// Both as Apple sent them.
    duration: u64,
    expiry: u64,
    /// Unix seconds.
    saved_at: u64,
}

impl SavedToken {
    fn read(path: &Path) -> Option<SavedToken> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// When the token expires, as apple_session.rs reads it: Apple's stated
    /// expiry, else its duration from when it was saved. None when Apple
    /// gave neither: then it's tried anyway.
    fn expires_at(&self) -> Option<u64> {
        apple_session::stated_expiry(self.expiry)
            .or_else(|| (self.duration > 0).then(|| self.saved_at.saturating_add(self.duration)))
    }

    fn app_token(&self) -> AppToken {
        AppToken {
            token: self.token.clone(),
            duration: self.duration,
            expiry: self.expiry,
        }
    }

    /// For the details: how long Apple said it lasts from `now`.
    fn lifetime(&self, now: u64) -> String {
        match self.expires_at() {
            Some(at) if at > now => {
                let left = at - now;
                format!(
                    "Apple's sign-in lasts {}d {}h more",
                    left / 86_400,
                    left % 86_400 / 3_600
                )
            }
            Some(_) => "Apple's sign-in is past its expiry".into(),
            None => "Apple gave the sign-in no expiry".into(),
        }
    }
}

enum Saved {
    /// A token that hasn't expired: worth trying before the password.
    Usable(SavedToken),
    /// One that has: Apple needs the password again.
    RunOut,
    /// None, or one that can't be read or names another account.
    None,
}

fn saved_token(storage: &Path, apple_id: &str, now: u64) -> Saved {
    let path = apple_session::account_dir(storage, apple_id).join(SESSION_FILE);
    match SavedToken::read(&path) {
        Some(token) if apple_session::normalize_id(&token.apple_id) != apple_id => Saved::None,
        Some(token)
            if token
                .expires_at()
                .is_some_and(|at| now.saturating_add(EXPIRY_MARGIN_SECS) >= at) =>
        {
            Saved::RunOut
        }
        Some(token) => Saved::Usable(token),
        None => Saved::None,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

type Opened = (DeveloperSession, Vec<DeveloperTeam>);
type Attempt<T> = std::result::Result<T, String>;

/// The initial exchange can move to another route only before requesting
/// a password. The callback also covers noninteractive credentials.
trait SignIn {
    type Session;
    type Account;

    fn registration(&self, _account: &Self::Account) -> Option<[u8; 32]> {
        None
    }

    async fn reuse(
        &self,
        token: &SavedToken,
        generator: AnisetteDataGenerator,
    ) -> Attempt<Reuse<Self::Session, Self::Account>>;

    async fn prepare(
        &self,
        generator: AnisetteDataGenerator,
        account: Option<Self::Account>,
    ) -> Attempt<Self::Account>;

    async fn login(
        &self, account: Self::Account, expired: bool, server: &str, started: PromptStarted,
    ) -> Result<Self::Session>;
}

type PromptStarted = Box<dyn FnOnce() + Send>;

enum LoginStep<T> {
    Opened(T),
    Retry(String),
}

fn login_step<T>(result: Result<T>, prompted: bool) -> Result<LoginStep<T>> {
    match result {
        Ok(session) => Ok(LoginStep::Opened(session)),
        Err(err) if !prompted && !err.by_user && retryable_init(&err.raw) => Ok(LoginStep::Retry(err.raw)),
        Err(err) => Err(err),
    }
}

// This runs only before the password callback. An environment mismatch
// belongs to the initial provider exchange, never to a proof or a saved token.
fn retryable_init(raw: &str) -> bool {
    let text = raw.to_ascii_lowercase();
    if account_stop(raw).is_some() || apple_session::is_account_refusal(raw)
        || text.contains("2fa") || text.contains("http 429")
    {
        return false;
    }
    if initial_refusal(raw) {
        return text.split_once("grandslam error during initial login request")
            .is_some_and(|(_, cause)| cause.contains("auth error -29004:"));
    }
    if text.contains("grandslam error") || text.contains("developer error")
        || text.contains("failed to parse")
        || text.split(|c: char| !c.is_ascii_digit() && c != '-')
            .any(|v| v.starts_with('-') && v.len() >= 5 && v[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let stage = text.contains("failed to send initial login request")
        || text.contains("failed to get anisette data for login")
        || text.contains("anisette resync failed");
    stage && matches!(failure_kind(raw).as_str(),
        "timeout" | "network" | "HTTP 408" | "HTTP 500" | "HTTP 502" | "HTTP 503" | "HTTP 504")
}

enum Reuse<S, A> {
    Opened(S),
    Expired(Option<A>),
}

struct DeferredRoute<A> {
    server: String,
    generator: AnisetteDataGenerator,
    account: Option<A>,
}

// A provider can reject a token bound to another provider's identity. Try the
// saved token on every available route before starting any password sign-in.
struct RouteCandidates<A> {
    rejected: VecDeque<DeferredRoute<A>>,
    replaying: bool,
    exhausted: Option<Fail>,
}

impl<A> RouteCandidates<A> {
    fn new() -> Self {
        Self { rejected: VecDeque::new(), replaying: false, exhausted: None }
    }

    async fn next(&mut self, probes: &mut probes::Probes, storage: &Path) -> Result<DeferredRoute<A>> {
        if !self.replaying {
            match probes.next(storage).await {
                Ok((server, generator)) => return Ok(DeferredRoute { server, generator, account: None }),
                Err(error) => self.exhausted = Some(error),
            }
            self.replaying = true;
        }
        self.rejected.pop_front().ok_or_else(|| {
            self.exhausted.take().unwrap_or_else(|| no_server(probes.server_count(), String::new()))
        })
    }
}

async fn connect<B: SignIn>(
    servers: Vec<String>,
    storage: &Path,
    saved: Saved,
    backend: &B,
    prefer_first: bool,
    source: Option<&str>,
) -> Result<(String, B::Session, Signed)> {
    let mut probes = probes::Probes::start(servers, prefer_first, source);
    let mut candidates = RouteCandidates::new();
    let mut failure: Option<String> = None;
    let mut attempts = 0;
    let mut duplicates = 0;
    let mut refused = Vec::new();
    loop {
        let DeferredRoute { server, generator, account: prepared } = match candidates.next(&mut probes, storage).await {
            Ok(next) => next,
            Err(error) => {
                tracing::info!(
                    "Anisette: {attempts} attempted, {} candidates, {duplicates} repeated registrations skipped, none left",
                    probes.server_count()
                );
                return Err(match failure {
                    Some(raw) if initial_refusal(&raw) => login_error(raw),
                    Some(raw) => no_server(attempts, raw),
                    None => error,
                });
            }
        };
        attempts += 1;
        ui::status(&format!("signing in through {} (#{attempts})", host_of(&server)));
        let prepare = async {
            if candidates.replaying {
                backend.prepare(generator.clone(), prepared).await.map(Route::Ready)
            } else {
                prepare_route(backend, &saved, generator.clone()).await
            }
        };
        let account = match probes::during(&mut probes, prepare).await {
            Ok(Route::Opened(session)) => return Ok((server, session, Signed::WithoutPassword)),
            Ok(Route::Rejected(account)) => {
                candidates.rejected.push_back(DeferredRoute { server, generator, account });
                continue;
            }
            Ok(Route::Ready(account)) => account,
            Err(error) => {
                remember_failure(&mut failure, route_error(&server, error)?);
                continue;
            }
        };
        let registration = backend.registration(&account);
        if registration.is_some_and(|key| refused.contains(&key)) {
            duplicates += 1;
            tracing::info!("Anisette: #{attempts} repeats an earlier refused registration, skipping Apple init");
            continue;
        }
        let expired = !matches!(saved, Saved::None);
        let login = |started| backend.login(account, expired, &server, started);
        match probes::initial(&mut probes, login).await? {
            LoginStep::Opened(session) => return Ok((server, session, Signed::WithPassword)),
            // Already classified while the password callback was still unused.
            LoginStep::Retry(error) => {
                if initial_refusal(&error) {
                    refused.extend(registration);
                }
                remember_failure(&mut failure, report_route_failure(&server, error));
            }
        }
    }
}

enum Route<S, A> {
    Opened(S),
    Ready(A),
    Rejected(Option<A>),
}

async fn prepare_route<B: SignIn>(
    backend: &B,
    saved: &Saved,
    generator: AnisetteDataGenerator,
) -> Attempt<Route<B::Session, B::Account>> {
    if let Saved::Usable(token) = saved {
        match backend.reuse(token, generator.clone()).await? {
            Reuse::Opened(session) => {
                let lifetime = token.lifetime(unix_now());
                tracing::info!("Apple ID: signed in with the saved token, so no password ({lifetime})");
                ui::detail(&format!("used the saved sign-in: {lifetime}"));
                return Ok(Route::Opened(session));
            }
            Reuse::Expired(prepared) => return Ok(Route::Rejected(prepared)),
        }
    }
    backend.prepare(generator, None).await.map(Route::Ready)
}

fn route_error(server: &str, error: String) -> Result<String> {
    if initial_refusal(&error)
        || (!error.to_ascii_lowercase().contains("anisette")
            && (stops_sign_in(&error).is_some() || apple_session::is_account_refusal(&error)))
    {
        return Err(login_error(error));
    }
    Ok(report_route_failure(server, error))
}

// A later transport failure must not obscure an earlier Apple response.
fn remember_failure(previous: &mut Option<String>, latest: String) {
    if !previous.as_deref().is_some_and(initial_refusal) {
        *previous = Some(latest);
    }
}

fn report_route_failure(server: &str, error: String) -> String {
    ui::warn(&format!("{} didn't work: {}", host_of(server), failure_kind(&error)));
    error
}

struct Login<'a> {
    apple_id: &'a str,
    storage: &'a Path,
}

impl SignIn for Login<'_> {
    type Session = Opened;
    type Account = AppleAccount;

    fn registration(&self, account: &AppleAccount) -> Option<[u8; 32]> {
        account.anisette_generator.prepared_registration(&account.grandslam_client.client_info)
    }

    async fn reuse(
        &self,
        token: &SavedToken,
        generator: AnisetteDataGenerator,
    ) -> Attempt<Reuse<Opened, AppleAccount>> {
        let info = generator.get_client_info().await.map_err(|e| report_text(&e))?;
        let fast = GrandSlam::without_url_bag(info, false).map_err(|e| report_text(&e))?;
        let checked = list_saved(token, Arc::new(fast), generator.clone()).await;
        if !matches!(&checked, Err(e) if needs_url_bag(e)) {
            return saved_result(checked, None);
        }
        // Only a previously unprovisioned identity needs the URL bag. This
        // keeps the same provider and its in-memory client info throughout.
        let account = full_client(self.apple_id, generator).await?;
        let checked = list_saved(
            token,
            account.grandslam_client.clone(),
            account.anisette_generator.clone(),
        ).await;
        saved_result(checked, Some(account))
    }

    async fn prepare(
        &self,
        generator: AnisetteDataGenerator,
        account: Option<AppleAccount>,
    ) -> Attempt<AppleAccount> {
        if generator.runs_android_adi().await {
            return Err(apple_session::ANDROID_ADI_SKIP.to_owned());
        }
        let mut account = match account {
            Some(existing) => existing,
            None => full_client(self.apple_id, generator).await?,
        };
        apple_session::prepare_password(&mut account).await?;
        // client_info alone does not prove this server can supply headers.
        // Provision and cache those on one server at a time, before prompting.
        bounded("anisette headers", async {
            account.anisette_generator.get_anisette_data(account.grandslam_client.clone())
                .await.map(|_| ()).map_err(|e| format!("anisette: {}", report_text(&e)))
        }).await?;
        Ok(account)
    }

    async fn login(
        &self, account: AppleAccount, expired: bool, server: &str, started: PromptStarted,
    ) -> Result<Opened> {
        let mut prompt_failure = None;
        let prompt = || {
            started();
            match login_password(expired) {
                Ok(password) => Some(password),
                Err(error) => {
                    prompt_failure = Some(error);
                    None
                }
            }
        };
        let on_saved = || {
            let dir = apple_session::account_dir(self.storage, self.apple_id);
            let _ = server_history::remember(&dir, server);
        };
        let result = apple_session::login_prepared(
            account, self.apple_id, prompt, Some(self.storage), two_factor, "Apple ID", on_saved,
        ).await;
        // Keep the original cancellation or terminal error, including by_user.
        if let Some(error) = prompt_failure {
            return Err(error);
        }
        result.map_err(login_error)
    }
}

fn login_password(expired: bool) -> Result<String> {
    if let Some(value) = std::env::var("SIBOOT_PASSWORD").ok().filter(|p| !p.is_empty()) {
        return Ok(value);
    }
    if expired {
        ui::note(saved::RUN_OUT);
    }
    ask_password()
}

async fn bounded<T>(stage: &str, task: impl std::future::Future<Output = Attempt<T>>) -> Attempt<T> {
    tokio::time::timeout(std::time::Duration::from_secs(35), task)
        .await
        .map_err(|_| format!("{stage}: timed out"))?
}

async fn full_client(apple_id: &str, generator: AnisetteDataGenerator) -> Attempt<AppleAccount> {
    bounded("URL bag", async {
        AppleAccount::new(apple_id, generator, false)
            .await
            .map_err(|e| format!("URL bag: {}", report_text(&e)))
    }).await
}

async fn list_saved(
    token: &SavedToken,
    client: Arc<GrandSlam>,
    generator: AnisetteDataGenerator,
) -> Attempt<Opened> {
    let mut developer = DeveloperSession::new(
        token.app_token(), token.adsid.clone(), client, generator,
    );
    let teams = bounded("developer session", async {
        developer.list_teams().await.map_err(|e| report_text(&e))
    }).await?;
    Ok((developer, teams))
}

fn needs_url_bag(error: &str) -> bool {
    error.contains("Unable to find key in URL bag")
}

fn saved_result<S, A>(result: Attempt<S>, account: Option<A>) -> Attempt<Reuse<S, A>> {
    match result {
        Ok(session) => Ok(Reuse::Opened(session)),
        Err(error) if refuses_token(&error) => Ok(Reuse::Expired(account)),
        Err(error) => Err(error),
    }
}

fn refuses_token(error: &str) -> bool {
    if stops_sign_in(error).is_some() || apple_session::is_account_refusal(error) {
        return false;
    }
    let text = error.to_ascii_lowercase();
    !text.contains("anisette")
        && (text.contains("developer error 1100:") || text.ends_with("developer error 1100")
            || text.contains("(401 unauthorized)"))
}

fn login_error(error: String) -> Fail {
    if let Some(advice) = stops_sign_in(&error) {
        return stopped(advice, error);
    }
    Fail::new(format!("Apple sign-in failed ({})", failure_kind(&error)), error)
}

// Expose the status or stage, never raw server bodies, IDs or credentials.
fn failure_kind(error: &str) -> String {
    let text = error.to_ascii_lowercase();
    for prefix in ["developer error ", "http status client error (", "http status server error (", "http "] {
        let Some((_, tail)) = text.split_once(prefix) else { continue };
        let code: String = tail.chars().take_while(char::is_ascii_digit).take(5).collect();
        if !code.is_empty() {
            let source = if prefix.starts_with("http") { "HTTP" } else { "Apple" };
            return format!("{source} {code}");
        }
    }
    if let Some(code) = text.split(|c: char| !c.is_ascii_digit() && c != '-')
        .find(|s| s.len() == 6 && s.starts_with('-') && s[1..].bytes().all(|c| c.is_ascii_digit()))
    {
        return format!("Apple {code}");
    }
    for (needle, kind) in [
        ("timed out", "timeout"), ("timeout", "timeout"), ("error sending request", "network"),
        ("connection reset", "network"), ("connection refused", "network"),
        ("android adi", "Android ADI"), ("anisette", "Anisette"),
        ("url bag", "URL bag"), ("initial login", "Apple init"),
        ("2fa", "2FA"), ("list teams", "developer teams"),
        ("developer session", "developer session"),
    ] {
        if text.contains(needle) {
            return kind.into();
        }
    }
    "Apple ID".into()
}

/// The team that signs: the only one Apple lists, or the one picked when it
/// lists more (a paid membership and the free team every account has, or a
/// company's team), each marked free or paid. Apple's order is kept, so the
/// menu starts on the first: the team siboot took before 0.19.0, and the one
/// SideInstaller renews itself with. Also says whether that's the one picked.
async fn pick_team(
    developer: &mut DeveloperSession,
    mut teams: Vec<DeveloperTeam>,
) -> Result<(DeveloperTeam, Kind, bool)> {
    let none = "Signed in, but Apple didn't list a developer team.";
    if teams.is_empty() {
        // Asked once more, as isideload's `get_team` did before 0.19.0.
        teams = developer
            .list_teams()
            .await
            .map_err(|e| Fail::new(none, crate::error_text::report_text(&e)))?;
    }
    if teams.len() < 2 {
        let only = teams
            .pop()
            .ok_or_else(|| Fail::new(none, "No developer teams available"))?;
        return Ok((only, Kind::Unknown, true));
    }
    ui::status("reading your teams");
    let known = match list_kinds(developer).await {
        Ok(known) => known,
        Err(e) => {
            ui::detail(&format!(
                "couldn't tell free teams from paid ones: {}",
                first_line(&crate::error_text::report_text(&e))
            ));
            HashMap::new()
        }
    };
    let kinds: Vec<Kind> = teams
        .iter()
        .map(|t| known.get(&t.team_id).copied().unwrap_or(Kind::Unknown))
        .collect();
    let labels: Vec<String> = teams
        .iter()
        .zip(&kinds)
        .map(|(t, kind)| team::label(t.name.as_deref(), &t.team_id, *kind))
        .collect();
    ui::status(&team::found(teams.len()));
    ui::note(team::NOTE);
    match ui::choose(team::QUESTION, &labels) {
        Some(i) if i < teams.len() => Ok((teams.swap_remove(i), kinds[i], i == 0)),
        _ => Err(Fail::by_user("No developer team picked.")),
    }
}

/// Each team's kind, from Apple's listTeams asked again: isideload's
/// `DeveloperTeam` leaves out the memberships, and they're what tells a free
/// team from a paid one. Only asked when there's a choice to make.
async fn list_kinds(
    developer: &mut DeveloperSession,
) -> std::result::Result<HashMap<String, Kind>, Report> {
    let listed: Vec<team::Listed> = developer
        .send_dev_request(
            &dev_url("listTeams", DeveloperDeviceType::Any),
            None,
            "teams",
        )
        .await?;
    Ok(team::kinds(&listed))
}

/// `pick` alone when given; otherwise the last server that worked, then the
/// rest of `SERVERS`: when the last one was a macOS server other than lillq's
/// (`POOL`), the others that take its identity come before lillq, as in
/// SideInstaller's `AnisetteServer.candidates`.
fn candidates(pick: Option<&str>, last: Option<&str>) -> Vec<String> {
    if let Some(pick) = pick {
        return vec![pick.trim().trim_end_matches('/').to_string()];
    }
    let trim = |s: &str| s.trim().trim_end_matches('/').to_string();
    let last = last.map(trim).filter(|s| !s.is_empty());
    let shares_identity = |s: &str| s != POOL && s != WINDOWS_SERVER;
    let mut order: Vec<String> = last.iter().cloned().collect();
    if last.as_deref().is_some_and(|l| SERVERS.contains(&l) && shares_identity(l)) {
        order.extend(SERVERS.iter().filter(|s| shares_identity(s)).map(|s| s.to_string()));
    }
    order.extend(SERVERS.iter().map(|s| s.to_string()));
    let mut out: Vec<String> = Vec::new();
    for s in order {
        if !out.iter().any(|url| url.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    }
    out
}

/// The one server in `SERVERS` on Apple's Windows library.
const WINDOWS_SERVER: &str = "https://win.ani.sidestore.io";

// A global server from older versions has no owner. Never assign it based
// on list order, which can change when an account is forgotten. A returning
// account without its own record gives the default the longer grace period.
fn login_servers(
    storage: &Path,
    apple_id: &str,
    explicit: Option<&str>,
    saved: &Saved,
) -> (Vec<String>, bool) {
    if explicit.is_some() {
        return (candidates(explicit, None), false);
    }
    let dir = apple_session::account_dir(storage, apple_id);
    let previous = server_history::read(&dir);
    let prefer_first = previous.is_some() || !matches!(saved, Saved::None);
    let mut servers = candidates(None, previous.as_deref());
    for entry in SIDESTORE_FALLBACK {
        if !servers.iter().any(|s| s.eq_ignore_ascii_case(entry)) {
            servers.push((*entry).to_owned());
        }
    }
    (servers, prefer_first)
}

fn initial_refusal(error: &str) -> bool {
    error.split(|c: char| !c.is_ascii_digit() && c != '-').any(|s| s == "-29004")
}

/// The user said no to every way of getting the code: not a problem to log.
const CANCELLED: &str = "Sign-in cancelled.";

/// Keep the specific advice for the last route, or outside the init stage.
fn stops_sign_in(error: &str) -> Option<&'static str> {
    account_stop(error).or_else(|| initial_refusal(error)
        .then_some("Apple declined sign-in before checking the password (-29004)."))
}

/// These errors apply to the account, regardless of the selected provider.
fn account_stop(error: &str) -> Option<&'static str> {
    // Codes from SideInstaller's `Engine.credentialErrorCodes`.
    if error.contains("-20970") {
        return Some("Apple declined sign-in before checking the password (-20970).");
    }
    if ["-20101", "-22406"]
        .iter()
        .any(|c| error.contains(c))
    {
        return Some(
            "Apple rejected the Apple Account or password. Check them and run siboot again. If \
             you're sure they're right, Apple may be limiting sign-ins: wait a while first.",
        );
    }
    if error.contains("429 Too Many Requests")
        || error.contains("HTTP 429")
        || error.contains("(429 ")
        || error.to_ascii_lowercase().contains("too many requests")
    {
        return Some(
            "Apple is limiting sign-in attempts for now. Wait a while, then run siboot again.",
        );
    }
    if error.contains("-20209") {
        return Some("Apple Account locked (-20209).");
    }
    if error.contains("No 2FA") {
        return Some(CANCELLED);
    }
    None
}

/// isideload keeps an account's signing key and saved sign-in in
/// `<sha256(email)>/`. One made under the email as typed, before siboot
/// lowercased it, is moved to the lowercase name, so the account keeps its key
/// and certificate instead of making another.
fn adopt_folder_typed_as(storage: &Path, typed: &str, apple_id: &str) {
    if typed == apple_id {
        return;
    }
    let old = apple_session::account_dir(storage, typed);
    let new = apple_session::account_dir(storage, apple_id);
    if old.is_dir() && !new.exists() {
        let _ = std::fs::rename(old, new);
    }
}

fn host_of(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

/// isideload's two-factor callback: the prompt runs on a blocking thread, since
/// it waits on the terminal.
fn two_factor(
    params: TwoFactorCallbackParams,
) -> impl std::future::Future<Output = std::result::Result<TwoFactorCallbackResponse, Report>> + Send
{
    let prompt = Prompt::from(&params);
    async move {
        let answer = tokio::task::spawn_blocking(move || ask_two_factor(&prompt))
            .await
            .unwrap_or(TwoFactorCallbackResponse::Abort);
        Ok(answer)
    }
}

/// What Apple is waiting for, owned so it can cross to the prompt's thread.
struct Prompt {
    /// Where the pending code went.
    method: Method,
    selected: Option<u32>,
    last_error: Option<String>,
    numbers: Vec<(u32, String, String)>,
}

#[derive(PartialEq, Eq, Debug)]
enum Method {
    Devices,
    Sms,
    Voice,
    /// Nothing is pending: the user picks.
    Choose,
}

impl From<&TwoFactorCallbackParams> for Prompt {
    fn from(p: &TwoFactorCallbackParams) -> Self {
        let method = if p.unknown {
            Method::Choose
        } else if p.voice {
            Method::Voice
        } else if p.sms {
            Method::Sms
        } else {
            Method::Devices
        };
        Self {
            method,
            selected: p.selected_number_id,
            last_error: p.last_error.clone(),
            numbers: p
                .numbers
                .iter()
                .map(|n| (n.id, n.number_with_dial_code.clone(), n.push_mode.clone()))
                .collect(),
        }
    }
}

fn ask_two_factor(prompt: &Prompt) -> TwoFactorCallbackResponse {
    if ui::interactive() {
        if let Some(answer) = ask_two_factor_live(prompt) {
            return answer;
        }
    }
    ask_two_factor_plain(prompt)
}

impl Prompt {
    fn number(&self, id: Option<u32>) -> String {
        self.numbers
            .iter()
            .find(|(n, _, _)| Some(*n) == id)
            .map(|(_, number, _)| number.clone())
            .unwrap_or_else(|| "your trusted number".into())
    }

    /// The other ways to get a code, as a menu: each trusted number (texted,
    /// or called), the devices, again, or not at all.
    fn ways(&self) -> Vec<(String, TwoFactorCallbackResponse)> {
        let mut ways = Vec::new();
        for (id, number, mode) in &self.numbers {
            // "voice": the number takes calls only.
            if mode != "voice" {
                ways.push((
                    format!("Text {number}"),
                    TwoFactorCallbackResponse::SendSms(*id),
                ));
            }
            ways.push((
                format!("Call {number}"),
                TwoFactorCallbackResponse::CallNumber(*id),
            ));
        }
        ways.push((
            "Send it to your Apple devices".into(),
            TwoFactorCallbackResponse::SendToDevices,
        ));
        if self.method != Method::Choose {
            ways.push((
                "Send the same again".into(),
                TwoFactorCallbackResponse::ResendCode,
            ));
        }
        ways.push((
            "Cancel the sign-in".into(),
            TwoFactorCallbackResponse::Abort,
        ));
        ways
    }
}

/// The code in boxes, and a menu of other ways to get it. None when the
/// screen can't read keys after all.
fn ask_two_factor_live(prompt: &Prompt) -> Option<TwoFactorCallbackResponse> {
    let sent = match prompt.method {
        Method::Devices => Some("sent to your Apple devices".to_string()),
        Method::Sms => Some(format!("texted to {}", prompt.number(prompt.selected))),
        Method::Voice => Some(format!(
            "Apple is calling {}",
            prompt.number(prompt.selected)
        )),
        Method::Choose => None,
    };
    let mut warning = prompt.last_error.as_ref().map(|e| format!("Apple: {e}"));
    loop {
        if let Some(sent) = &sent {
            let mut hints = Vec::new();
            if let Some(warning) = warning.take() {
                hints.push(ui::Hint::Warning(warning));
            }
            hints.push(ui::Hint::Plain(sent.clone()));
            match ui::ask_code_or_more("enter the code Apple sent", "Code", &hints)? {
                ui::CodeAnswer::Code(code) => {
                    return Some(TwoFactorCallbackResponse::SubmitCode(code))
                }
                ui::CodeAnswer::Cancel => return Some(TwoFactorCallbackResponse::Abort),
                ui::CodeAnswer::More => {}
            }
        }
        let ways = prompt.ways();
        let labels: Vec<String> = ways.iter().map(|(label, _)| label.clone()).collect();
        match ui::choose_with_back("how should Apple send the code?", &labels, sent.is_some()) {
            Some(i) => return ways.into_iter().nth(i).map(|(_, answer)| answer),
            // Back to the boxes, when a code is on its way.
            None if sent.is_some() => continue,
            None => return Some(TwoFactorCallbackResponse::Abort),
        }
    }
}

fn ask_two_factor_plain(prompt: &Prompt) -> TwoFactorCallbackResponse {
    println!();
    if let Some(error) = &prompt.last_error {
        ui::warn(&format!("Apple: {error}"));
    }
    match prompt.method {
        Method::Devices => {
            ui::status("Apple sent a verification code to your other Apple devices.")
        }
        Method::Sms => ui::status(&format!(
            "Apple texted a verification code to {}.",
            prompt.number(prompt.selected)
        )),
        Method::Voice => ui::status(&format!(
            "Apple is calling {} with a verification code.",
            prompt.number(prompt.selected)
        )),
        Method::Choose => ui::status("Choose how Apple should send the verification code."),
    }
    for (id, number, mode) in &prompt.numbers {
        let how = if mode == "voice" { " (calls only)" } else { "" };
        ui::status(&format!("  {id}: {number}{how}"));
    }
    ui::status("Type the code, or: t N to text number N, c N to call it, d for your devices,");
    ui::status("r to send it again, q to give up.");
    loop {
        let Some(line) = ui::ask("Code: ") else {
            return TwoFactorCallbackResponse::Abort;
        };
        match parse_two_factor(&line) {
            Some(answer) => return answer,
            None if line.is_empty() => continue,
            None => ui::warn("That isn't a 6-digit code or one of t N, c N, d, r, q."),
        }
    }
}

fn parse_two_factor(line: &str) -> Option<TwoFactorCallbackResponse> {
    let line = line.trim();
    let digits: String = line
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if digits.len() == 6 && digits.chars().all(|c| c.is_ascii_digit()) {
        return Some(TwoFactorCallbackResponse::SubmitCode(digits));
    }
    let mut words = line.split_whitespace();
    let (Some(verb), id) = (
        words.next(),
        words.next().and_then(|n| n.parse::<u32>().ok()),
    ) else {
        return None;
    };
    match (verb.to_ascii_lowercase().as_str(), id) {
        ("t" | "text" | "sms", Some(id)) => Some(TwoFactorCallbackResponse::SendSms(id)),
        ("c" | "call" | "voice", Some(id)) => Some(TwoFactorCallbackResponse::CallNumber(id)),
        ("d" | "devices", None) => Some(TwoFactorCallbackResponse::SendToDevices),
        ("r" | "resend", None) => Some(TwoFactorCallbackResponse::ResendCode),
        ("q" | "quit", None) => Some(TwoFactorCallbackResponse::Abort),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is(answer: Option<TwoFactorCallbackResponse>, expected: &str) -> bool {
        format!("{answer:?}") == expected
    }

    #[test]
    fn two_factor_answers_parse() {
        assert!(is(
            parse_two_factor("123456"),
            "Some(SubmitCode(\"123456\"))"
        ));
        assert!(is(
            parse_two_factor(" 123 456 "),
            "Some(SubmitCode(\"123456\"))"
        ));
        assert!(is(
            parse_two_factor("123-456"),
            "Some(SubmitCode(\"123456\"))"
        ));
        assert!(is(parse_two_factor("t 2"), "Some(SendSms(2))"));
        assert!(is(parse_two_factor("call 1"), "Some(CallNumber(1))"));
        assert!(is(parse_two_factor("d"), "Some(SendToDevices)"));
        assert!(is(parse_two_factor("r"), "Some(ResendCode)"));
        assert!(is(parse_two_factor("q"), "Some(Abort)"));
        for bad in ["12345", "1234567", "t", "t x", "d 1", "hello", ""] {
            assert!(parse_two_factor(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn servers_go_last_good_first_and_a_pick_alone() {
        let all = candidates(None, Some("https://ani.iloader.app/"));
        assert_eq!(all[0], "https://ani.iloader.app");
        assert_eq!(
            all.len(),
            SERVERS.len(),
            "no duplicate of the last good one"
        );
        assert_eq!(candidates(None, None)[0], SERVERS[0]);
        assert_eq!(
            candidates(None, None)[..2],
            ["https://ani.iloader.app", "https://new.ani.sidestore.io"]
        );
        // lillq's identities work nowhere else: after a macOS server, the
        // others that take its identity (and its saved token) come first.
        let after_mac = candidates(None, Some("https://new.ani.sidestore.io"));
        let lillq = after_mac.iter().position(|s| s == POOL).unwrap();
        assert_eq!(lillq, SERVERS.len() - 2, "{after_mac:?}");
        assert_eq!(after_mac.last().unwrap(), WINDOWS_SERVER);
        assert_eq!(after_mac.len(), SERVERS.len());
        // A saved choice still wins, including a saved pool.
        let after_pool = candidates(None, Some(POOL));
        assert_eq!(after_pool[0], POOL);
        assert_eq!(after_pool[1], SERVERS[0]);
        assert_eq!(after_pool.len(), SERVERS.len());
        assert_eq!(candidates(None, Some(WINDOWS_SERVER))[1], SERVERS[0]);
        assert_eq!(
            candidates(
                Some("https://example.org/"),
                Some("https://ani.iloader.app")
            ),
            ["https://example.org"]
        );
    }

    #[test]
    fn credential_errors_stop_and_server_errors_move_on() {
        assert_eq!(stops_sign_in("login failed: -20970"), Some("Apple declined sign-in before checking the password (-20970)."));
        assert!(stops_sign_in("login failed: -22406 Enter the correct password").is_some());
        assert!(stops_sign_in("login failed: HTTP 429").is_some());
        assert!(stops_sign_in("login failed: No 2FA code provided, aborting").is_some());
        assert!(stops_sign_in("anisette provider: error sending request").is_none());
        assert!(stops_sign_in(apple_session::ANDROID_ADI_SKIP).is_none());
    }

    #[test]
    fn a_folder_made_under_a_capitalized_email_is_kept() {
        let storage = std::env::temp_dir().join(format!("siboot-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&storage);
        let typed = "Someone@Example.com";
        let apple_id = typed.to_lowercase();
        let old = apple_session::account_dir(&storage, typed);
        let new = apple_session::account_dir(&storage, &apple_id);

        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("key"), "old key").unwrap();
        adopt_folder_typed_as(&storage, typed, &apple_id);
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(new.join("key")).unwrap(), "old key");

        // A lowercase folder already there is never replaced.
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("key"), "other key").unwrap();
        adopt_folder_typed_as(&storage, typed, &apple_id);
        assert_eq!(std::fs::read_to_string(new.join("key")).unwrap(), "old key");
        assert!(old.exists());

        std::fs::remove_dir_all(&storage).unwrap();
    }

    const NOW: u64 = 1_789_300_000;

    fn store(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("siboot-token-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A token as apple_session.rs's `SavedSession` serializes, in the
    /// account's folder.
    fn save_token(storage: &Path, apple_id: &str, expiry: u64, duration: u64, saved_at: u64) {
        let dir = apple_session::account_dir(storage, apple_id);
        std::fs::create_dir_all(&dir).unwrap();
        let json = format!(
            r#"{{"apple_id":"{apple_id}","adsid":"001234-05-abcdef","token":"AAAABLwIAAAAAGW","duration":{duration},"expiry":{expiry},"saved_at":{saved_at}}}"#
        );
        std::fs::write(dir.join(SESSION_FILE), json).unwrap();
    }

    #[test]
    fn a_saved_token_is_tried_until_it_runs_out() {
        let storage = store("expiry");
        let id = "someone@example.com";
        assert!(matches!(saved_token(&storage, id, NOW), Saved::None));

        // Apple's expiry in milliseconds, a day off.
        save_token(&storage, id, (NOW + 86_400) * 1000, 0, NOW - 100);
        let Saved::Usable(token) = saved_token(&storage, id, NOW) else {
            panic!("a day left is usable");
        };
        assert_eq!(token.adsid, "001234-05-abcdef");
        assert_eq!(token.app_token().token, "AAAABLwIAAAAAGW");
        assert_eq!(token.lifetime(NOW), "Apple's sign-in lasts 1d 0h more");

        // Within ten minutes of the expiry, or past it: the password.
        save_token(&storage, id, NOW + 300, 0, NOW - 100);
        assert!(matches!(saved_token(&storage, id, NOW), Saved::RunOut));
        save_token(&storage, id, 0, 3_600, NOW - 7_200);
        assert!(matches!(saved_token(&storage, id, NOW), Saved::RunOut));

        // No expiry and no duration: tried anyway, as apple_session.rs does.
        save_token(&storage, id, 0, 0, NOW - 100);
        assert!(matches!(saved_token(&storage, id, NOW), Saved::Usable(_)));

        // One naming another account, or one that can't be read: none.
        save_token(&storage, id, 0, 0, NOW);
        let dir = apple_session::account_dir(&storage, id);
        let original = std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap();
        std::fs::write(dir.join(SESSION_FILE), original.replace(id, &id.to_uppercase())).unwrap();
        assert!(matches!(saved_token(&storage, id, NOW), Saved::Usable(_)));
        std::fs::write(dir.join(SESSION_FILE), original).unwrap();
        let other = std::fs::read_to_string(dir.join(SESSION_FILE))
            .unwrap()
            .replace(id, "someone.else@example.com");
        std::fs::write(dir.join(SESSION_FILE), other).unwrap();
        assert!(matches!(saved_token(&storage, id, NOW), Saved::None));
        std::fs::write(dir.join(SESSION_FILE), "{not json").unwrap();
        assert!(matches!(saved_token(&storage, id, NOW), Saved::None));

        std::fs::remove_dir_all(&storage).unwrap();
    }

    /// siboot reads the token where apple_session.rs keeps it: its own
    /// `forget` takes away the file siboot reads.
    #[test]
    fn the_token_is_read_where_apple_session_keeps_it() {
        let storage = store("path");
        let id = "someone@example.com";
        save_token(&storage, id, 0, 0, NOW);
        assert!(matches!(saved_token(&storage, id, NOW), Saved::Usable(_)));
        assert!(apple_session::forget(&storage, id));
        assert!(matches!(saved_token(&storage, id, NOW), Saved::None));
        std::fs::remove_dir_all(&storage).unwrap();
    }

    #[test]
    fn accounts_that_signed_in_before_start_the_list_latest_first() {
        let storage = store("before");
        let home = storage.join("home");
        save_token(&storage, "old@example.com", 0, 0, NOW - 1_000);
        save_token(&storage, "new@example.com", 0, 0, NOW);
        // A token in a folder that isn't its account's is left out.
        save_token(&storage, "moved@example.com", 0, 0, NOW + 1);
        std::fs::rename(
            apple_session::account_dir(&storage, "moved@example.com"),
            storage.join("elsewhere"),
        )
        .unwrap();
        // So is a folder with no token, like the anisette identity's.
        std::fs::create_dir_all(storage.join("anisette")).unwrap();

        assert_eq!(
            signed_in_before(&storage),
            ["new@example.com", "old@example.com"]
        );
        start_list(&home, &storage);
        assert_eq!(saved::list(&home), ["new@example.com", "old@example.com"]);

        // Only the first time: one forgotten since doesn't come back.
        saved::forget(&home, "old@example.com").unwrap();
        start_list(&home, &storage);
        assert_eq!(saved::list(&home), ["new@example.com"]);

        std::fs::remove_dir_all(&storage).unwrap();
    }

    #[test]
    fn a_new_account_is_said_to_be_kept_once() {
        let home = store("remember");
        assert!(remember_account(&home, "someone@example.com"));
        assert!(!remember_account(&home, "someone@example.com"));
        assert_eq!(saved::list(&home), ["someone@example.com"]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_repeat_install_uses_the_last_successful_account_without_a_picker() {
        let home = store("automatic-account");
        assert_eq!(preferred_account(&home, None, false), None);
        remember_account(&home, "first@example.com");
        assert_eq!(preferred_account(&home, None, false).as_deref(), Some("first@example.com"));
        remember_account(&home, "second@example.com");
        assert_eq!(preferred_account(&home, None, false).as_deref(), Some("second@example.com"));
        assert_eq!(preferred_account(&home, Some("explicit@example.com".into()), false).as_deref(),
                   Some("explicit@example.com"));
        assert_eq!(preferred_account(&home, None, true), None);
        assert_eq!(saved::list(&home), ["second@example.com", "first@example.com"]);
        saved::forget(&home, "second@example.com").unwrap();
        assert_eq!(preferred_account(&home, None, false).as_deref(), Some("first@example.com"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_apples_refusal_of_the_token_asks_for_the_password() {
        for refused in [
            " ● Developer error 1100: Your session has expired. Please log in.",
            " ● Developer request failed\n ● HTTP status client error (401 Unauthorized) for url (https://developerservices2.apple.com/)",
        ] {
            assert!(refuses_token(refused), "{refused}");
        }
        for not_refused in [
            "developer session:  ● Failed to extract developer request result",
            "Failed to get anisette headers: HTTP status client error (401 Unauthorized)",
            "Developer request timed out",
            "No 2FA code provided, aborting",
            " ● Failed to get anisette headers\n ● HTTP status server error (522 <unknown status code>)",
            " ● error sending request for url (https://developerservices2.apple.com/services/QH65B2/listTeams.action)",
            " ● HTTP status client error (429 Too Many Requests) for url (https://developerservices2.apple.com/)",
            " ● Developer request failed\n ● HTTP status server error (503 Service Unavailable)",
            " ● Failed to list developer teams\n ● Developer error 2160: Please verify the email address associated with your Apple Account.",
            " ● Developer error 1102: (Apple's age refusal)",
        ] {
            assert!(!refuses_token(not_refused), "{not_refused}");
        }
    }


}