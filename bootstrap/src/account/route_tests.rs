//! Exercise the actual HTTP probes and sign-in control flow on loopback.
//! No Apple request, saved file or interactive prompt is used.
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
    let body = r#"{"client_info":"TestClient","user_agent":"ProbeTest"}"#;
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader.get_mut().write_all(response.as_bytes()).await.unwrap();
}

#[derive(Default)]
struct Backend {
    calls: RefCell<Vec<&'static str>>,
    reuse_ok: bool,
    fail_first: bool,
    decline: bool,
}

impl SignIn for Backend {
    type Session = ();
    type Account = u8;

    async fn reuse(&self, _: &SavedToken, generator: AnisetteDataGenerator) -> Attempt<Reuse<(), u8>> {
        self.calls.borrow_mut().push("saved");
        // The mock HTTP server accepts exactly one request. Reading from the
        // selected provider again must therefore be a cache hit.
        assert!(generator.get_client_info().await.is_ok());
        if self.reuse_ok {
            return Ok(Reuse::Opened(()));
        }
        saved_result(Err("Developer error 1100: expired".into()), Some(7))
    }

    async fn prepare(&self, generator: AnisetteDataGenerator, existing: Option<u8>) -> Attempt<u8> {
        assert!(generator.get_client_info().await.is_ok());
        let mut calls = self.calls.borrow_mut();
        if let Some(id) = existing {
            calls.push("same");
            if self.fail_first {
                return Err("anisette: HTTP 502".into());
            }
            return Ok(id);
        }
        calls.push("new");
        Ok(8)
    }

    async fn login(&self, id: u8, expired: bool) -> Result<()> {
        let mut calls = self.calls.borrow_mut();
        assert_eq!(expired, calls.contains(&"saved"));
        assert_eq!(id, if calls.last() == Some(&"same") { 7 } else { 8 });
        calls.push("login");
        if self.decline {
            return Err(login_error("login failed: HTTP 503".into()));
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
    let (a, first) = endpoint().await;
    let (b, second) = endpoint().await;
    let gate = Arc::new(Barrier::new(2));
    let one = tokio::spawn(serve(first, gate.clone(), status));
    let two = tokio::spawn(serve(second, gate, 200));
    let attempt = connect(vec![a.clone(), b.clone()], Path::new("."), saved, backend);
    let result = timeout(Duration::from_secs(6), attempt).await.expect("parallel probes");
    if status == 0 {
        one.abort();
        assert!(one.await.unwrap_err().is_cancelled());
    } else {
        one.await.unwrap();
    }
    two.await.unwrap();
    let (selected, (), how) = result?;
    let preferred = status == 200 && !backend.fail_first;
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
async fn expired_session_keeps_one_account_through_the_prompt() {
    let backend = Backend::default();
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "same", "login"]);
}

#[tokio::test]
async fn unusable_headers_do_not_restart_an_expired_session() {
    let backend = Backend { fail_first: true, ..Default::default() };
    assert!(matches!(run(&backend, cached(), 200).await, Ok(Signed::WithPassword)));
    assert_eq!(*backend.calls.borrow(), ["saved", "same", "new", "login"]);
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
    assert!(route_error(2, "test", "anisette: HTTP 429".into()).is_ok());
    assert!(route_error(2, "test", "Developer error 2160: verify".into()).is_err());
    assert_eq!(failure_kind("login failed: -20970"), "Apple -20970");
    assert_eq!(failure_kind("anisette headers: timed out"), "timeout");
    assert_eq!(failure_kind("HTTP status server error (502 Bad Gateway)"), "HTTP 502");
}