//! Exercise the actual HTTP probes and sign-in control flow on loopback.
//! No Apple request or interactive prompt is used; saved files are synthetic.
use super::*;
use std::cell::RefCell;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use tokio::time::timeout;

async fn endpoint() -> (String, TcpListener) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    (format!("http://{}", listener.local_addr().unwrap()), listener)
}

async fn serve(listener: TcpListener, gate: Arc<Barrier>, status: u16) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("GET /v3/client_info "));
    while line != "\r\n" {
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
    }
    // Both requests must arrive before either can return.
    gate.wait().await;
    if status == 0 {
        std::future::pending::<()>().await;
    }
    let status = if status == 201 {
        tokio::time::sleep(Duration::from_millis(450)).await;
        200
    } else {
        status
    };
    let body = r#"{"client_info":"<Test> <com.apple.AuthKit/1>","user_agent":"ProbeTest"}"#;
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader.get_mut().write_all(response.as_bytes()).await.unwrap();
}

// Same stage and error format as the device log, without account data.
const MISMATCH: &str = "login failed:\n ● Failed to log in to Apple ID\n \
    ● GrandSlam error during initial login request\n ├ apple_account.rs:995\n \
    ● Auth error -29004: This action could not be completed due to possible environment mismatch.";

#[derive(Default)]
struct Backend {
    calls: RefCell<Vec<&'static str>>,
    reuse_ok: bool,
    reuse_second: bool,
    fail_first: bool,
    decline: bool,
    wrong_password: bool,
    mismatches: usize,
    offline_inits: usize,
    previous: bool,
    registrations: &'static [u8],
}

impl SignIn for Backend {
    type Session = ();
    type Account = u8;

    fn registration(&self, _: &u8) -> Option<[u8; 32]> {
        let calls = self.calls.borrow();
        let count = calls.iter().filter(|&&s| matches!(s, "new" | "same")).count();
        self.registrations.get(count - 1).map(|&key| [key; 32])
    }

    async fn reuse(&self, _: &SavedToken, generator: AnisetteDataGenerator) -> Attempt<Reuse<(), u8>> {
        self.calls.borrow_mut().push("saved");
        // The mock HTTP server accepts exactly one request. Reading from the
        // selected provider again must therefore be a cache hit.
        assert!(generator.get_client_info().await.is_ok());
        if self.reuse_ok || (self.reuse_second && self.calls.borrow().len() == 2) {
            return Ok(Reuse::Opened(()));
        }
        saved_result(Err("Developer error 1100: expired".into()), Some(7))
    }

    async fn prepare(&self, generator: AnisetteDataGenerator, existing: Option<u8>) -> Attempt<u8> {
        assert!(generator.get_client_info().await.is_ok());
        let mut calls = self.calls.borrow_mut();
        if let Some(id) = existing {
            calls.push("same");
            if self.fail_first && calls.iter().filter(|&&call| call == "same").count() == 1 {
                return Err("anisette: HTTP 502".into());
            }
            return Ok(id);
        }
        calls.push("new");
        Ok(8)
    }

    async fn login(&self, id: u8, expired: bool, _: &str, started: PromptStarted) -> Result<()> {
        let mut calls = self.calls.borrow_mut();
        if calls.iter().filter(|s| **s == "offline").count() < self.offline_inits {
            calls.push("offline");
            return Err(login_error("Failed to send initial login request: HTTP 503".into()));
        }
        if calls.iter().filter(|s| **s == "init").count() < self.mismatches {
            calls.push("init");
            return Err(login_error(MISMATCH.into()));
        }
        started();
        assert_eq!(expired, calls.contains(&"saved"));
        assert_eq!(id, if calls.last() == Some(&"same") { 7 } else { 8 });
        calls.push("login");
        if self.wrong_password {
            return Err(login_error("Auth error -22406: rejected credentials".into()));
        }
        if self.decline {
            return Err(login_error("Failed to send initial login request: HTTP 503".into()));
        }
        Ok(())
    }
}

fn cached() -> Saved {
    Saved::Usable(SavedToken {
        apple_id: String::new(),
        adsid: String::new(),
        token: String::new(),
        duration: 0,
        expiry: 0,
        saved_at: 0,
    })
}

async fn run(backend: &Backend, saved: Saved, status: u16) -> Result<Signed> {
    run_at(backend, saved, status, Path::new(".")).await
}

async fn run_at(backend: &Backend, saved: Saved, status: u16, storage: &Path) -> Result<Signed> {
    let (a, first) = endpoint().await;
    let (b, second) = endpoint().await;
    let gate = Arc::new(Barrier::new(2));
    let one = tokio::spawn(serve(first, gate.clone(), status));
    let two = tokio::spawn(serve(second, gate, 200));
    let attempt = connect(vec![a.clone(), b.clone()], storage, saved, backend, backend.previous, None);
    let result = timeout(Duration::from_secs(6), attempt).await.expect("parallel probes");
    if status == 0 {
        one.abort();
        assert!(one.await.unwrap_err().is_cancelled());
    } else {
        one.await.unwrap();
    }
    two.await.unwrap();
    let (selected, (), how) = result?;
    let preferred = matches!(status, 200 | 201) && !backend.fail_first && !backend.reuse_second
        && backend.offline_inits == 0 && backend.mismatches == 0;
    assert_eq!(selected, if preferred { a } else { b });
    Ok(how)
}

#[tokio::test]
async fn slow_first_server_does_not_block_a_valid_session() {
    let backend = Backend { reuse_ok: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 0).await, Ok(Signed::WithoutPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved"]);
}

#[tokio::test]
async fn known_provider_outlasts_the_default_grace_period() {
    let backend = Backend { reuse_ok: true, previous: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 201).await, Ok(Signed::WithoutPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved"]);
}

#[tokio::test]
async fn unavailable_previous_provider_does_not_hold_up_the_whole_race() {
    let backend = Backend { reuse_ok: true, previous: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 0).await, Ok(Signed::WithoutPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved"]);
}

#[tokio::test]
async fn initial_mismatch_advances_without_reusing_an_expired_session() {
    let backend = Backend { mismatches: 1, ..Default::default() };
    let result = run(&backend, cached(), 200).await;
    assert!(matches!(result, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "saved", "same", "init", "same", "login"]);
    assert!(route_error("test", "anisette identity: -29004".into()).is_err());
    assert!(!initial_refusal("other error -290040"));
}

#[tokio::test]
async fn expired_session_keeps_one_account_through_the_prompt() {
    let backend = Backend::default();
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "saved", "same", "login"]);
}

#[tokio::test]
async fn unusable_headers_do_not_restart_an_expired_session() {
    let backend = Backend { fail_first: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "saved", "same", "same", "login"]);
}

#[tokio::test]
async fn another_route_reuses_the_saved_session_before_any_password_prompt() {
    let backend = Backend { reuse_second: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithoutPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "saved"]);
}

#[tokio::test]
async fn password_failure_does_not_invalidate_the_saved_session_for_the_next_run() {
    let storage = std::env::temp_dir().join(format!("siboot-reuse-{}", uuid::Uuid::new_v4()));
    let path = apple_session::account_dir(&storage, "fixture").join(SESSION_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = br#"{"apple_id":"fixture","adsid":"fixture","token":"synthetic","duration":0,"expiry":0,"saved_at":0}"#;
    std::fs::write(&path, original).unwrap();
    let first = Backend { wrong_password: true, ..Default::default() };
    let result = run_at(&first, saved_token(&storage, "fixture", unix_now()), 200, &storage).await;
    assert!(matches!(result, Err(error) if error.raw.contains("-22406")));
    assert_eq!(*first.calls.borrow(), ["saved", "saved", "same", "login"]);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let retry = Backend { reuse_second: true, ..Default::default() };
    let result = run_at(&retry, saved_token(&storage, "fixture", unix_now()), 200, &storage).await;
    assert!(matches!(result, Ok(Signed::WithoutPassword)));
    assert_eq!(*retry.calls.borrow(), ["saved", "saved"]);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    std::fs::remove_dir_all(storage).unwrap();
}

#[tokio::test]
async fn failed_metadata_skips_the_bad_server_before_sign_in() {
    let backend = Backend::default();
    assert!(matches!(run(&backend, Saved::None, 502).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["new", "login"]);
}

#[tokio::test]
async fn errors_after_the_prompt_never_resubmit_credentials() {
    let backend = Backend { decline: true, ..Default::default() };
    let result = run(&backend, Saved::None, 200).await;
    assert!(matches!(result, Err(e) if e.advice.contains("HTTP 503")));
    assert_eq!(*backend.calls.borrow(), ["new", "login"]);
}

#[test]
fn distinguish_metadata_errors_apple_refusals_and_url_bag() {
    assert!(needs_url_bag("provision: Unable to find key in URL bag"));
    assert!(!needs_url_bag("Developer error 1100: expired"));
    assert!(!refuses_token("Developer error 11001: other"));
    assert!(route_error("test", "anisette: HTTP 429".into()).is_ok());
    assert!(route_error("test", "Developer error 2160: verify".into()).is_err());
    assert_eq!(failure_kind("login failed: -20970"), "Apple -20970");
    assert_eq!(failure_kind("anisette headers: timed out"), "timeout");
    assert_eq!(failure_kind("HTTP status server error (502 Bad Gateway)"), "HTTP 502");
}

async fn directory_reply(listener: TcpListener, gate: Arc<Barrier>, status: u16, body: String) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("GET /servers.json "));
    while line != "\r\n" {
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        let header = line.to_ascii_lowercase();
        assert!(!header.starts_with("cookie:") && !header.starts_with("authorization:"));
    }
    gate.wait().await;
    if status == 0 {
        std::future::pending::<()>().await;
    }
    let response = format!(
        "HTTP/1.1 {status} List\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = reader.get_mut().write_all(response.as_bytes()).await;
}

#[tokio::test]
async fn directory_recovers_failed_builtin_with_one_cached_probe() {
    let (base, list) = endpoint().await;
    let (initial, first) = endpoint().await;
    let (available, extra) = endpoint().await;
    let gate = Arc::new(Barrier::new(2));
    let body = serde_json::json!({"servers": [
        {"address": initial}, {"address": available}, {"address": format!("{available}/")}
    ]}).to_string();
    let fetch = tokio::spawn(directory_reply(list, gate.clone(), 200, body));
    let builtin = tokio::spawn(serve(first, gate, 502));
    let added = tokio::spawn(serve(extra, Arc::new(Barrier::new(1)), 200));
    let source = format!("{base}/servers.json");
    let backend = Backend::default();
    let result = connect(vec![initial], Path::new("."), Saved::None, &backend, false, Some(&source));
    let (selected, (), how) = timeout(Duration::from_secs(4), result).await.unwrap().unwrap();
    assert_eq!(selected, available);
    assert!(matches!(how, Signed::WithPassword));
    assert_eq!(*backend.calls.borrow(), ["new", "login"]);
    fetch.await.unwrap();
    builtin.await.unwrap();
    added.await.unwrap();
}

#[tokio::test]
async fn slow_directory_never_blocks_a_ready_builtin() {
    let (base, list) = endpoint().await;
    let (initial, first) = endpoint().await;
    let gate = Arc::new(Barrier::new(2));
    let fetch = tokio::spawn(directory_reply(list, gate.clone(), 0, String::new()));
    let builtin = tokio::spawn(serve(first, gate, 200));
    let source = format!("{base}/servers.json");
    let backend = Backend { reuse_ok: true, ..Default::default() };
    let result = connect(vec![initial.clone()], Path::new("."), cached(), &backend, true, Some(&source));
    let (selected, (), how) = timeout(Duration::from_secs(4), result).await.unwrap().unwrap();
    assert_eq!(selected, initial);
    assert!(matches!(how, Signed::WithoutPassword));
    assert_eq!(*backend.calls.borrow(), ["saved"]);
    builtin.await.unwrap();
    fetch.abort();
    assert!(fetch.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn bad_directory_or_incompatible_metadata_never_reaches_login() {
    for (code, body) in [(502, "[]".to_owned()), (200, "{".to_owned()), (200, "x".repeat(131073))] {
        let (base, list) = endpoint().await;
        let fetch = tokio::spawn(directory_reply(list, Arc::new(Barrier::new(1)), code, body));
        let source = format!("{base}/servers.json");
        assert!(directory::fetch(&source).await.is_empty());
        timeout(Duration::from_secs(3), fetch).await.unwrap().unwrap();
    }
    let (base, list) = endpoint().await;
    let (bad, server) = endpoint().await;
    let body = serde_json::json!([{"address":bad},{"address":bad}]).to_string();
    let fetch = tokio::spawn(directory_reply(list, Arc::new(Barrier::new(1)), 200, body));
    let reply = tokio::spawn(async move {
        let (socket, _) = server.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("GET /v3/client_info "));
        while line != "\r\n" {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
        }
        let data = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"client_info\":\"<Android;1> <com.apple.AuthKit/1>\",\"user_agent\":\"test\"}";
        reader.get_mut().write_all(data).await.unwrap();
    });
    let backend = Backend::default();
    let source = format!("{base}/servers.json");
    let result = connect(Vec::new(), Path::new("."), Saved::None, &backend, false, Some(&source));
    let Err(error) = timeout(Duration::from_secs(4), result).await.unwrap() else { panic!("invalid route") };
    assert!(error.advice.contains("any of 1 anisette"));
    assert!(backend.calls.borrow().is_empty());
    fetch.await.unwrap();
    reply.await.unwrap();
}

#[tokio::test]
async fn directory_probes_run_during_preparation_of_an_earlier_route() {
    let (base, list) = endpoint().await;
    let (initial, first) = endpoint().await;
    let (extra, second) = endpoint().await;
    let release = Arc::new(Barrier::new(2));
    let body = serde_json::json!({"servers":[{"address":extra}]}).to_string();
    let fetch = tokio::spawn(directory_reply(list, release.clone(), 200, body));
    let builtin = tokio::spawn(serve(first, Arc::new(Barrier::new(1)), 200));
    let added = tokio::spawn(serve(second, Arc::new(Barrier::new(1)), 200));
    let source = format!("{base}/servers.json");
    let mut probes = probes::Probes::start(vec![initial.clone()], false, Some(&source));
    let first_ready = probes.next(Path::new(".")).await.unwrap();
    assert_eq!(first_ready.0, initial);
    let preparation = async {
        release.wait().await;
        added.await.unwrap();
    };
    timeout(Duration::from_secs(4), probes::during(&mut probes, preparation)).await.unwrap();
    let next = probes.next(Path::new(".")).await.unwrap();
    assert_eq!(next.0, extra);
    assert_eq!(probes.server_count(), 2);
    builtin.await.unwrap();
    fetch.await.unwrap();
}

#[tokio::test]
async fn initial_mismatch_exhausts_each_ready_directory_entry_once() {
    let (base, list) = endpoint().await;
    let (a, first) = endpoint().await;
    let (b, second) = endpoint().await;
    let body = serde_json::json!({"servers":[{"address":a}, {"address":b}]}).to_string();
    let fetch = tokio::spawn(directory_reply(list, Arc::new(Barrier::new(1)), 200, body));
    let gate = Arc::new(Barrier::new(2));
    let one = tokio::spawn(serve(first, gate.clone(), 200));
    let two = tokio::spawn(serve(second, gate, 200));
    let source = format!("{base}/servers.json");
    let backend = Backend { mismatches: 2, ..Default::default() };
    let result = connect(Vec::new(), Path::new("."), Saved::None, &backend, false, Some(&source));
    let err = timeout(Duration::from_secs(4), result).await.unwrap();
    assert!(matches!(err, Err(e) if e.advice.contains("-29004")));
    assert_eq!(*backend.calls.borrow(), ["new", "init", "new", "init"]);
    fetch.await.unwrap();
    one.await.unwrap();
    two.await.unwrap();
}

#[tokio::test]
async fn same_registration_is_skipped_only_after_apple_refuses_init() {
    let refused = Backend { previous: true, registrations: &[1, 1], mismatches: 1, ..Default::default() };
    let result = run(&refused, Saved::None, 201).await;
    assert!(matches!(result, Err(e) if e.advice.contains("-29004")));
    assert_eq!(*refused.calls.borrow(), ["new", "init", "new"]);

    let transient = Backend { previous: true, registrations: &[1, 1], offline_inits: 1, ..Default::default() };
    run(&transient, Saved::None, 201).await.unwrap();
    assert_eq!(*transient.calls.borrow(), ["new", "offline", "new", "login"]);

    let other = Backend { previous: true, registrations: &[1, 2], mismatches: 1, ..Default::default() };
    run(&other, Saved::None, 201).await.unwrap();
    assert_eq!(*other.calls.borrow(), ["new", "init", "new", "login"]);
}

async fn read_plist(listener: TcpListener) -> (String, plist::Dictionary) {
    use tokio::io::AsyncReadExt;
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).await.unwrap() > 0);
        assert!(head.len() < 8192);
    }
    let head = head.to_ascii_lowercase();
    let len: usize = head.lines().find_map(|s| s.strip_prefix("content-length: "))
        .unwrap().parse().unwrap();
    assert!(len < 8192);
    let mut data = vec![0; len];
    reader.read_exact(&mut data).await.unwrap();
    let body = "<plist version=\"1.0\"><dict><key>Response</key><dict/></dict></plist>";
    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
    (head, plist::from_bytes(&data).unwrap())
}

async fn service_exchange(op: &str, serial: Option<&str>) -> (String, plist::Dictionary) {
    use isideload::anisette::AnisetteClientInfo;
    use plist::{Dictionary, Value};
    let (url, listener) = endpoint().await;
    let server = tokio::spawn(read_plist(listener));
    let info = AnisetteClientInfo { client_info: "<Test>".into(), user_agent: "Fixture".into() };
    let mut gs = GrandSlam::without_url_bag(info, false).unwrap();
    gs.client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut request = Dictionary::new();
    request.insert("o".into(), Value::String(op.into()));
    let mut cpd = Dictionary::new();
    if let Some(serial) = serial {
        cpd.insert("X-Apple-I-SRL-NO".into(), Value::String(serial.into()));
    }
    request.insert("cpd".into(), Value::Dictionary(cpd));
    let mut body = Dictionary::new();
    body.insert("Request".into(), Value::Dictionary(request));
    let mut extra = reqwest::header::HeaderMap::new();
    extra.insert("Connection", reqwest::header::HeaderValue::from_static("close"));
    gs.plist_request(&url, &body, Some(extra), false).await.unwrap();
    server.await.unwrap()
}

#[tokio::test]
async fn provisioning_and_login_share_the_open_minis_profile() {
    use isideload::anisette::remote_v3::{PROVISIONING_SERIAL, RemoteV3AnisetteProvider, state::AnisetteState};
    for serial in [Some(PROVISIONING_SERIAL), None] {
        let state = AnisetteState {
            serial_number: serial.map(str::to_owned),
            ..AnisetteState::new()
        };
        let headers = RemoteV3AnisetteProvider::provisioning_headers(&state).await.unwrap();
        let (login, _) = service_exchange("init", state.serial_number.as_deref()).await;
        let count = usize::from(serial.is_some());
        assert_eq!(headers.get_all("X-Apple-I-SRL-NO").iter().count(), count);
        assert_eq!(login.matches("x-apple-i-srl-no:").count(), count);
        if let Some(serial) = serial {
            assert_eq!(headers["X-Apple-I-SRL-NO"].to_str().unwrap(), serial);
            let lower = serial.to_ascii_lowercase();
            assert!(login.contains(&format!("\r\nx-apple-i-srl-no: {lower}\r\n")));
        }
        assert!(headers.contains_key("X-Mme-Device-Id"));
        assert!(headers.contains_key("X-Apple-I-MD-LU"));
        assert!(!headers.contains_key("X-Apple-Client-App-Name"));
    }
}

#[tokio::test]
async fn old_registrations_stay_available_for_saved_sessions_only() {
    use isideload::anisette::{AnisetteClientInfo, AnisetteProvider};
    use isideload::anisette::remote_v3::{RemoteV3AnisetteProvider, state::AnisetteState};
    use isideload::util::storage::{InMemoryStorage, SideloadingStorage};
    let url = "http://127.0.0.1:1";
    for (modern, matches) in [(false, true), (true, false), (true, true)] {
        let storage = InMemoryStorage::new();
        let mut slots = serde_json::json!({
            "servers": { (url): "anisette_state" },
            "provisioned_as": { "anisette_state": if matches { "Fixture" } else { "Old" } }
        });
        if modern {
            slots["siboot_profile_v1"] = serde_json::json!(["anisette_state"]);
        }
        storage.store_data("anisette_slots.json", &serde_json::to_vec(&slots).unwrap()).unwrap();
        let state = AnisetteState {
            keychain_identifier: [1; 16],
            adi_pb: Some(vec![1, 2]),
            serial_number: None,
        };
        let mut data = Vec::new();
        plist::to_writer_xml(&mut data, &state).unwrap();
        storage.store_data("anisette_state", &data).unwrap();
        let info = AnisetteClientInfo { client_info: "Fixture".into(), user_agent: "Fixture".into() };
        let mut provider = RemoteV3AnisetteProvider::new(url, Box::new(storage), "0".into()).unwrap()
            .with_public_info(reqwest::Client::new(), info);
        let gs = Arc::new(GrandSlam::without_url_bag(provider.get_client_info().await.unwrap(), false).unwrap());
        provider.provision(gs.clone(), false).await.unwrap();
        assert_eq!(provider.state_key(), Some("anisette_state"));
        provider.require_current_mac_identity();
        // An empty URL bag stops any new registration before a network request.
        let result = provider.provision(gs, false).await;
        assert_eq!(result.is_ok(), modern && matches);
        assert_eq!(provider.state_key().is_some(), modern && matches);
    }
}

#[tokio::test]
async fn apple_wire_format_keeps_siboot_and_limits_fields_to_sign_in() {
    for op in ["init", "complete", "apptokens", "provision"] {
        let service = op != "provision";
        let exchange = service_exchange(op, service.then_some("FixtureSerial"));
        let (head, request) = timeout(Duration::from_secs(5), exchange).await.unwrap();
        assert!(head.contains("\r\nconnection: close\r\n"));
        assert_eq!(head.contains("\r\nx-apple-client-app-name: siboot\r\n"), service);
        assert_eq!(head.contains("\r\nx-apple-i-srl-no: fixtureserial\r\n"), service);
        assert_eq!(head.matches("x-apple-i-srl-no:").count(), usize::from(service));
        assert!(!head.contains("x-apple-i-client-bundle-id:"));
        let params = request["Request"].as_dictionary().unwrap();
        assert_eq!(params["o"].as_string(), Some(op));
        let cpd = params["cpd"].as_dictionary().unwrap();
        assert_eq!(cpd.get("capp").and_then(plist::Value::as_string), service.then_some("siboot"));
        assert!(!cpd.contains_key("X-Apple-I-SRL-NO"));
    }
}

#[tokio::test]
async fn device_503_then_mismatch_advances_to_third_route() {
    let (a, first) = endpoint().await;
    let (b, second) = endpoint().await;
    let (c, third) = endpoint().await;
    let gate = Arc::new(Barrier::new(3));
    let one = tokio::spawn(serve(first, gate.clone(), 200));
    let two = tokio::spawn(serve(second, gate.clone(), 200));
    let three = tokio::spawn(serve(third, gate, 201));
    let backend = Backend { offline_inits: 1, mismatches: 1, ..Default::default() };
    let routes = vec![a, b, c.clone()];
    let attempt = connect(routes, Path::new("."), Saved::None, &backend, true, None);
    let (selected, (), _) = timeout(Duration::from_secs(5), attempt).await.unwrap().unwrap();
    assert_eq!(selected, c);
    assert_eq!(*backend.calls.borrow(), ["new", "offline", "new", "init", "new", "login"]);
    one.await.unwrap();
    two.await.unwrap();
    three.await.unwrap();
}

#[test]
fn only_initial_environment_mismatch_before_password_is_retryable() {
    let step = |raw: &str, prompted| login_step::<()>(Err(login_error(raw.into())), prompted);
    assert!(matches!(step(MISMATCH, false), Ok(LoginStep::Retry(_))));
    assert!(step(MISMATCH, true).is_err());
    for code in ["-20970", "-20101", "-22406", "-20209", "-290040"] {
        assert!(step(&MISMATCH.replace("-29004", code), false).is_err());
    }
    for reason in ["HTTP 429", "2FA", "Developer error 2160", "too many requests"] {
        assert!(step(&format!("{MISMATCH} {reason}"), false).is_err());
    }
    assert!(step(&MISMATCH.replace("initial login", "complete login"), false).is_err());
    assert!(login_step::<()>(Err(Fail::by_user(MISMATCH)), false).is_err());
}

#[tokio::test]
async fn failed_init_uses_the_remaining_probe_without_restarting() {
    let backend = Backend { offline_inits: 1, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "saved", "same", "offline", "same", "login"]);
}

#[tokio::test]
async fn exhausted_init_attempts_each_ready_route_once() {
    let backend = Backend { offline_inits: 2, ..Default::default() };
    let error = run(&backend, Saved::None, 200).await;
    assert!(matches!(error, Err(f) if f.raw.contains("503") && f.advice.contains("2 anisette")));
    assert_eq!(*backend.calls.borrow(), ["new", "offline", "new", "offline"]);
}

#[tokio::test]
async fn an_init_deadline_only_applies_before_the_prompt() {
    let mut probes = probes::Probes::start(Vec::new(), false, None);
    let limit = Duration::from_millis(15);
    let parked = |_| std::future::pending::<Result<()>>();
    let failed = probes::initial_with_limit(&mut probes, parked, limit).await.unwrap();
    assert!(matches!(failed, LoginStep::Retry(error) if error.contains("timed out")));
    let prompt = |started: PromptStarted| async move {
        started();
        tokio::time::sleep(limit * 3).await;
        Err::<(), _>(login_error("Failed to send initial login request: HTTP 503".into()))
    };
    let failed = probes::initial_with_limit(&mut probes, prompt, limit).await;
    assert!(matches!(failed, Err(f) if f.raw.contains("503")));
}

#[tokio::test]
async fn new_directory_route_can_replace_a_disconnected_initial_request() {
    let (base, list) = endpoint().await;
    let (a, first) = endpoint().await;
    let (b, second) = endpoint().await;
    let body = serde_json::json!({"servers":[{"address":a},{"address":b}]}).to_string();
    let gate = Arc::new(Barrier::new(2));
    let fetch = tokio::spawn(directory_reply(list, gate.clone(), 200, body));
    let one = tokio::spawn(serve(first, gate, 200));
    let two = tokio::spawn(serve(second, Arc::new(Barrier::new(1)), 201));
    let source = format!("{base}/servers.json");
    let backend = Backend { offline_inits: 1, ..Default::default() };
    let attempt = connect(vec![a], Path::new("."), Saved::None, &backend, false, Some(&source));
    let (selected, (), _) = timeout(Duration::from_secs(5), attempt).await.unwrap().unwrap();
    assert_eq!(selected, b);
    assert_eq!(*backend.calls.borrow(), ["new", "offline", "new", "login"]);
    fetch.await.unwrap();
    one.await.unwrap();
    two.await.unwrap();
}

#[test]
fn a_late_network_error_keeps_the_apple_result() {
    let mut failure = None;
    remember_failure(&mut failure, "HTTP 503".into());
    remember_failure(&mut failure, MISMATCH.into());
    remember_failure(&mut failure, "anisette headers: timed out".into());
    assert_eq!(failure.as_deref(), Some(MISMATCH));
}

#[tokio::test]
async fn slow_seventh_route_survives_six_failed_initial_requests() {
    let mut servers = Vec::new();
    let mut jobs = Vec::new();
    let gate = Arc::new(Barrier::new(7));
    for status in [200, 200, 200, 200, 200, 200, 201] {
        let (url, listener) = endpoint().await;
        servers.push(url);
        jobs.push(tokio::spawn(serve(listener, gate.clone(), status)));
    }
    let slow = servers[6].clone();
    let backend = Backend { offline_inits: 1, mismatches: 5, ..Default::default() };
    let attempt = connect(servers, Path::new("."), Saved::None, &backend, false, None);
    let (selected, (), _) = timeout(Duration::from_secs(6), attempt).await.unwrap().unwrap();
    assert_eq!(selected, slow);
    assert_eq!(*backend.calls.borrow(), [
        "new", "offline", "new", "init", "new", "init", "new", "init",
        "new", "init", "new", "init", "new", "login",
    ]);
    for job in jobs {
        job.await.unwrap();
    }
}

#[tokio::test]
async fn timeout_rechecks_only_public_metadata_once() {
    for community in [true, false] {
        let (url, listener) = endpoint().await;
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(first);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /v3/client_info "));
            // Leave the first request unanswered until the second one completes.
            serve(listener, Arc::new(Barrier::new(1)), 200).await;
        });
        let work = probes::probe(&url, community, Duration::from_millis(800));
        let (result, retried) = timeout(Duration::from_secs(4), work).await.unwrap();
        assert!(retried && result.is_ok());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn two_metadata_timeouts_stop_without_a_third_request() {
    let (url, listener) = endpoint().await;
    let work = probes::probe(&url, true, Duration::from_millis(500));
    let (result, retried) = timeout(Duration::from_secs(3), work).await.unwrap();
    assert!(retried && matches!(result, Err(s) if s.contains("timed out")));
    drop(listener);
}

#[tokio::test]
async fn an_http_error_does_not_restart_a_public_probe() {
    let (url, listener) = endpoint().await;
    let server = tokio::spawn(serve(listener, Arc::new(Barrier::new(1)), 404));
    let (result, retried) = probes::probe(&url, true, Duration::from_secs(3)).await;
    assert!(!retried && matches!(result, Err(s) if s.ends_with("HTTP 404")));
    server.await.unwrap();
}

// Called by the pairing restart test with an isolated installation directory.
pub(crate) async fn fail_before_password(home: &Path) {
    let (server, listener) = endpoint().await;
    let request = tokio::spawn(serve(listener, Arc::new(Barrier::new(1)), 200));
    let backend = Backend { mismatches: 1, ..Default::default() };
    let storage = home.join("isideload");
    std::fs::create_dir_all(&storage).unwrap();
    let failed = connect(vec![server], &storage, Saved::None, &backend, false, None).await;
    assert!(matches!(failed, Err(e) if e.advice.contains("-29004") && !e.by_user));
    assert_eq!(*backend.calls.borrow(), ["new", "init"]);
    request.await.unwrap();
}