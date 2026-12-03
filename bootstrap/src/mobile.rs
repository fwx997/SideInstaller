//! Mobile Data Mode (beta): siboot on mobile data, without Wi-Fi.
//!
//! On mobile data, the remote pairing listener can temporarily refuse new
//! connections while other listeners remain open. Keep retrying the pairing
//! handshake first. Airplane Mode is a manual recovery option when that fails.
//! Keep a working tunnel through sign-in and signing, then reuse it to install.
//!
//! Open Minis's shell can't see which network the iPhone is on: its netlink
//! answers an empty dump, so there's no list of interfaces to read. siboot
//! goes by what it can see instead. A complete search finding no pairing
//! service while Apple's sign-in server answers is when it offers the mode.
//! A pairing handshake or working internet confirms readiness, without
//! claiming to know or change the phone's Airplane Mode setting.

use std::future::Future;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::fail::{Fail, Result};
use crate::{preflight, tunnel, ui};

/// On from the user's yes to the end of the run. While it is, a refused dial
/// asks for Airplane Mode again instead of failing, and the tunnel step 3
/// opens is kept for step 6.
static ON: AtomicBool = AtomicBool::new(false);
/// How often the run asked for Airplane Mode on, and off.
static ASKED_ON: AtomicUsize = AtomicUsize::new(0);
static ASKED_OFF: AtomicUsize = AtomicUsize::new(0);
/// What became of the tunnel kept through sign-in and signing: 0 not tried,
/// 1 it still answered, 2 it had closed.
static KEPT: AtomicU8 = AtomicU8::new(0);

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// A synchronous reminder, including exits that cannot await network cleanup.
pub const RESTORE_NETWORK: &str = "若已开启飞行模式或关闭蜂窝数据，请恢复原设置。";

const OFFER_TITLE: &str = "Try Mobile Data Mode (beta)?";
const CONTROL_CENTER: &str = "Open Control Center: swipe down from the top-right corner of the screen.";
const COME_BACK: &str = "Come back to Minis. siboot carries on by itself.";

/// Asks whether to try the mode after a complete search found no pairing
/// service while the internet works. True to go ahead, and the mode is on.
pub fn offer(device: SocketAddr) -> bool {
    ui::status("this iPhone refuses siboot: try Mobile Data Mode?");
    let notes = [
        format!(
            "No pairing service answered at {}. If this iPhone is using only mobile data, \
             iOS may keep that service closed. Try Mobile Data Mode to connect through LocalDevVPN.",
            device.ip()
        ),
        "siboot first retries the connection automatically. If it still cannot connect, it \
         shows how to check LocalDevVPN and try Airplane Mode. A working connection continues \
         automatically."
            .to_string(),
        "Wi-Fi is the stable way, and the safer one. To use it, turn on Wi-Fi and run siboot \
         again."
            .to_string(),
    ];
    let notes: Vec<&str> = notes.iter().map(String::as_str).collect();
    let yes = ui::get_ready(OFFER_TITLE, &[], &notes, "Try Mobile Data Mode");
    if yes {
        ON.store(true, Ordering::Relaxed);
        ui::stop_note(RESTORE_NETWORK);
        ui::note("Mobile Data Mode (beta) is on for this run.");
    }
    yes
}

/// The run stops where the user would rather use Wi-Fi. `refused` is what
/// the iPhone said, for the log.
pub fn declined(refused: Fail) -> Fail {
    Fail {
        advice: "Stopped, to use Wi-Fi instead: turn it on, then run siboot again. If this iPhone \
                 is on Wi-Fi already, turn on Developer Mode (Settings › Privacy & Security › \
                 Developer Mode), and if it's on, restart the iPhone, connect LocalDevVPN again \
                 and run siboot again."
            .into(),
        by_user: true,
        ..refused
    }
}

/// The iPhone refused in Airplane Mode too: mobile data isn't what stops it.
pub fn not_mobile_data(f: Fail) -> Fail {
    if !f.refused {
        return f;
    }
    Fail {
        advice: "This iPhone refuses siboot in Airplane Mode too, so mobile data isn't what stops \
                 it. Turn on Developer Mode (Settings › Privacy & Security › Developer Mode), and \
                 if it's on, restart the iPhone, connect LocalDevVPN again and run siboot again."
            .into(),
        ..f
    }
}

/// Why Airplane Mode has to come on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    /// The first connection of the run.
    First,
    /// A new connection, after the one siboot had closed or Airplane Mode
    /// went off early.
    Again,
}

/// What connection recovery observed.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// The iPhone answered the pairing protocol.
    Answers,
    /// Internet is unavailable and the requested port still refuses.
    /// Search other ports or complete first-time pairing next.
    OfflineRefusing,
}

/// How the waits go: kept apart so tests can wait less.
pub struct Waits {
    /// Between dials of the iPhone.
    pub dial_every: Duration,
    /// How long one dial may take.
    pub dial: Duration,
    /// Between checks of the internet.
    pub online_every: Duration,
    /// How long the iPhone may go on refusing once the internet has gone.
    pub refusing_offline: Duration,
    /// Give transient network changes time to recover before asking the user.
    pub automatic: Duration,
    /// How long siboot waits for the user at most.
    pub longest: Duration,
}

pub const WAITS: Waits = Waits {
    dial_every: Duration::from_secs(1),
    dial: Duration::from_secs(3),
    online_every: Duration::from_secs(2),
    refusing_offline: Duration::from_secs(8),
    automatic: Duration::from_secs(15),
    longest: Duration::from_secs(10 * 60),
};

/// Retry the pairing handshake first, then explain manual recovery if needed.
/// The caller dials again or searches other ports using the observed result.
pub async fn airplane_on(addr: SocketAddr, why: On) -> Result<Seen> {
    airplane_on_with(addr, why, &WAITS, online, show_connection_help).await
}

fn show_connection_help(why: On) {
    ASKED_ON.fetch_add(1, Ordering::Relaxed);
    let notes: &[&str] = match why {
        On::First => &["Automatic retries have not restored the connection. siboot keeps checking \
                       while you follow these steps."],
        On::Again => &["The previous connection closed. Automatic retries have not restored it, \
                       so check the connection before continuing."],
    };
    ui::show_guide(
        "Check the local connection",
        &[
            "Check that LocalDevVPN shows Connected.",
            "If you are using only mobile data, open Control Center and try turning on Airplane \
             Mode. Keep Wi-Fi off and LocalDevVPN connected.",
            COME_BACK,
        ],
        notes,
    );
    ui::status("waiting for the local connection; follow the steps below");
}

pub async fn airplane_on_with<F, Fut, H>(
    addr: SocketAddr,
    why: On,
    waits: &Waits,
    online: F,
    show_help: H,
) -> Result<Seen>
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
    H: FnOnce(On),
{
    ui::status("restoring the local connection automatically; please wait");
    let started = Instant::now();
    let mut help = Some(show_help);
    let mut checked: Option<Instant> = None;
    let mut offline_since: Option<Instant> = None;
    let mut vpn_said = false;
    let seen = loop {
        match timeout(waits.dial, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                if matches!(timeout(waits.dial, preflight::handshake(stream)).await, Ok(Ok(_))) {
                    break Ok(Seen::Answers);
                }
            }
            Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {}
            other => {
                // Not carried at all: LocalDevVPN reconnects when the network
                // changes, and says so if it can't.
                if !vpn_said {
                    vpn_said = true;
                    ui::detail(&match other {
                        Ok(Err(e)) => format!("dialing {addr}: {e}"),
                        _ => format!("dialing {addr}: no answer within {} s", waits.dial.as_secs()),
                    });
                }
            }
        }
        if checked.is_none_or(|at| at.elapsed() >= waits.online_every) {
            checked = Some(Instant::now());
            if online().await {
                offline_since = None;
            } else {
                offline_since.get_or_insert_with(Instant::now);
            }
        }
        if offline_since.is_some_and(|since| since.elapsed() >= waits.refusing_offline) {
            break Ok(Seen::OfflineRefusing);
        }
        if started.elapsed() >= waits.longest {
            break Err(Fail::new(
                format!(
                    "The local connection did not recover within {} minutes. Check LocalDevVPN \
                     and restore your network settings before trying again.",
                    waits.longest.as_secs() / 60
                ),
                format!("{addr} did not answer the pairing protocol"),
            ));
        }
        if started.elapsed() >= waits.automatic {
            if let Some(show_help) = help.take() {
                show_help(why);
            }
        }
        tokio::time::sleep(waits.dial_every).await;
    };
    if help.is_none() {
        ui::guide_gone();
    }
    match &seen {
        Ok(Seen::Answers) => ui::ok("This iPhone's pairing service is reachable"),
        Ok(Seen::OfflineRefusing) => {
            ui::detail(&format!("the internet has gone, but {addr} still refuses"))
        }
        Err(_) => {}
    }
    seen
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
    require_internet_with(need, is_on(), &WAITS, online, show_internet_help).await
}

fn show_internet_help(need: Need) {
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
    if !on || online().await {
        return Ok(());
    }
    ui::status("restoring internet access automatically; please wait");
    let started = Instant::now();
    let mut help = Some(show_help);
    let outcome = loop {
        tokio::time::sleep(waits.online_every).await;
        if online().await {
            break Ok(());
        }
        if started.elapsed() >= waits.longest {
            break Err(Fail::new(
                format!(
                    "The internet didn't come back within {} minutes. Check mobile data or \
                     Wi-Fi. If Airplane Mode is on, turn it off before trying again.",
                    waits.longest.as_secs() / 60
                ),
                "Apple's sign-in server never answered",
            ));
        }
        if started.elapsed() >= waits.automatic {
            if let Some(show_help) = help.take() {
                show_help(need);
            }
        }
    };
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

/// Said with the outcome of a restart that leaves Airplane Mode on.
pub fn restart_note() -> Option<&'static str> {
    is_on().then_some("If you turned on Airplane Mode, restore your network settings once the iPhone is back.")
}

/// At the end of a run in the mode: the mode's numbers go into the log, and
/// the user is told to turn Airplane Mode off while it's still on.
pub async fn wrap_up() {
    if !is_on() {
        return;
    }
    let kept = match KEPT.load(Ordering::Relaxed) {
        1 => "still answered at step 6",
        2 => "had closed by step 6",
        _ => "wasn't tried",
    };
    ui::record(&format!(
        "      Mobile Data Mode: local connection help shown {} time(s), internet help shown {} time(s); the tunnel \
         kept through sign-in {kept}",
        ASKED_ON.load(Ordering::Relaxed),
        ASKED_OFF.load(Ordering::Relaxed)
    ));
    if !online().await {
        ui::note("The internet is unavailable. If you turned on Airplane Mode, turn it off and restore your network settings.");
    }
}

/// Whether Apple's sign-in server takes a connection: the internet as siboot
/// needs it. Quick to fail in Airplane Mode, with no route and no DNS.
pub async fn online() -> bool {
    matches!(
        timeout(Duration::from_secs(4), TcpStream::connect(("gsa.apple.com", 443))).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    const QUICK: Waits = Waits {
        dial_every: Duration::from_millis(20),
        dial: Duration::from_millis(200),
        online_every: Duration::from_millis(20),
        refusing_offline: Duration::from_millis(150),
        automatic: Duration::from_secs(1),
        longest: Duration::from_secs(5),
    };

    /// A port nothing listens on: it refuses.
    async fn closed_port() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    #[tokio::test]
    async fn airplane_wait_continues_once_the_pairing_service_answers() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        // The listener comes up a little later, as remotepairingd's does once
        // Airplane Mode is on.
        let opened = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            crate::preflight::tests::serve_pairing(socket.listen(128).unwrap());
        });
        let seen = airplane_on_with(addr, On::First, &QUICK, || async { true }, |_| {
            panic!("A recovered connection must not ask for manual changes");
        }).await;
        assert_eq!(seen.unwrap(), Seen::Answers);
        opened.await.unwrap();
    }

    #[tokio::test]
    async fn an_unrelated_listener_cannot_finish_the_airplane_wait() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let waits = Waits { longest: Duration::from_millis(200), ..QUICK };
        let error = airplane_on_with(addr, On::First, &waits, || async { true }, |_| {})
            .await
            .unwrap_err();
        assert!(error.advice.starts_with("The local connection did not recover"));
        server.abort();
    }

    #[tokio::test]
    async fn offline_and_still_refusing_hands_back_to_look_elsewhere() {
        let addr = closed_port().await;
        let seen = airplane_on_with(addr, On::Again, &QUICK, || async { false }, |_| {
            panic!("Offline rediscovery can proceed without a manual prompt");
        }).await;
        assert_eq!(seen.unwrap(), Seen::OfflineRefusing);
    }

    #[tokio::test]
    async fn the_wait_for_airplane_mode_ends() {
        let addr = closed_port().await;
        let waits = Waits {
            longest: Duration::from_millis(200),
            ..QUICK
        };
        let f = airplane_on_with(addr, On::First, &waits, || async { true }, |_| {})
            .await
            .unwrap_err();
        assert!(f.advice.starts_with("The local connection did not recover"), "{}", f.advice);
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
    async fn manual_connection_help_waits_then_shows_once_and_resumes() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let waits = Waits { automatic: Duration::from_millis(60), ..QUICK };
        let shown = AtomicUsize::new(0);
        let started = Instant::now();
        let result = airplane_on_with(addr, On::Again, &waits, || async { true }, |why| {
            assert_eq!(why, On::Again);
            assert!(started.elapsed() >= waits.automatic);
            shown.fetch_add(1, Ordering::Relaxed);
            crate::preflight::tests::serve_pairing(socket.listen(128).unwrap());
        }).await.unwrap();
        assert_eq!(result, Seen::Answers);
        assert_eq!(shown.load(Ordering::Relaxed), 1);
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
    fn a_refusal_in_airplane_mode_says_mobile_data_isnt_it() {
        let refused = Fail {
            refused: true,
            ..Fail::new("The iPhone refused the connection.", "Connection refused")
        };
        let f = not_mobile_data(refused);
        assert!(f.advice.starts_with("This iPhone refuses siboot in Airplane Mode too"));
        assert!(f.refused);
        let other = not_mobile_data(Fail::new("Nothing answered.", "timed out"));
        assert_eq!(other.advice, "Nothing answered.");
    }

    #[test]
    fn declining_stops_as_the_users_choice_and_keeps_the_cause() {
        let refused = Fail {
            refused: true,
            ..Fail::new("The iPhone refused the connection.", "Connection refused (os error 61)")
        };
        let f = declined(refused);
        assert!(f.by_user);
        assert!(f.advice.starts_with("Stopped, to use Wi-Fi instead"));
        assert_eq!(f.raw, "Connection refused (os error 61)");
    }
}
