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
        "immediate-manual", "immediate-add", "retry-late", "sharing-verified", "blocked-launch"] {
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
    if matches!(mode, "installed-helper" | "native-launch-refused" | "retry-late" | "sharing-verified") {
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
    let listener = tokio::spawn(async move {
        while !radio.exists() { sleep(Duration::from_millis(20)).await; }
        crate::preflight::tests::serve_pairing(tokio::net::TcpListener::bind(addr).await.unwrap());
    });
    let mut device = crate::preflight::Device::isolated(addr);
    assert_eq!(device.look_for_recovery(true).await.unwrap(), None);
    assert_eq!(device.recover_mobile_data(true).await.unwrap(), Some(addr));
    listener.await.unwrap();
    assert!(has_pending() && home.join("airplane").exists());
    assert!(home.join("wifi-off").exists());

    // Restore uses another real bridge invocation and one-use HTTP receipt.
    restore().await.unwrap();
    assert!(!has_pending() && !home.join("airplane").exists());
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
