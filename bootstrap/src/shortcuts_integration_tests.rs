//! Exercise the real bridge subprocesses, HTTP callbacks and page prompts in
//! isolated test processes. iOS radio operations are the only simulated edge.
use super::*;
use std::process::{Command, Stdio};
use std::time::Instant;
use std::io::Write;

const CHILD: &str = "SIBOOT_HELPER_TEST_CHILD";
const TEST: &str = "shortcuts::integration_tests::helper_install_prepare_restore_round_trip";

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct PageDriver(std::process::Child);
impl Drop for PageDriver {
    fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
}

#[test]
fn helper_install_prepare_restore_round_trip() {
    if let Ok(mode) = std::env::var(CHILD) {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
            .block_on(round_trip(&mode));
        return;
    }
    for mode in ["installed-helper", "missing-helper", "missing-without-callback", "incompatible-helper", "native-launch-refused",
        "immediate-manual", "immediate-add", "retry-late", "sharing-verified", "blocked-launch",
        "wifi-stale-recovery", "wifi-unavailable-service", "wifi-first-pairing", "wifi-search-timeout",
        "wifi-moved-service", "wifi-pairing-handshake",
        "wired-stale-recovery", "unknown-network", "cellular-to-wifi", "cellular-to-wifi-before-prepare",
        "cellular-to-unknown-before-prepare", "cellular-to-wifi-on-retry", "cellular-to-wired-manual",
        "cellular-unavailable-service"] {
        let mut child = Command::new(std::env::current_exe().unwrap()).args(["--exact", TEST, "--nocapture"])
            .env(CHILD, mode).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(75);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if child.try_wait().unwrap().is_none() { let _ = child.kill(); }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{mode}\n{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }
}

async fn round_trip(mode: &str) {
    let scratch = Scratch(std::env::temp_dir().join(format!("siboot-helper-{}", Uuid::new_v4())));
    let home = &scratch.0;
    let bin = crate::fake_iphone::minis_stub(home);
    let ordinary = mode.starts_with("wifi-") || mode.starts_with("wired-") || mode == "unknown-network";
    let stale = ordinary && mode != "wifi-unavailable-service";
    let path = if mode.starts_with("wifi-") { "wifi" } else if mode.starts_with("wired-") { "wired" }
        else if mode == "unknown-network" { "unknown" } else { "cellular" };
    std::fs::write(home.join("internet-path"), path).unwrap();
    if stale { std::fs::write(home.join("network-assistant-pending-v1"), "tunnel-restore\n").unwrap(); }
    let script = include_str!("../tests/network_helper_bridge.py");
    std::fs::write(bin.join("apple-open"), script).unwrap();
    std::fs::write(home.join("mode"), mode).unwrap();
    std::fs::write(home.join("pairing"), "saved pairing fixture").unwrap();
    std::fs::write(home.join("certificate.p12"), "saved certificate fixture").unwrap();
    let ipa = home.join("fixture.ipa");
    let mut archive = zip::ZipWriter::new(std::fs::File::create(&ipa).unwrap());
    archive.start_file(HELPER_MEMBER, zip::write::SimpleFileOptions::default()).unwrap();
    archive.write_all(b"AEA1signed-shortcut-fixture").unwrap();
    archive.finish().unwrap();
    if matches!(mode, "installed-helper" | "native-launch-refused" | "retry-late" | "sharing-verified" |
        "cellular-to-wifi" | "cellular-to-wifi-before-prepare" | "cellular-to-unknown-before-prepare" |
        "cellular-unavailable-service") {
        std::fs::write(home.join("installed"), "yes").unwrap();
    }
    if mode == "incompatible-helper" { std::fs::write(home.join("installed"), "outdated").unwrap(); }
    std::env::set_var("SIBOOT_MINIS_BIN", &bin);
    let url = web::start().unwrap();
    ui::plan(&["连接设备"], 1);
    ui::step(1, "连接设备");
    let _driver = PageDriver(Command::new("python3").arg("-c").arg(include_str!("../tests/network_helper_page.py"))
        .args([url.as_str(), home.to_str().unwrap()]).stdin(Stdio::null()).spawn().unwrap());
    initialize(home, ipa.to_str()).await.unwrap();
    if ordinary {
        assert_eq!(has_pending(), stale);
        assert!(!CHANGED_THIS_RUN.load(Ordering::Relaxed));
        assert!(!prepare().await.unwrap(), "ordinary networks must not even check the shortcut");
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = reservation.local_addr().unwrap();
        drop(reservation);
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = other.local_addr().unwrap().port();
        drop(other);
        let mut device = if mode == "wifi-search-timeout" {
            crate::preflight::tests::incomplete_device(addr, port)
        } else { crate::preflight::Device::isolated(addr) };
        // The same entry as preflight::run, including its final stop decision.
        // A saved pairing and a missing service used to stop Wi-Fi here.
        device.prepare_pairing(crate::Command::All, mode != "wifi-first-pairing", None).await.unwrap();
        assert_eq!(device.answered(), None);
        if mode == "wifi-search-timeout" { assert!(device.missed().contains("search reached")); }
        // Diagnostic failure is still reported; it must not open the helper.
        assert!(device.prepare_pairing(crate::Command::Check, true, None).await.is_err());
        assert!(crate::pairing::can_pair_here(&Bridge::from_env()).await.is_ok());
        if mode == "wifi-pairing-handshake" {
            crate::pairing::tests::pair_after_missing_service(home).await;
        }
        // A delayed listener can return without replacing the saved record.
        let service = tokio::net::TcpListener::bind(if mode == "wifi-moved-service" {
            "127.0.0.1:0".parse().unwrap()
        } else { addr }).await.unwrap();
        let found = service.local_addr().unwrap();
        if mode == "wifi-moved-service" {
            device = crate::preflight::tests::paced_device(addr, port, found.port());
        }
        crate::preflight::tests::serve_pairing(service);
        assert_eq!(device.reconnect_saved().await.unwrap(), Some(found));
        assert_eq!(device.recover_mobile_data(true).await.unwrap(), Some(found));
        device.prepare_pairing(crate::Command::All, true, None).await.unwrap();
        assert_eq!(device.answered(), Some(found));
        crate::mobile::require_internet(crate::mobile::Need::SignIn).await.unwrap();
        crate::mobile::require_internet(crate::mobile::Need::Signing).await.unwrap();
        restore().await.unwrap();
        finish().await;
        finish_on_stop();
        assert!(!home.join("helper-calls").exists());
        assert!(!home.join("airplane").exists() && !home.join("wifi-off").exists());
        assert_eq!(has_pending(), stale);
        assert!(!crate::mobile::is_on());
        assert!(!crate::mobile::needs_network_reminder());
        assert!(ui::recorded().iter().all(|line| !line.contains("飞行模式") && !line.contains("网络助手")));
        assert_eq!(std::fs::read_to_string(home.join("pairing")).unwrap(), "saved pairing fixture");
        assert_eq!(std::fs::read_to_string(home.join("certificate.p12")).unwrap(), "saved certificate fixture");
        return;
    }
    if matches!(mode, "cellular-to-wifi-before-prepare" | "cellular-to-unknown-before-prepare"
        | "cellular-to-wifi-on-retry" | "cellular-to-wired-manual") {
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = reservation.local_addr().unwrap();
        drop(reservation);
        let mut device = crate::preflight::Device::isolated(addr);
        device.prepare_pairing(crate::Command::All, true, None).await.unwrap();
        assert_eq!(device.answered(), None);
        assert!(!crate::mobile::is_on() && !has_pending());
        assert!(!home.join("airplane").exists() && !home.join("wifi-off").exists());
        assert_eq!(std::fs::read_to_string(home.join("helper-calls")).unwrap(), "check\n");
        finish().await;
        return;
    }
    let started = Instant::now();
    if mode == "immediate-manual" {
        assert!(!ensure_ready().await.unwrap());
        wait_for_file(&home.join("expired-check")).await;
        assert!(started.elapsed() < CHECK_WAIT);
        assert_eq!(std::fs::read_to_string(home.join("helper-calls")).unwrap(), "check\n");
        assert!(!has_pending() && !home.join("airplane").exists());
        assert!(REQUEST.lock().unwrap().is_none());
        assert!(INSTALL_HANDOFF.lock().unwrap().is_none());
        return;
    }

    // The service starts only after the helper has actually prepared the radio.
    let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = reservation.local_addr().unwrap();
    drop(reservation);
    let radio = home.join("airplane");
    let unavailable = mode == "cellular-unavailable-service";
    let listener = tokio::spawn(async move {
        while !radio.exists() { sleep(Duration::from_millis(20)).await; }
        if !unavailable {
            crate::preflight::tests::serve_pairing(tokio::net::TcpListener::bind(addr).await.unwrap());
        }
    });
    let mut device = crate::preflight::Device::isolated(addr);
    let prepared = device.prepare_pairing(crate::Command::All, true, None).await;
    if unavailable {
        let failure = prepared.unwrap_err();
        assert!(failure.keep_pairing);
        assert_eq!(failure.advice, crate::preflight::SERVICE_UNAVAILABLE);
        crate::preflight::continue_after_discovery(Err(failure), crate::Command::All, true, ui::interactive()).unwrap();
        assert_eq!(device.answered(), None);
    } else {
        prepared.unwrap();
        assert_eq!(device.answered(), Some(addr));
    }
    listener.await.unwrap();
    assert!(has_pending() && home.join("airplane").exists());
    assert!(home.join("wifi-off").exists());
    assert!(crate::mobile::needs_network_reminder());

    if mode == "cellular-to-wifi" {
        std::fs::write(home.join("internet-path"), "wifi").unwrap();
        std::fs::remove_file(home.join("airplane")).unwrap();
        std::fs::remove_file(home.join("wifi-off")).unwrap();
        restore().await.unwrap();
        finish().await;
        finish_on_stop();
        assert!(!crate::mobile::is_on() && !CHANGED_THIS_RUN.load(Ordering::Relaxed));
        assert!(!crate::mobile::needs_network_reminder());
        assert!(has_pending(), "an unconfirmed old record must stay passive");
        assert_eq!(std::fs::read_to_string(home.join("helper-calls")).unwrap(), "check\ntunnel-prepare\n");
        return;
    }

    // Restore uses another real bridge invocation and one-use HTTP receipt.
    restore().await.unwrap();
    assert!(!has_pending() && !home.join("airplane").exists());
    assert!(!crate::mobile::needs_network_reminder());
    let calls = std::fs::read_to_string(home.join("helper-calls")).unwrap();
    let needs_setup = matches!(mode, "missing-helper" | "missing-without-callback" | "incompatible-helper" |
        "immediate-add" | "sharing-verified" | "blocked-launch");
    let expected = if needs_setup {
        "check\ninstall\ncheck\ntunnel-prepare\ntunnel-restore\n"
    } else if mode == "retry-late" { "check\ncheck\ntunnel-prepare\ntunnel-restore\n" }
    else { "check\ntunnel-prepare\ntunnel-restore\n" };
    assert_eq!(calls, expected);
    assert_eq!(std::fs::read_to_string(home.join("initial-choice")).unwrap(), "available-during-check");
    assert_eq!(home.join("setup-choice").exists(), needs_setup);
    if mode == "blocked-launch" { assert!(started.elapsed() < Duration::from_secs(25)); }
    if matches!(mode, "immediate-add" | "retry-late") { assert!(home.join("expired-check").exists()); }
    let tokens = std::fs::read_to_string(home.join("helper-tokens")).unwrap();
    assert_eq!(tokens.lines().count(), tokens.lines().collect::<std::collections::HashSet<_>>().len());
    assert_eq!(std::fs::read_to_string(home.join("pairing")).unwrap(), "saved pairing fixture");
    assert_eq!(std::fs::read_to_string(home.join("certificate.p12")).unwrap(), "saved certificate fixture");
    assert!(REQUEST.lock().unwrap().is_none());
    assert!(INSTALL_HANDOFF.lock().unwrap().is_none());
    assert!(export_installation(&Uuid::new_v4().to_string()).is_none());
    assert!(HELPER_BYTES.lock().unwrap().is_none());
    let expired = std::fs::read_to_string(home.join("export-url")).unwrap();
    assert_eq!(reqwest::get(expired).await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);
}

async fn wait_for_file(path: &Path) {
    timeout(Duration::from_secs(3), async {
        while !path.exists() { sleep(Duration::from_millis(20)).await; }
    }).await.unwrap();
}