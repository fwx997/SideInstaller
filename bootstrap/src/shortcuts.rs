//! One shared helper, with a no-op version check and one-use local receipts.
//! The helper returns Minis to the foreground before delivering its receipt.
use std::path::{Path, PathBuf};
use std::future::Future;
use std::sync::{atomic::{AtomicBool, Ordering}, Mutex, OnceLock};
use std::time::Duration;

use reqwest::Url;
use serde_json::json;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::{bridge::Bridge, fail::{Fail, Result}, ui, web};

const NAME: &str = "三合一网络助手";
const PROTOCOL: &str = "lc-network-v1";
const INSTALL_URL: &str = "https://fwxx.fun/siboot/b328eb446a58557159258d00/%E4%B8%89%E5%90%88%E4%B8%80%E7%BD%91%E7%BB%9C%E5%8A%A9%E6%89%8B.shortcut";
const WAIT: Duration = Duration::from_secs(60);
const CHECK_WAIT: Duration = Duration::from_secs(15);
static VERIFIED: AtomicBool = AtomicBool::new(false);
static PENDING_FILE: OnceLock<PathBuf> = OnceLock::new();
static REQUEST: Mutex<Option<Request>> = Mutex::new(None);
static INSTALL_HANDOFF: Mutex<Option<Uuid>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome { Verified, Missing, Cancelled, Failed, Incompatible, Unknown, Rejected }

struct Request {
    token: Uuid,
    operation: String,
    outcome: Option<Outcome>,
}

impl Request {
    fn accept(&mut self, token: &str, kind: &str, query: &str) -> bool {
        if self.outcome.is_some() || Uuid::parse_str(token).ok() != Some(self.token) { return false; }
        let Ok(url) = Url::parse(&format!("http://localhost/?{query}")) else { return false; };
        let pairs = url.query_pairs().collect::<Vec<_>>();
        let field = |key: &str| {
            let matches = pairs.iter().filter(|(name, _)| name == key).collect::<Vec<_>>();
            (matches.len() == 1).then(|| matches[0].1.as_ref())
        };
        let outcome = match kind {
            "success" if field("result") == Some(format!("{PROTOCOL}:{}", self.operation).as_str()) => Outcome::Verified,
            "success" => Outcome::Incompatible,
            "cancel" => Outcome::Cancelled,
            "error" if field("errorMessage").is_some_and(missing_message) => Outcome::Missing,
            "error" => Outcome::Failed,
            _ => return false,
        };
        self.outcome = Some(outcome);
        true
    }
}

fn missing_message(message: &str) -> bool {
    let lower = message.to_lowercase();
    let names_shortcut = message.contains(NAME) || lower == "shortcut not found" ||
        lower.starts_with("the shortcut could not be found") || message.starts_with("找不到快捷指令") || message.starts_with("未找到快捷指令");
    names_shortcut && ["could not be found", "not found", "doesn't exist", "找不到", "未找到", "不存在"]
        .iter().any(|part| lower.contains(part))
}

pub fn receive(path: &str, query: &str) -> bool {
    let Some(rest) = path.strip_prefix("/network-assistant/") else { return false; };
    let Some((token, kind)) = rest.split_once('/') else { return false; };
    REQUEST.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        .is_some_and(|request| request.accept(token, kind, query))
}

struct RequestGuard(Uuid);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut request = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
        if request.as_ref().is_some_and(|request| request.token == self.0) { *request = None; }
    }
}

/// Visible only while this request is live, so an expired radio-change URL
/// cannot be opened from a previous step or replayed after installation.
struct Handoff(Uuid);
impl Handoff {
    fn show(label: &str, url: &str) -> Self {
        let id = Uuid::new_v4();
        web::send(json!({"t": "handoff", "id": id.to_string(), "label": label, "url": url}));
        Self(id)
    }

    fn installation() -> Self {
        let id = Uuid::new_v4();
        *INSTALL_HANDOFF.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
        web::send(json!({"t": "handoff", "id": id.to_string(), "label": "打开助手下载", "external": true}));
        Self(id)
    }
}
impl Drop for Handoff {
    fn drop(&mut self) {
        let mut install = INSTALL_HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
        if *install == Some(self.0) { *install = None; }
        web::send(json!({"t": "handoff_end", "id": self.0.to_string()}));
    }
}

/// Download outside the embedded WebView, which has no file-download handler.
/// Only the current installation prompt can open the fixed signed helper URL.
pub fn open_installation(token: &str) -> bool {
    let active = *INSTALL_HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
    if active.is_none() || Uuid::parse_str(token).ok() != active { return false; }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return false; };
    runtime.block_on(open_helper(&Bridge::from_env(), INSTALL_URL))
}

fn launch_url(base: &str, operation: &str, token: Uuid) -> Url {
    let callback = format!("{base}network-assistant/{token}/");
    let input = json!({"operation": operation, "callback": format!("{callback}success")}).to_string();
    let mut url = Url::parse("shortcuts://x-callback-url/run-shortcut").expect("constant URL");
    url.query_pairs_mut().extend_pairs([
        ("name", NAME), ("input", "text"), ("text", input.as_str()),
        ("x-success", "minis://"), ("x-cancel", format!("{callback}cancel").as_str()),
        ("x-error", format!("{callback}error").as_str()),
    ]);
    url
}

async fn run(operation: &str) -> Outcome {
    let Some(page) = web::page() else { return Outcome::Rejected; };
    let token = Uuid::new_v4();
    {
        let mut current = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_some() { return Outcome::Failed; }
        *current = Some(Request { token, operation: operation.into(), outcome: None });
    }
    let _guard = RequestGuard(token);
    let bridge = Bridge::from_env();
    let url = launch_url(&page.url(), operation, token);
    let _handoff = Handoff::show("打开网络助手", url.as_str());
    ui::detail(&format!("network helper launch requested: {operation}"));
    let opened = open_helper(&bridge, url.as_str()).await;
    let wait = async {
        loop {
            let result = REQUEST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|r| r.outcome.clone());
            if let Some(result) = result {
                if matches!(bridge.is_foreground().await, Ok(true)) { return result; }
            }
            sleep(Duration::from_secs(1)).await;
        }
    };
    let limit = if operation == "check" { CHECK_WAIT } else { WAIT };
    timeout(limit, wait).await.unwrap_or(if opened { Outcome::Unknown } else { Outcome::Rejected })
}

async fn open_helper(bridge: &Bridge, url: &str) -> bool {
    match bridge.open_url(url).await {
        Ok(opened) => {
            ui::detail(if opened { "network helper launch accepted by iOS" } else { "iOS refused automatic helper launch; the page button remains available" });
            opened
        }
        Err(error) => {
            ui::detail(&format!("network helper launch bridge failed: {}; use the page button", error.code().unwrap_or("unavailable")));
            false
        }
    }
}

pub async fn initialize(home: &Path) -> Result<()> {
    web::on_network_callback(receive);
    web::on_helper_install(open_installation);
    ui::on_stop_cleanup(finish_on_stop);
    let _ = PENDING_FILE.set(home.join("network-assistant-pending-v1"));
    if has_pending() { restore().await?; }
    Ok(())
}

fn has_pending() -> bool { PENDING_FILE.get().is_some_and(|path| path.exists()) }

fn clear_pending() {
    if let Some(path) = PENDING_FILE.get() { let _ = std::fs::remove_file(path); }
}

async fn ensure_ready() -> Result<bool> {
    if VERIFIED.load(Ordering::Relaxed) { return Ok(true); }
    let ready = ensure_ready_with(initial_choice(), check_helper, add_helper, setup_choice).await?;
    VERIFIED.store(ready, Ordering::Relaxed);
    if ready { ui::ok("网络助手已就绪"); }
    Ok(ready)
}

async fn check_helper() -> Outcome {
    ui::status("正在检测网络助手");
    let result = run("check").await;
    ui::detail(&format!("network helper check: {result:?}"));
    result
}

#[derive(Clone, Copy)]
enum SetupAction { Add, Retry, Manual, Cancel }

fn initial_choice() -> SetupAction {
    let options = ["打开快捷指令", "安装快捷指令", "手动连接"].map(str::to_owned);
    match ui::choose(NAME, &options) {
        Some(0) => SetupAction::Retry,
        Some(1) => SetupAction::Add,
        Some(2) => SetupAction::Manual,
        _ => SetupAction::Cancel,
    }
}

fn setup_choice(result: Outcome) -> SetupAction {
    let title = match result {
        Outcome::Missing => "仍未找到网络助手",
        Outcome::Incompatible => "网络助手需要更新",
        Outcome::Rejected => "无法打开快捷指令",
        _ => "未收到网络助手响应",
    };
    let options = ["安装快捷指令", "重新检测", "手动连接"].map(str::to_owned);
    match ui::choose(title, &options) {
        Some(0) => SetupAction::Add,
        Some(1) => SetupAction::Retry,
        Some(2) => SetupAction::Manual,
        _ => SetupAction::Cancel,
    }
}

/// Offer installation before any shortcut launch or timeout. After adding,
/// verify the helper before continuing with any radio changes.
async fn ensure_ready_with<C, CF, A, AF>(initial: SetupAction, mut check: C, mut add: A, choose: impl Fn(Outcome) -> SetupAction) -> Result<bool>
where
    C: FnMut() -> CF,
    CF: Future<Output = Outcome>,
    A: FnMut() -> AF,
    AF: Future<Output = bool>,
{
    let mut offered = false;
    let mut action = initial;
    loop {
        match action {
            SetupAction::Add => {
                offered = true;
                if !add().await { return Err(Fail::by_user("已取消添加网络助手。")); }
            }
            SetupAction::Retry => {}
            SetupAction::Manual => return Ok(false),
            SetupAction::Cancel => return Err(Fail::by_user("已取消网络助手设置。")),
        }
        let result = check().await;
        if result == Outcome::Verified { return Ok(true); }
        if result == Outcome::Cancelled { return Err(Fail::by_user("已取消网络助手检测。")); }
        action = if result == Outcome::Missing && !offered { SetupAction::Add } else { choose(result) };
    }
}

async fn add_helper() -> bool {
    ui::status("正在打开网络助手添加页面");
    let _handoff = Handoff::installation();
    open_helper(&Bridge::from_env(), INSTALL_URL).await;
    ui::get_ready("添加网络助手", &["打开下载的快捷指令，点“添加”，然后返回 Open Minis。"], &[], "已添加，继续")
}

/// Returns false only when the user can safely follow the existing manual path.
pub async fn prepare() -> Result<bool> {
    if web::page().is_none() || !ensure_ready().await? { return Ok(false); }
    let Some(path) = PENDING_FILE.get() else { return Ok(false); };
    prepare_with(path, run("tunnel-prepare")).await
}

async fn prepare_with(path: &Path, action: impl Future<Output = Outcome>) -> Result<bool> {
    std::fs::write(path, "tunnel-restore\n").map_err(|error| Fail::new("无法保存网络恢复状态，未改变网络。", error.to_string()))?;
    ui::status("正在调用网络助手准备本机连接");
    match action.await {
        Outcome::Verified => Ok(true),
        result => Err(Fail::new("网络助手尚未确认完成，正在尝试恢复网络。请返回 Open Minis；如仍处于飞行模式，请手动关闭。",
                                format!("network helper preparation: {result:?}"))),
    }
}

pub async fn restore() -> Result<()> {
    if !has_pending() { return Ok(()); }
    ui::status("正在调用网络助手恢复联网");
    let result = run("tunnel-restore").await;
    if result == Outcome::Verified {
        clear_pending();
        ui::ok("网络助手已执行恢复联网，正在检查实际连接");
        return Ok(());
    }
    Err(Fail::new("尚未确认网络恢复完成。请关闭飞行模式并恢复原网络设置；已保留恢复记录，下次启动会重试。",
                  format!("network helper restoration: {result:?}")))
}

pub async fn finish() {
    if let Err(error) = restore().await { ui::warn(&error.advice); }
}

/// Stop also runs at UI prompts, outside the async pipeline. A bounded helper
/// thread restores a radio change without nesting a Tokio runtime or clearing
/// an unconfirmed pending record. A preparation still in flight is left for
/// next launch so restoration cannot race that preparation and re-disable it.
fn finish_on_stop() {
    if !has_pending() { return; }
    if REQUEST.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        ui::warn("网络助手尚在执行，停止后请恢复网络；下次启动会检查未完成的恢复记录。");
        return;
    }
    let worker = std::thread::spawn(|| {
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            runtime.block_on(finish());
        }
    });
    let _ = worker.join();
}

#[cfg(test)]
#[path = "shortcuts_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request { token: Uuid::new_v4(), operation: "check".into(), outcome: None }
    }

    #[test]
    fn installed_helper_requires_its_actual_version_and_one_use_token() {
        let mut request = request();
        let token = request.token.to_string();
        assert!(!request.accept(&Uuid::new_v4().to_string(), "success", "result=lc-network-v1%3Acheck"));
        assert!(request.accept(&token, "success", "result=lc-network-v1%3Acheck"));
        assert_eq!(request.outcome, Some(Outcome::Verified));
        assert!(!request.accept(&token, "cancel", ""));
    }

    #[test]
    fn wrong_version_or_duplicate_result_cannot_prove_installation() {
        for query in ["result=old-v0%3Acheck", "result=lc-network-v1%3Acheck&result=other", ""] {
            let mut request = request();
            assert!(request.accept(&request.token.to_string(), "success", query));
            assert_eq!(request.outcome, Some(Outcome::Incompatible));
        }
    }

    #[test]
    fn missing_helper_is_distinct_from_cancellation_and_execution_failure() {
        assert!(missing_message("找不到快捷指令“三合一网络助手”。"));
        assert!(missing_message("The shortcut could not be found."));
        assert!(!missing_message("快捷指令“三合一网络助手”无法访问网络。"));
        assert!(!missing_message("Other shortcut not found"));
        let mut request = request();
        assert!(request.accept(&request.token.to_string(), "cancel", ""));
        assert_eq!(request.outcome, Some(Outcome::Cancelled));
    }

    #[test]
    fn launch_keeps_operation_and_private_receipt_in_the_same_request() {
        let token = Uuid::new_v4();
        let url = launch_url("http://127.0.0.1:9876/private/", "tunnel-prepare", token);
        let pairs = url.query_pairs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(pairs["name"], NAME);
        assert_eq!(pairs["x-success"], "minis://");
        let input: serde_json::Value = serde_json::from_str(&pairs["text"]).unwrap();
        assert_eq!(input["operation"], "tunnel-prepare");
        assert_eq!(input["callback"], format!("http://127.0.0.1:9876/private/network-assistant/{token}/success"));
        assert!(pairs["x-error"].ends_with(&format!("{token}/error")));
    }

    #[tokio::test]
    async fn initial_install_choice_adds_before_any_check_or_timeout() {
        let installed = std::cell::Cell::new(false);
        let ready = ensure_ready_with(SetupAction::Add,
            || { assert!(installed.get(), "installation must precede the first check"); std::future::ready(Outcome::Verified) },
            || { installed.set(true); std::future::ready(true) },
            |_| panic!("a successful addition must continue")).await.unwrap();
        assert!(ready);
    }

    #[tokio::test]
    async fn initial_manual_or_cancel_choice_never_opens_shortcuts() {
        for action in [SetupAction::Manual, SetupAction::Cancel] {
            let result = ensure_ready_with(action,
                || async { panic!("no helper launch before an explicit open choice") },
                || async { panic!("no installation before an explicit install choice") },
                |_| panic!("no follow-up prompt")).await;
            match action {
                SetupAction::Manual => assert!(!result.unwrap()),
                SetupAction::Cancel => assert!(result.unwrap_err().by_user),
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn installed_helper_continues_without_installation_or_prompt() {
        let ready = ensure_ready_with(SetupAction::Retry, || std::future::ready(Outcome::Verified),
            || async { panic!("an installed helper must not be added again") },
            |_| panic!("an installed helper must continue directly")).await.unwrap();
        assert!(ready);
    }

    #[tokio::test]
    async fn missing_helper_opens_installation_then_verifies_before_continuing() {
        let mut outcomes = [Outcome::Missing, Outcome::Verified].into_iter();
        let mut additions = 0;
        let ready = ensure_ready_with(SetupAction::Retry, || std::future::ready(outcomes.next().unwrap()),
            || { additions += 1; std::future::ready(true) },
            |_| panic!("a confirmed missing helper must open installation directly")).await.unwrap();
        assert!(ready);
        assert_eq!(additions, 1);
        assert!(outcomes.next().is_none());
    }

    #[tokio::test]
    async fn unconfirmed_check_can_install_and_resume_instead_of_falling_into_manual() {
        for unconfirmed in [Outcome::Unknown, Outcome::Failed, Outcome::Incompatible, Outcome::Rejected] {
            let mut outcomes = [unconfirmed.clone(), Outcome::Verified].into_iter();
            let mut additions = 0;
            let ready = ensure_ready_with(SetupAction::Retry, || std::future::ready(outcomes.next().unwrap()),
                || { additions += 1; std::future::ready(true) },
                |seen| { assert_eq!(seen, unconfirmed); SetupAction::Add }).await.unwrap();
            assert!(ready);
            assert_eq!(additions, 1);
        }
    }

    #[tokio::test]
    async fn retry_does_not_reinstall_an_existing_helper() {
        let mut outcomes = [Outcome::Unknown, Outcome::Verified].into_iter();
        let ready = ensure_ready_with(SetupAction::Retry, || std::future::ready(outcomes.next().unwrap()),
            || async { panic!("retry must not install") },
            |_| SetupAction::Retry).await.unwrap();
        assert!(ready);
    }

    #[tokio::test]
    async fn unsuccessful_addition_does_not_loop_or_report_success() {
        let mut additions = 0;
        let stopped = ensure_ready_with(SetupAction::Retry, || std::future::ready(Outcome::Missing),
            || { additions += 1; std::future::ready(true) },
            |_| SetupAction::Cancel).await.unwrap_err();
        assert!(stopped.by_user);
        assert_eq!(additions, 1);
    }

    #[tokio::test]
    async fn manual_connection_requires_an_explicit_choice_and_cancel_stops() {
        let manual = ensure_ready_with(SetupAction::Retry, || std::future::ready(Outcome::Unknown),
            || async { panic!("manual selection must not install") },
            |_| SetupAction::Manual).await.unwrap();
        assert!(!manual);
        let cancelled = ensure_ready_with(SetupAction::Retry, || std::future::ready(Outcome::Cancelled),
            || async { panic!("cancel must not install") },
            |_| panic!("cancel must not open another prompt")).await.unwrap_err();
        assert!(cancelled.by_user);
        let cancelled_add = ensure_ready_with(SetupAction::Retry, || std::future::ready(Outcome::Missing),
            || std::future::ready(false), |_| panic!("must open installation")).await.unwrap_err();
        assert!(cancelled_add.by_user);
    }

    #[tokio::test]
    async fn unconfirmed_radio_changes_always_keep_the_recovery_record() {
        for outcome in [Outcome::Rejected, Outcome::Unknown, Outcome::Failed, Outcome::Cancelled] {
            let path = std::env::temp_dir().join(format!("siboot-pending-{}", Uuid::new_v4()));
            let failed = prepare_with(&path, async { outcome }).await.is_err();
            let retained = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            assert!(failed);
            assert_eq!(retained, "tunnel-restore\n");
        }
    }
}
