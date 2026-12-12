//! Mobile Data Mode (beta): siboot on mobile data, without Wi-Fi.
//!
//! On mobile data, the remote pairing listener can temporarily refuse new
//! connections while other listeners remain open. Rediscover the pairing
//! service after a short retry, even while cellular internet still works.
//! Keep a working tunnel through sign-in and signing, then reuse it to install.
//!
//! iSH's interface list is not the iPhone's network state. Minis's native
//! connection resolver reports the selected host interface instead. Only an
//! unambiguous cellular path permits cellular recovery and its instructions.
//! Wi-Fi, wired and unknown paths keep the ordinary connection flow.
//! Internet loss only triggers another search; it never proves a local
//! connection or tells us which setting the user changed.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Mutex, atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering}};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::fail::{Fail, Result};
use crate::bridge::{Bridge, InternetPath};
use crate::{preflight, tunnel, ui};

/// Automatic recovery preserves the tunnel from step 3 for step 6.
static ON: AtomicBool = AtomicBool::new(false);
static NETWORK: AtomicU8 = AtomicU8::new(InternetPath::Unknown as u8);
static OBSERVED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static GUIDE_ON: AtomicBool = AtomicBool::new(false);
/// How often internet recovery needed guidance.
static ASKED_OFF: AtomicUsize = AtomicUsize::new(0);
static ASKED_ON: AtomicUsize = AtomicUsize::new(0);
/// What became of the tunnel kept through sign-in and signing: 0 not tried,
/// 1 it still answered, 2 it had closed.
static KEPT: AtomicU8 = AtomicU8::new(0);

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn network_is_cellular() -> bool { NETWORK.load(Ordering::Relaxed) == InternetPath::Cellular as u8 }
pub fn network_is_wifi() -> bool { NETWORK.load(Ordering::Relaxed) == InternetPath::Wifi as u8 }

// A bound UDP port alone says nothing about which VPN serves this device.
pub fn wireguard_active() -> bool {
    let (state, seen) = crate::wireguard::status();
    state == crate::wireguard::STATUS_ANSWERING && seen.is_some_and(|age| age < Duration::from_secs(15))
}

pub fn check_recovery_transport() -> Result<()> {
    recovery_transport(network_is_cellular(), wireguard_active())
}

fn recovery_transport(cellular: bool, wireguard: bool) -> Result<()> {
    if !cellular || !wireguard { return Ok(()); }
    Err(Fail {
        keep_pairing: true,
        ..Fail::new("WireGuard 无法在飞行模式下保持连接，请切换至 Wi-Fi 后重试。",
                    "Mobile Data Mode unavailable over WireGuard")
    })
}

pub async fn refresh_network() -> InternetPath {
    let path = Bridge::from_env().internet_path().await;
    NETWORK.store(path as u8, Ordering::Relaxed);
    *OBSERVED_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    ui::detail(&format!("native internet connection path: {path:?}"));
    let ordinary = matches!(path, InternetPath::Wifi | InternetPath::Wired)
        || (path == InternetPath::Unknown && !needs_network_reminder());
    if ordinary {
        ON.store(false, Ordering::Relaxed);
        ui::clear_stop_note();
        if GUIDE_ON.swap(false, Ordering::Relaxed) {
            ui::guide_gone();
            ui::status("正在检查本机连接");
        }
    }
    path
}

/// A synchronous reminder, including exits that cannot await network cleanup.
pub const RESTORE_NETWORK: &str = "若已开启飞行模式或关闭蜂窝数据，请恢复原设置。";

const CONTROL_CENTER: &str = "Open Control Center: swipe down from the top-right corner of the screen.";
const COME_BACK: &str = "Come back to Minis. siboot carries on by itself.";

/// Keep a verified cellular connection; a failed port never enables the mode.
pub fn enable() {
    if !network_is_cellular() { return; }
    if !ON.swap(true, Ordering::Relaxed) {
        ui::detail("automatic connection recovery enabled; the working tunnel will be kept");
    }
}

/// A refused connection after recovery needs another local connection check.
pub fn not_mobile_data(f: Fail) -> Fail {
    if !f.refused {
        return f;
    }
    Fail {
        advice: "This iPhone still refuses the local connection after retrying. Check \
                 LocalDevVPN and Developer Mode, then run siboot again."
            .into(),
        ..f
    }
}

/// What connection recovery observed.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// The iPhone answered the pairing protocol.
    Answers,
    /// The old port is not ready. Discover other ports or pair first. This
    /// decision must never depend on internet access disappearing.
    Rediscover,
}

/// How the waits go: kept apart so tests can wait less.
pub struct Waits {
    /// Between dials of the iPhone.
    pub dial_every: Duration,
    /// How long one dial may take.
    pub dial: Duration,
    /// Between checks of the internet.
    pub online_every: Duration,
    /// A brief retry of the old port before discovering its replacement.
    pub rediscover: Duration,
    /// Give transient network changes time to recover before asking the user.
    pub automatic: Duration,
    /// Give the visible cellular instructions time before one final search.
    pub guided: Duration,
    /// How long siboot waits for the user at most.
    pub longest: Duration,
}

pub const WAITS: Waits = Waits {
    dial_every: Duration::from_secs(3),
    dial: Duration::from_secs(3),
    online_every: Duration::from_secs(5),
    rediscover: Duration::from_secs(8),
    automatic: Duration::from_secs(15),
    guided: Duration::from_secs(30),
    longest: Duration::from_secs(60),
};

/// Retry the previous endpoint briefly, then let discovery run unconditionally.
/// No Apple requests, network-setting inference, or manual confirmation here.
pub async fn retry_connection(addr: SocketAddr) -> Seen {
    retry_connection_with(addr, &WAITS).await
}

async fn retry_connection_with(addr: SocketAddr, waits: &Waits) -> Seen {
    ui::status("restoring the local connection automatically; please wait");
    let retry = async {
        loop {
            let attempt = async {
                let stream = TcpStream::connect(addr).await.ok()?;
                preflight::handshake(stream).await.ok()
            };
            if matches!(timeout(waits.dial, attempt).await, Ok(Some(_))) {
                return Seen::Answers;
            }
            tokio::time::sleep(waits.dial_every).await;
        }
    };
    let seen = timeout(waits.rediscover, retry).await.unwrap_or(Seen::Rediscover);
    if seen == Seen::Rediscover {
        ui::detail(&format!("{addr} is not ready; rediscovering without waiting for internet loss"));
    }
    seen
}

/// Keep the instructions visible during both the wait and the final search.
pub struct ConnectionGuide;

impl Drop for ConnectionGuide {
    fn drop(&mut self) {
        GUIDE_ON.store(false, Ordering::Relaxed);
        ui::guide_gone();
    }
}

pub fn connection_help() -> ConnectionGuide {
    if !network_is_cellular() { return ConnectionGuide; }
    GUIDE_ON.store(true, Ordering::Relaxed);
    ui::stop_note(RESTORE_NETWORK);
    ASKED_ON.fetch_add(1, Ordering::Relaxed);
    ui::show_guide(
        "Restore the local pairing connection",
        &[
            "If you are using only mobile data, open Control Center and turn on Airplane Mode. Keep Wi-Fi off and LocalDevVPN connected.",
            "Return to Open Minis. Keep Airplane Mode on until siboot asks you to restore internet access after opening the local tunnel.",
        ],
        &[
            "连接成功后自动继续。",
        ],
    );
    ui::status("waiting for the local connection; follow the steps below");
    ConnectionGuide
}

/// Low-rate checks while the instructions are visible. Even when internet
/// access never disappears, hand back for a final search at a hard deadline.
/// An offline result is only a reason to rediscover, never a successful probe.
pub async fn wait_for_connection<T, P, PF, O, OF>(
    waits: &Waits,
    probe: P,
    online: O,
) -> Option<T>
where
    P: Fn() -> PF,
    PF: Future<Output = Option<T>>,
    O: Fn() -> OF,
    OF: Future<Output = bool>,
{
    let wait = async {
        let mut offline_since: Option<Instant> = None;
        loop {
            if let Some(found) = probe().await { return Some(found); }
            if online().await {
                offline_since = None;
            } else {
                offline_since.get_or_insert_with(Instant::now);
            }
            if offline_since.is_some_and(|since| since.elapsed() >= waits.rediscover) {
                return None;
            }
            tokio::time::sleep(waits.online_every).await;
        }
    };
    timeout(waits.guided, wait).await.unwrap_or(None)
}

/// What needs the internet next, said while asking for Airplane Mode off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    SignIn,
    Signing,
}

impl Need {
    fn sentence(self) -> &'static str {
        match self {
            Need::SignIn => {
                "siboot signs in to your Apple Account next, which needs the internet. Its \
                 connection to this iPhone stays open meanwhile."
            }
            Need::Signing => "siboot signs SideInstaller next, which needs the internet.",
        }
    }
}

/// Wait for internet access, with manual guidance only after automatic retries.
pub async fn require_internet(need: Need) -> Result<()> {
    crate::shortcuts::restore().await?;
    let waits = Waits {
        automatic: if ASKED_ON.load(Ordering::Relaxed) > 0 { Duration::ZERO } else { WAITS.automatic },
        ..WAITS
    };
    require_internet_with(need, is_on(), &waits, online, show_internet_help).await
}

fn show_internet_help(need: Need) {
    if !network_is_cellular() { return; }
    GUIDE_ON.store(true, Ordering::Relaxed);
    ASKED_OFF.fetch_add(1, Ordering::Relaxed);
    ui::show_guide(
        "Restore internet access",
        &[
            CONTROL_CENTER,
            "If Airplane Mode is on, turn it off. Check that mobile data or Wi-Fi can access \
             the internet, and leave LocalDevVPN connected.",
            COME_BACK,
        ],
        &[need.sentence()],
    );
    ui::status("waiting for internet access; follow the steps below");
}

/// `require_internet`, with whether the mode is `on` given.
pub async fn require_internet_with<F, Fut, H>(
    need: Need,
    on: bool,
    waits: &Waits,
    online: F,
    show_help: H,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
    H: FnOnce(Need),
{
    if !on {
        return Ok(());
    }
    let started = Instant::now();
    let mut help = Some(show_help);
    let wait = async {
        if online().await { return; }
        ui::status("restoring internet access automatically; please wait");
        loop {
            tokio::time::sleep(waits.online_every).await;
            if online().await { return; }
            if started.elapsed() >= waits.automatic {
                if let Some(show_help) = help.take() {
                    show_help(need);
                }
            }
        }
    };
    let outcome = timeout(waits.longest, wait).await.map_err(|_| Fail::new(
        format!(
            "The internet didn't come back within {} minutes. Check the internet connection and try again.",
            waits.longest.as_secs() / 60
        ),
        "Apple's sign-in server never answered",
    ));
    if help.is_none() {
        ui::guide_gone();
    }
    if outcome.is_ok() {
        ui::ok("Apple's sign-in server is reachable again");
    }
    outcome
}

/// Step 6 in Mobile Data Mode: the tunnel kept through sign-in and signing,
/// while it still answers. None when a new one has to be opened.
pub async fn reuse(kept: Option<tunnel::Connection>) -> Option<tunnel::Connection> {
    let mut kept = kept?;
    ui::activity("checking that the tunnel kept from step 3 still answers");
    match kept.answers().await {
        Ok(()) => {
            KEPT.store(1, Ordering::Relaxed);
            ui::ok("the existing local connection still answers, so siboot installs through it");
            Some(kept)
        }
        Err(raw) => {
            KEPT.store(2, Ordering::Relaxed);
            ui::note("The tunnel siboot kept has closed, so it opens a new one.");
            ui::detail(&raw);
            None
        }
    }
}

/// Remind only after this run asked for a radio change that may remain active.
pub fn needs_network_reminder() -> bool {
    is_on() && (ASKED_ON.load(Ordering::Relaxed) > 0 || crate::shortcuts::needs_restore())
}

/// Said with the outcome of a restart that leaves Airplane Mode on.
pub fn restart_note() -> Option<&'static str> {
    needs_network_reminder()
        .then_some("If you turned on Airplane Mode, restore your network settings once the iPhone is back.")
}

/// At the end of a run in the mode: the mode's numbers go into the log, and
/// the user is told to turn Airplane Mode off while it's still on.
pub async fn wrap_up() {
    crate::shortcuts::finish().await;
    if !is_on() {
        return;
    }
    let kept = match KEPT.load(Ordering::Relaxed) {
        1 => "still answered at step 6",
        2 => "had closed by step 6",
        _ => "wasn't tried",
    };
    ui::record(&format!(
        "      Automatic connection recovery: local connection help shown {} time(s), internet help shown {} time(s); the tunnel \
         kept through sign-in {kept}",
        ASKED_ON.load(Ordering::Relaxed),
        ASKED_OFF.load(Ordering::Relaxed)
    ));
    if ASKED_ON.load(Ordering::Relaxed) > 0 && !online().await {
        ui::note("The internet is unavailable. If you turned on Airplane Mode, turn it off and restore your network settings.");
    }
}

/// Whether Apple's sign-in server takes a connection: the internet as siboot
/// needs it. Quick to fail in Airplane Mode, with no route and no DNS.
pub async fn online() -> bool {
    let online = matches!(
        timeout(Duration::from_secs(4), TcpStream::connect(("gsa.apple.com", 443))).await,
        Ok(Ok(_))
    );
    let observe = is_on() && OBSERVED_AT.lock().unwrap_or_else(|e| e.into_inner())
        .is_none_or(|last| last.elapsed() >= Duration::from_secs(5));
    if online && observe { refresh_network().await; }
    online
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cellular_recovery_over_wireguard_is_unsupported() {
        for (cellular, wireguard) in [(false, false), (false, true), (true, false)] {
            assert!(recovery_transport(cellular, wireguard).is_ok());
        }
        let error = recovery_transport(true, true).unwrap_err();
        assert!(error.keep_pairing && error.advice.contains("Wi-Fi"));
    }
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    const QUICK: Waits = Waits {
        dial_every: Duration::from_millis(20),
        dial: Duration::from_millis(200),
        online_every: Duration::from_millis(20),
        rediscover: Duration::from_millis(300),
        automatic: Duration::from_secs(1),
        guided: Duration::from_millis(500),
        longest: Duration::from_secs(5),
    };

    /// A port nothing listens on: it refuses.
    async fn closed_port() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    #[tokio::test]
    async fn recovery_continues_once_the_pairing_service_answers() {
        let addr = closed_port().await;
        // The listener comes up a little later, as remotepairingd's does once
        // Airplane Mode is on.
        let opened = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            crate::preflight::tests::serve_pairing(TcpListener::bind(addr).await.unwrap());
        });
        let seen = retry_connection_with(addr, &QUICK).await;
        assert_eq!(seen, Seen::Answers);
        opened.await.unwrap();
    }

    #[tokio::test]
    async fn an_unrelated_listener_triggers_rediscovery_without_claiming_success() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let seen = retry_connection_with(addr, &QUICK).await;
        assert_eq!(seen, Seen::Rediscover);
        server.abort();
    }

    #[tokio::test]
    async fn refusal_rediscovery_does_not_require_internet_loss_or_manual_input() {
        let addr = closed_port().await;
        let seen = retry_connection_with(addr, &QUICK).await;
        assert_eq!(seen, Seen::Rediscover);
    }

    #[tokio::test]
    async fn a_stuck_handshake_is_cancelled_at_the_rediscovery_deadline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            let _ = stream.flush().await;
            assert_eq!(stream.read(&mut request).await.unwrap(), 0, "deadline must close the pending socket");
        });
        let waits = Waits { dial: Duration::from_secs(5), rediscover: Duration::from_millis(100), ..QUICK };
        let started = Instant::now();
        assert_eq!(retry_connection_with(addr, &waits).await, Seen::Rediscover);
        assert!(started.elapsed() < Duration::from_secs(1));
        timeout(Duration::from_secs(1), server).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn guided_recovery_continues_on_a_verified_service_while_internet_works() {
        let probes = AtomicUsize::new(0);
        let found = wait_for_connection(&QUICK, || async {
            (probes.fetch_add(1, Ordering::Relaxed) >= 2).then_some(53732)
        }, || async { true }).await;
        assert_eq!(found, Some(53732));
        assert_eq!(probes.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn guided_offline_observation_requests_a_search_not_success() {
        let waits = Waits { rediscover: Duration::from_millis(60), ..QUICK };
        let started = Instant::now();
        let found = wait_for_connection(&waits, || async { None::<u16> }, || async { false }).await;
        assert_eq!(found, None);
        assert!(started.elapsed() >= waits.rediscover);
        assert!(started.elapsed() < waits.guided);
    }

    #[tokio::test]
    async fn guided_final_search_does_not_require_internet_loss() {
        let waits = Waits { guided: Duration::from_millis(80), ..QUICK };
        let started = Instant::now();
        let found = wait_for_connection(&waits, || async { None::<u16> }, || async { true }).await;
        assert_eq!(found, None);
        assert!(started.elapsed() >= waits.guided);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn guided_deadline_drops_a_stuck_local_probe() {
        struct Dropped<'a>(&'a AtomicBool);
        impl Drop for Dropped<'_> {
            fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
        }
        let closed = AtomicBool::new(false);
        let waits = Waits { guided: Duration::from_millis(60), ..QUICK };
        let result = wait_for_connection(&waits, || async {
            let _guard = Dropped(&closed);
            std::future::pending::<Option<u16>>().await
        }, || async { true }).await;
        assert_eq!(result, None);
        assert!(closed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn the_internet_is_waited_for_only_in_the_mode_and_offline() {
        // Outside the mode nothing is asked, whatever the network.
        require_internet_with(Need::SignIn, false, &QUICK, || async { false }, |_| {
            panic!("The mode is off");
        })
            .await
            .unwrap();
        // Back after a few checks, as mobile data is once Airplane Mode is off.
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        require_internet_with(Need::Signing, true, &QUICK, move || {
            let n = counted.fetch_add(1, Ordering::Relaxed);
            async move { n >= 3 }
        }, |_| { panic!("Transient internet failure must recover without manual changes"); })
        .await
        .unwrap();
        assert!(calls.load(Ordering::Relaxed) >= 4);
    }

    #[tokio::test]
    async fn the_wait_for_the_internet_ends() {
        let waits = Waits {
            longest: Duration::from_millis(100),
            ..QUICK
        };
        let asked = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&asked);
        let f = require_internet_with(Need::SignIn, true, &waits, move || {
            seen.store(true, Ordering::Relaxed);
            async { false }
        }, |_| {})
        .await
        .unwrap_err();
        assert!(asked.load(Ordering::Relaxed));
        assert!(f.advice.starts_with("The internet didn't come back"), "{}", f.advice);
    }

    #[tokio::test]
    async fn manual_internet_help_waits_then_shows_once_and_resumes() {
        let waits = Waits { automatic: Duration::from_millis(60), ..QUICK };
        let shown = AtomicUsize::new(0);
        let online = AtomicBool::new(false);
        let started = Instant::now();
        require_internet_with(Need::Signing, true, &waits, || async {
            online.load(Ordering::Relaxed)
        }, |need| {
            assert_eq!(need, Need::Signing);
            assert!(started.elapsed() >= waits.automatic);
            shown.fetch_add(1, Ordering::Relaxed);
            online.store(true, Ordering::Relaxed);
        }).await.unwrap();
        assert_eq!(shown.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_refusal_after_recovery_describes_the_actual_connection_failure() {
        let refused = Fail {
            refused: true,
            ..Fail::new("The iPhone refused the connection.", "Connection refused")
        };
        let f = not_mobile_data(refused);
        assert!(f.advice.starts_with("This iPhone still refuses the local connection after retrying"));
        assert!(f.refused);
        let other = not_mobile_data(Fail::new("Nothing answered.", "timed out"));
        assert_eq!(other.advice, "Nothing answered.");
    }

}
