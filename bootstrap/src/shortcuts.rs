//! One shared helper, with a no-op version check and one-use local receipts.
//! The helper returns Minis to the foreground before delivering its receipt.
use std::path::{Path, PathBuf};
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
static VERIFIED: AtomicBool = AtomicBool::new(false);
static PENDING_FILE: OnceLock<PathBuf> = OnceLock::new();
static REQUEST: Mutex<Option<Request>> = Mutex::new(None);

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
    if !matches!(bridge.open_url(url.as_str()).await, Ok(true)) { return Outcome::Rejected; }
    let wait = async {
        loop {
            let result = REQUEST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|r| r.outcome.clone());
            if let Some(result) = result {
                if matches!(bridge.is_foreground().await, Ok(true)) { return result; }
            }
            sleep(Duration::from_secs(1)).await;
        }
    };
    timeout(WAIT, wait).await.unwrap_or(Outcome::Unknown)
}

pub async fn initialize(home: &Path) -> Result<()> {
    web::on_network_callback(receive);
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
    ui::status("正在检测三合一网络助手（不修改网络）");
    let result = run("check").await;
    if result == Outcome::Verified {
        VERIFIED.store(true, Ordering::Relaxed);
        ui::ok("已检测到网络助手，将直接使用");
        return Ok(true);
    }
    if result == Outcome::Cancelled { return Err(Fail::by_user("已取消网络助手检测。")); }
    if result != Outcome::Missing {
        ui::note("尚未确认网络助手的版本或执行结果，将显示手动操作步骤；这不表示助手未添加。");
        return Ok(false);
    }
    add_missing_helper().await
}

async fn add_missing_helper() -> Result<bool> {
    let options = ["添加网络助手", "使用手动操作"].map(str::to_owned);
    if ui::choose("未找到三合一网络助手", &options) != Some(0) { return Ok(false); }
    if !matches!(Bridge::from_env().open_url(INSTALL_URL).await, Ok(true)) {
        ui::link("添加三合一网络助手", INSTALL_URL);
        return Ok(false);
    }
    if !ui::get_ready("添加后返回 Open Minis", &["在系统快捷指令中点“添加快捷指令”，保留名称“三合一网络助手”。"],
                      &["已有助手无需重复添加；取消或超时可重试检测。"], "已添加，重新检测") { return Ok(false); }
    let ready = run("check").await == Outcome::Verified;
    VERIFIED.store(ready, Ordering::Relaxed);
    Ok(ready)
}

/// Returns false only when the user can safely follow the existing manual path.
pub async fn prepare() -> Result<bool> {
    if web::page().is_none() || !ensure_ready().await? { return Ok(false); }
    let Some(path) = PENDING_FILE.get() else { return Ok(false); };
    std::fs::write(path, "tunnel-restore\n").map_err(|error| Fail::new("无法保存网络恢复状态，未改变网络。", error.to_string()))?;
    ui::status("正在调用网络助手准备本机连接");
    match run("tunnel-prepare").await {
        Outcome::Verified => Ok(true),
        Outcome::Rejected => { clear_pending(); Ok(false) }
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
}
