//! Step 2: a pairing this iPhone accepts, made here in Open Minis.
//!
//! From iOS 27 an iPhone pair-sets-up only with a host it dials itself: one
//! advertising `_remotepairing-pairable-host._tcp`, which Settings › Privacy &
//! Security › Developer Mode lists as "Pair with …". Tapping that has the
//! iPhone dial the advertised port and drive pair-setup with the roles
//! flipped: the iPhone is the rppairing "host", and siboot answers as the
//! accessory and shows the code. Dialling the iPhone instead can only
//! pair-*verify*: it answers `allowsPairSetup: false`.
//!
//! The shell can't advertise (iOS refuses its multicast), but Open Minis 1.16
//! does it for the shell: `minis-bonjour advertise` (bridge.rs) publishes from
//! the app and forwards each connection to siboot's port on the loopback.
//! siboot answers with idevice's `PairableHost`, the responder SideInstaller
//! uses, and plays silence through Minis's player so iOS keeps Minis running
//! while the user is in Settings (keepalive.rs).
//!
//! The pairing comes from the file saved on an earlier run, while the iPhone
//! accepts it, or else from a new pairing, here in Minis.
//!
//! Either way the iPhone has to accept the file before anything is signed.
//! An iPhone that has never been paired doesn't run its pairing service, so
//! step 1 may not have found it: then siboot looks again once it's paired.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use idevice::remote_pairing::{
    PairableHost, PairableHostInfo, PeerDevice, RpPairingFile, RpPairingSocket,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

use crate::bridge::{Advertisement, Bridge, BridgeError, PAIRABLE_HOST_TYPE};
use crate::fail::{chain, Fail, Result};
use crate::keepalive::{self, KeepAlive};
use crate::preflight::Device;
use crate::{mobile, tunnel, ui, Args};

/// "Pair with siboot" in Settings.
pub const HOST_NAME: &str = "siboot";
/// What the iPhone reads off the host. iOS treats a pairable host as a
/// computer, so the model stays a Mac's, as rust-core and StikPair send.
const HOST_MODEL: &str = "Mac17,7";

/// How long each stage of a pairing may take.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// For the user to find the entry in Settings and tap it.
    pub device: Duration,
    /// From the iPhone connecting until it asks for a code. In SideInstaller's
    /// logs both arrive within 40 ms of each other.
    pub code_request: Duration,
    /// From the code being shown until pairing has finished.
    pub code_entry: Duration,
}

pub const LIMITS: Limits = Limits {
    device: Duration::from_secs(10 * 60),
    code_request: Duration::from_secs(30),
    code_entry: Duration::from_secs(5 * 60),
};

/// Connections tried before giving up: a stray or aborted one, a mistyped
/// code, and the one that pairs.
const MAX_ATTEMPTS: u32 = 3;

/// How long a paired run waits for the user to come back to Minis before
/// carrying on regardless.
const RETURN_WAIT: Duration = Duration::from_secs(10 * 60);

/// What to do where this Minis can't pair.
pub const UPDATE_MINIS: &str = "Update Open Minis from the App Store (1.16 and later pair this \
     iPhone themselves) and run siboot again.";

/// Where the pairing that works came from.
pub enum Source {
    /// The file saved on an earlier run.
    Saved,
    /// A new pairing, made here.
    Minis,
}

/// A pairing this iPhone accepts, in `path`, and where its pairing service
/// answered, which the later steps dial.
pub async fn ensure(args: &Args, path: &Path, device: &mut Device) -> Result<(Source, SocketAddr)> {
    let answered = device.answered();
    let saved = saved_plan(path, device, answered, |at| tunnel::verify(at, path), pairing_choice).await?;
    let reason = match saved {
        PairingPlan::Accepted(at) => return Ok((Source::Saved, at)),
        PairingPlan::First => format!("no {}", path.display()),
        PairingPlan::Replace(f) => f.raw,
    };
    let bridge = Bridge::from_env();
    ui::activity("checking that Open Minis can pair this iPhone");
    let notify = match can_pair_here(&bridge).await {
        Ok(notify) => notify,
        Err(why) => {
            return Err(Fail::new(format!("{why} {UPDATE_MINIS}"), reason));
        }
    };
    ui::ok("Open Minis can pair this iPhone");
    pair_here(args, path, &bridge, notify).await?;
    let at = find_once_paired(device, "已配对").await?;
    ui::activity("checking the new pairing with this iPhone");
    tunnel::verify(at, path).await.map_err(|f| {
        if f.needs_recent_unlock {
            return f;
        }
        Fail::new(
            format!("Paired, but this iPhone doesn't accept the new pairing: {}", f.advice),
            f.raw,
        )
    })?;
    ui::ok("this iPhone accepts the new pairing");
    Ok((Source::Minis, at))
}

#[derive(Debug)]
enum PairingPlan {
    First,
    Accepted(SocketAddr),
    Replace(Fail),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairingChoice {
    Retry,
    Replace,
    Stop,
    Unattended,
}

fn pairing_choice(failure: &Fail) -> PairingChoice {
    if !ui::interactive() && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return PairingChoice::Unattended;
    }
    let title = if failure.keep_pairing { "未连接到已配对设备" } else { "Unable to verify the saved pairing" };
    let mut options = vec!["重新连接".to_string(), "重新配对".to_string()];
    if crate::web::page().is_none() {
        options.push("停止".to_string());
    }
    match ui::choose(title, &options) {
        Some(0) => PairingChoice::Retry,
        Some(1) => PairingChoice::Replace,
        _ => PairingChoice::Stop,
    }
}

// An absent listener is not a negative pair-verify. Only a deliberate
// replacement may start another pairing while a record exists.
async fn saved_plan<F: Future<Output = Result<()>>>(
    path: &Path,
    device: &mut Device,
    answered: Option<SocketAddr>,
    verify: impl Fn(SocketAddr) -> F,
    choose: impl Fn(&Fail) -> PairingChoice,
) -> Result<PairingPlan> {
    let present = path.try_exists().map_err(|e| Fail {
        keep_pairing: true, ..Fail::new("Unable to verify the saved pairing", e.to_string())
    })?;
    if !present {
        return Ok(PairingPlan::First);
    }
    let mut at = answered;
    let mut recovered = false;
    if at.is_none() {
        at = device.wait_for_saved().await;
        recovered = true;
    }
    loop {
        let failure = match check_saved_at(at, device, &verify).await {
            Ok(accepted) => return Ok(PairingPlan::Accepted(accepted)),
            Err(f) if f.by_user || f.needs_recent_unlock => return Err(f),
            Err(f) if f.keep_pairing && !recovered => {
                at = device.wait_for_saved().await;
                recovered = true;
                continue;
            }
            Err(f) => f,
        };
        match choose(&failure) {
            PairingChoice::Retry => {
                at = retry_saved(device).await?;
                recovered = false;
            }
            PairingChoice::Replace => return Ok(PairingPlan::Replace(failure)),
            PairingChoice::Stop => return Err(Fail::by_user("Stopped before pairing.")),
            PairingChoice::Unattended => return Err(Fail { keep_pairing: true, ..failure }),
        }
    }
}

async fn retry_saved(device: &mut Device) -> Result<Option<SocketAddr>> {
    match device.reconnect_saved().await {
        Err(f) if !f.by_user && !f.needs_recent_unlock && !f.known => {
            ui::detail(&f.raw);
            Ok(None)
        }
        result => result,
    }
}

async fn check_saved_at<F: Future<Output = Result<()>>>(
    at: Option<SocketAddr>, device: &Device, verify: &impl Fn(SocketAddr) -> F,
) -> Result<SocketAddr> {
    let at = at.ok_or_else(|| Fail {
        keep_pairing: true,
        ..Fail::new(crate::preflight::SERVICE_UNAVAILABLE, device.missed())
    })?;
    match verify_saved(verify(at)).await? {
        None => Ok(at),
        Some(f) => Err(f),
    }
}

async fn verify_saved(verify: impl Future<Output = Result<()>>) -> Result<Option<Fail>> {
    ui::activity("trying the pairing file saved on an earlier run");
    match verify.await {
        Ok(()) => {
            ui::ok("this iPhone accepts the pairing file saved on an earlier run");
            Ok(None)
        }
        Err(f) if f.needs_recent_unlock || f.keep_pairing || f.by_user => Err(f),
        Err(f) => {
            ui::detail(&f.raw);
            Ok(Some(f))
        }
    }
}

/// The pairing service, once the iPhone has paired: on every port, since iOS
/// may have only started it now, on whichever port it was handed. `paired`
/// opens the advice when it isn't anywhere.
async fn find_once_paired(device: &mut Device, paired: &str) -> Result<SocketAddr> {
    // Publishing a new pairing can move the listener. Recheck even if the
    // previous pairing answered on a different port before going to Settings.
    if let Some(at) = device.reconnect_saved().await? {
        return Ok(at);
    }
    if let Some(at) = device.recover_mobile_data(true).await? {
        return Ok(at);
    }
    if mobile::is_on() {
        return Err(Fail::new(crate::preflight::SERVICE_UNAVAILABLE, device.missed()));
    }
    Err(Fail::new(
        format!(
            "{paired}, but nothing on it answers as its pairing service, so siboot can't use the \
             pairing yet. Check Developer Mode is on (Settings › Privacy & Security › Developer \
             Mode) and LocalDevVPN shows Connected, then run siboot again: the pairing is kept."
        ),
        device.missed().to_string(),
    ))
}

/// Whether this Open Minis can advertise a pairing host: Ok with whether it
/// can post the code as a notification too, or why it can't pair.
pub async fn can_pair_here(bridge: &Bridge) -> std::result::Result<bool, String> {
    let types = match bridge.bonjour_types().await {
        Ok(types) => types,
        Err(BridgeError::Missing(_)) => {
            return Err("This Open Minis can't pair this iPhone itself: that came with Minis 1.16."
                .to_string())
        }
        Err(e) => return Err(format!("Open Minis's minis-bonjour didn't answer ({e}).")),
    };
    if !types.declares(PAIRABLE_HOST_TYPE) {
        return Err("This Open Minis can't advertise a pairing host.".to_string());
    }
    ui::detail(&format!(
        "minis-bonjour can advertise {PAIRABLE_HOST_TYPE} ({} types declared, {})",
        types.types.len(),
        if types.restricted { "only those" } else { "any type allowed" }
    ));
    let notify = match bridge.notification_status().await {
        Ok(status) => {
            ui::detail(&format!("Minis's notifications: {status}"));
            status != "denied"
        }
        Err(e) => {
            ui::detail(&format!("couldn't read Minis's notification settings: {e}"));
            false
        }
    };
    Ok(notify)
}

// ---------------------------------------------------------------- pairing here

/// Pair this iPhone with siboot, here in Minis, into `path`.
async fn pair_here(args: &Args, path: &Path, bridge: &Bridge, notify: bool) -> Result<()> {
    let identity = Identity::load(path, &args.home).await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| Fail::new("Couldn't open a port to listen on.", e.to_string()))?;
    let setup = HostSetup {
        bridge: bridge.clone(),
        advertise: true,
        name: HOST_NAME.to_string(),
        keepalive_dir: Some(args.home.clone()),
        notify,
        limits: LIMITS,
        pin_hook: None,
        player_check: PLAYER_CHECK,
    };
    let paired = run_host(listener, setup, identity, path, &args.home).await?;
    ui::ok(&format!("paired with {} ({})", paired.name, paired.model));
    ui::detail(&format!("its RemotePairing UDID is {}", paired.udid));
    Ok(())
}

/// The host identity, kept between runs.
///
/// A new key pair each run would invalidate every copy of the pairing file
/// already handed to other apps (SideInstaller included), and a new altIRK
/// would change the advertised `authTag`, so an iPhone that paired before
/// wouldn't recognise the host. rust-core keeps both for the same reasons.
pub struct Identity {
    pub file: RpPairingFile,
    pub alt_irk: Option<[u8; 16]>,
}

impl Identity {
    pub async fn load(path: &Path, home: &Path) -> Self {
        let file = match RpPairingFile::read_from_file(path).await {
            Ok(mut existing) => {
                // That was the iPhone's altIRK; the next pairing brings its own.
                existing.alt_irk = None;
                ui::detail("reusing the host key pair from the saved pairing file");
                existing
            }
            Err(_) => {
                let mut file = RpPairingFile::generate(HOST_NAME);
                // `generate` derives the identifier from the name, the same for
                // every siboot; a random one keeps this host's records apart.
                file.identifier = uuid::Uuid::new_v4().to_string().to_uppercase();
                file
            }
        };
        let alt_irk = std::fs::read_to_string(alt_irk_path(home))
            .ok()
            .and_then(|hex| parse_alt_irk(hex.trim()));
        Self { file, alt_irk }
    }
}

fn alt_irk_path(home: &Path) -> PathBuf {
    home.join("host_alt_irk")
}

/// How to run one host.
pub struct HostSetup {
    pub bridge: Bridge,
    /// Advertise through `minis-bonjour`. The tests dial the port directly.
    pub advertise: bool,
    /// "Pair with <name>".
    pub name: String,
    /// Play silence from here while waiting.
    pub keepalive_dir: Option<PathBuf>,
    /// Post the code as a Minis notification.
    pub notify: bool,
    pub limits: Limits,
    /// Tests: receives the code as it's shown.
    pub pin_hook: Option<mpsc::UnboundedSender<String>>,
    /// How often to check the silence still plays while waiting for Settings.
    pub player_check: Duration,
}

/// The player's sheet covers the page, so it may well be swiped away before
/// the user leaves for Settings.
const PLAYER_CHECK: Duration = Duration::from_secs(3);

pub struct Paired {
    pub name: String,
    pub model: String,
    pub udid: String,
}

/// Get the user ready, advertise `listener`, wait for the iPhone, pair, and
/// write the pairing file to `out_path`. The advertisement and the silence
/// end with this call, however it ends.
pub async fn run_host(
    listener: TcpListener,
    setup: HostSetup,
    identity: Identity,
    out_path: &Path,
    home: &Path,
) -> Result<Paired> {
    let Identity {
        file: mut pairing_file,
        alt_irk,
    } = identity;
    let port = listener
        .local_addr()
        .map_err(|e| Fail::new("Couldn't open a port to listen on.", e.to_string()))?
        .port();

    let mut host_info = PairableHostInfo::generate(setup.name.clone(), HOST_MODEL);
    if let Some(alt_irk) = alt_irk {
        host_info.alt_irk = alt_irk;
    }
    let service_id = pairing_file.identifier.clone();
    let txt = host_info.mdns_txt_records(&service_id);

    // Asked first, so nothing starts waiting on the user before they're
    // ready, and asked again after a refusal they can fix.
    let steps = ready_steps(&setup);
    let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    let mut notes: Vec<&str> = Vec::new();
    if setup.keepalive_dir.is_some() {
        notes.push(PLAYER_NOTE);
    }
    if mobile::needs_network_reminder() {
        notes.push(AIRPLANE_NOTE);
    }
    notes.push(NO_DEVELOPER_MODE);
    if setup.advertise {
        withdraw_leftovers(&setup.bridge).await;
    }
    let advert = loop {
        ui::status("start pairing when you're ready");
        if !ui::get_ready(READY_TITLE, &steps, &notes, "Start pairing") {
            return Err(Fail::by_user("Stopped before pairing."));
        }
        if !setup.advertise {
            break None;
        }
        match publish(&setup, &service_id, port, &txt).await {
            Ok(advert) => break Some(advert),
            Err(e) => match fixable(&e) {
                Some(advice) => {
                    ui::warn(advice);
                    ui::detail(&e.to_string());
                }
                None => return Err(advertise_failed(e)),
            },
        }
    };

    if setup.notify && setup.advertise {
        // Posted while Minis is still in front, so iOS can ask for permission
        // first, if it hasn't yet: behind Settings it couldn't.
        notify(
            &setup.bridge,
            &format!("Pair with {} is ready", setup.name),
            "Settings › Privacy & Security › Developer Mode, at the bottom.",
        );
    }
    let mut keepalive = match &setup.keepalive_dir {
        Some(dir) => match KeepAlive::start(&setup.bridge, dir, keepalive::PAIRING_SECONDS).await {
            Ok(k) => {
                ui::detail("playing silence through apple-player, so iOS keeps Minis running");
                Some(k)
            }
            Err(e) => {
                ui::warn(
                    "Couldn't start the silence that keeps Minis running behind Settings, so iOS \
                     may pause it there before Pair with siboot shows.",
                );
                ui::detail(&e);
                None
            }
        },
        None => None,
    };

    let waiting = format!(
        "waiting for Pair with {} in Settings (up to {})",
        setup.name,
        spoken(setup.limits.device)
    );
    ui::status(&waiting);
    let deadline = tokio::time::Instant::now() + setup.limits.device;
    let mut attempt = 0;
    let peer: PeerDevice = loop {
        attempt += 1;
        let accepted = loop {
            tokio::select! {
                accepted = tokio::time::timeout_at(deadline, listener.accept()) => break accepted,
                () = tokio::time::sleep(setup.player_check), if keepalive.is_some() => {
                    if let Some(k) = keepalive.as_mut() {
                        keep_playing(k, &setup).await;
                    }
                }
            }
        };
        let stream = match accepted {
            Ok(Ok((stream, peer))) => {
                ui::status("Settings connected: waiting for it to ask for a code");
                ui::detail(&format!("a connection from {peer}"));
                stream
            }
            Ok(Err(e)) => {
                return Err(Fail::new(
                    "Couldn't accept the iPhone's connection.",
                    e.to_string(),
                ))
            }
            Err(_) => {
                // Only name Wi-Fi when the native connection actually uses it.
                let network = if mobile::network_is_wifi() { "keep Wi-Fi on, " } else { "" };
                return Err(Fail::new(
                    format!(
                        "Nobody tapped Pair with {} within {}. If it never showed in Settings, \
                         {network}check Open Minis has Local Network access (Settings › Privacy \
                         & Security › Local Network), leave the player open, and run siboot \
                         again.",
                        setup.name,
                        spoken(setup.limits.device)
                    ),
                    "no connection to the pairing port",
                ))
            }
        };

        let socket = RpPairingSocket::new_device(stream);
        let mut host = PairableHost::new(socket, host_info.clone());
        let (code_shown_tx, code_shown) = oneshot::channel();
        let (code_seen_tx, mut code_seen) = oneshot::channel::<()>();
        let bridge = setup.bridge.clone();
        let posts = setup.notify;
        let hook = setup.pin_hook.clone();
        let ended = {
            let conversation = host.accept(&mut pairing_file, move |pin: String| async move {
                ui::status("waiting for the code to be typed into Settings");
                ui::show_code(
                    &pin,
                    if posts {
                        "Type it into Settings. It came as a notification too."
                    } else {
                        "Type it into Settings."
                    },
                );
                if posts {
                    notify(
                        &bridge,
                        "siboot pairing code",
                        &format!("{} — type it into Settings", ui::spaced(&pin)),
                    );
                }
                if let Some(hook) = hook {
                    let _ = hook.send(pin);
                }
                let _ = code_seen_tx.send(());
                let _ = code_shown_tx.send(());
            });
            within_limits(conversation, code_shown, setup.limits).await
        };
        ui::code_gone();
        // A stray or aborted connection, a mistyped code, a cancel in
        // Settings: the user can tap the entry again, and the advertisement is
        // still up, so the run waits for that rather than ending.
        let code_was_seen = code_seen.try_recv().is_ok();
        let (failure, note) = match ended {
            Ok(Ok(peer)) => break peer,
            // The code wasn't typed in time: waiting longer won't help.
            Err(timeout) if code_was_seen => return Err(timeout),
            Err(quiet) => (quiet, "That connection went quiet before asking for a code."),
            Ok(Err(e)) if !code_was_seen => (
                pairing_failed(&e),
                "That connection closed before asking for a code.",
            ),
            Ok(Err(e)) if is_wrong_code(&e) => (
                pairing_failed(&e),
                "That code didn't match. Tap the entry in Settings again for a new one.",
            ),
            Ok(Err(e)) => (
                pairing_failed(&e),
                "Pairing stopped before it finished. Tap the entry in Settings again.",
            ),
        };
        if attempt >= MAX_ATTEMPTS {
            return Err(failure);
        }
        ui::warn(note);
        ui::detail(&failure.raw);
        ui::status(&waiting);
    };
    drop(listener);

    save(out_path, &pairing_file.to_bytes())?;
    ui::detail(&format!("pairing file written to {}", out_path.display()));
    if let Err(e) = save(&alt_irk_path(home), hex::encode(host_info.alt_irk).as_bytes()) {
        ui::detail(&format!("couldn't keep the host altIRK: {}", e.raw));
    }

    // Withdrawn now rather than at the end of the run: the entry must not
    // outlive the listener behind it.
    if let Some(advert) = advert {
        advert.stop().await;
    }
    if let Some(k) = keepalive {
        // Pairing ends the moment the code is typed, with Minis still behind
        // Settings. Stopping the silence then lets iOS pause Minis mid-step,
        // and closes the player's sheet while Minis is in the background,
        // after which its terminal can stop redrawing. So the silence plays on
        // until the user is back in Minis.
        wait_for_return(&setup).await;
        k.stop().await;
    }

    Ok(Paired {
        name: peer.name,
        model: peer.model,
        udid: peer.remotepairing_udid,
    })
}

const READY_TITLE: &str = "Pair this iPhone with siboot";
/// Pairing ends by checking the new pairing through the working connection.
const AIRPLANE_NOTE: &str = "If you turned on Airplane Mode, leave it on while pairing. siboot \
     checks the connection automatically and tells you when internet access is needed.";
const PLAYER_NOTE: &str = "When you start, a player opens over Minis. It plays silence, which \
     keeps Minis running while you're in Settings: leave it open. siboot closes it once you're \
     back.";
/// Pairing happens on Developer Mode's page, which iOS doesn't show until a
/// computer has been at this iPhone.
const NO_DEVELOPER_MODE: &str = "No Developer Mode under Privacy & Security? Then this \
     iPhone can't pair yet. iOS adds it once the iPhone has been connected to Xcode, or a \
     sideloading tool on a computer has installed an app on it.";

/// What the user does in Settings, in order.
fn ready_steps(setup: &HostSetup) -> Vec<String> {
    vec![
        "Open Settings › Privacy & Security › Developer Mode, and scroll to the bottom.".into(),
        format!(
            "Tap Pair with {}. It can take a few seconds to show.",
            setup.name
        ),
        if setup.notify {
            "Enter your iPhone passcode, then the 6-digit code siboot shows. It comes as a \
             notification too."
                .into()
        } else {
            "Enter your iPhone passcode, then the 6-digit code siboot shows. Minis's \
             notifications are off, so come back to Minis to read it."
                .into()
        },
        "Come back to Minis once Settings says it's paired.".into(),
    ]
}

/// Publish the pairing host through Minis, under the identifier as its name:
/// the iPhone checks the one against the other.
async fn publish(
    setup: &HostSetup,
    service_id: &str,
    port: u16,
    txt: &[(String, String)],
) -> std::result::Result<Advertisement, BridgeError> {
    let advert = setup
        .bridge
        .advertise(PAIRABLE_HOST_TYPE, service_id, port, txt)
        .await?;
    let a = advert.advert().clone();
    if a.name != service_id {
        advert.stop().await;
        return Err(BridgeError::Refused {
            code: "renamed".into(),
            message: format!("asked for {service_id}, got {}", a.name),
        });
    }
    ui::ok(&format!("Pair with {} is up in Settings", setup.name));
    ui::detail(&format!(
        "{PAIRABLE_HOST_TYPE} {} on Minis's port {} → port {port} here",
        a.name,
        a.listener_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "?".into())
    ));
    if let Some(w) = a.warning {
        ui::detail(&format!("minis-bonjour: {w}"));
    }
    Ok(advert)
}

/// The silence must play on while siboot waits for Settings, or iOS pauses
/// Minis there and Pair with siboot goes. Started again while Minis is in
/// front, where its player can open.
async fn keep_playing(keepalive: &mut KeepAlive, setup: &HostSetup) {
    let in_front = setup
        .bridge
        .bonjour_list()
        .await
        .map(|l| !l.app_in_background)
        .unwrap_or(true);
    if !in_front {
        return;
    }
    match keepalive.revive().await {
        Ok(false) => {}
        Ok(true) => ui::warn(
            "The player was closed. It keeps Minis running while you're in Settings, so siboot \
             opened it again: leave it open.",
        ),
        Err(e) => ui::detail(&format!("couldn't start the silence again: {e}")),
    }
}

/// A pairing host left by an earlier run that was killed would put a second
/// "Pair with …" in Settings, one that leads nowhere.
async fn withdraw_leftovers(bridge: &Bridge) {
    let listing = match bridge.bonjour_list().await {
        Ok(listing) => listing,
        Err(e) => {
            ui::detail(&format!("minis-bonjour list failed: {e}"));
            return;
        }
    };
    for advert in listing.advertisements.iter().filter(|a| a.is_pairable_host()) {
        ui::detail(&format!("withdrawing a pairing host left from before ({})", advert.name));
        if let Err(e) = bridge.stop_advert(&advert.id).await {
            ui::detail(&format!("couldn't withdraw {}: {e}", advert.id));
        }
    }
}

/// What the user can fix in Settings, then start again.
fn fixable(e: &BridgeError) -> Option<&'static str> {
    match e.code() {
        Some("authorization_denied") => Some(
            "Open Minis needs Local Network access to show Pair with siboot. Allow it when iOS \
             asks, or turn it on in Settings › Privacy & Security › Local Network, then start \
             again.",
        ),
        Some("disabled") => Some(
            "Local Discovery is off in Open Minis. Turn it on in Minis's Settings › Network, \
             then start again.",
        ),
        _ => None,
    }
}

fn advertise_failed(e: BridgeError) -> Fail {
    let advice = match e.code() {
        Some("not_declared") => {
            format!("This Open Minis can't advertise a pairing host. {UPDATE_MINIS}")
        }
        Some("renamed") => "Minis put Pair with siboot up under another name, which Settings \
                            won't pair with. Run siboot again."
            .to_string(),
        _ => "Open Minis couldn't put Pair with siboot up in Settings. Run siboot again.".to_string(),
    };
    Fail::new(advice, e.to_string())
}

/// A notification from Minis, a second from now so it shows over Settings.
/// Sent off on its own: the pairing doesn't wait on it.
fn notify(bridge: &Bridge, title: &str, body: &str) {
    let bridge = bridge.clone();
    let (title, body) = (crate::zh::text(title).into_owned(), crate::zh::text(body).into_owned());
    tokio::spawn(async move {
        if let Err(e) = bridge.notify(&title, &body).await {
            tracing::warn!("couldn't post a notification: {e}");
        }
    });
}

/// Until Minis is in front again, as `minis-bonjour list` reports it, asking
/// the user back with a notification. Returns at once if Minis is already in
/// front, or if the bridge can't say.
async fn wait_for_return(setup: &HostSetup) {
    let in_background = |setup: &HostSetup| {
        let bridge = setup.bridge.clone();
        async move {
            bridge
                .bonjour_list()
                .await
                .map(|l| l.app_in_background)
                .unwrap_or(false)
        }
    };
    if !in_background(setup).await {
        return;
    }
    ui::status("paired: go back to Minis to carry on");
    if setup.notify {
        notify(
            &setup.bridge,
            "siboot paired this iPhone",
            "Go back to Minis: siboot carries on there.",
        );
    }
    let deadline = tokio::time::Instant::now() + RETURN_WAIT;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !in_background(setup).await {
            // Let Minis finish coming forward before its sheet is closed.
            tokio::time::sleep(Duration::from_millis(500)).await;
            return;
        }
    }
}

fn pairing_failed(e: &idevice::IdeviceError) -> Fail {
    let advice = if is_wrong_code(e) {
        "The code didn't match. Run siboot again and type the new code exactly."
    } else {
        "Pairing didn't finish. Run siboot again, and tap the entry again in Settings."
    };
    Fail::new(advice, chain(e))
}

/// idevice's `SrpAuthFailed`: the client's proof didn't match the code.
fn is_wrong_code(e: &idevice::IdeviceError) -> bool {
    chain(e).to_ascii_lowercase().contains("srp")
}

/// idevice's conversation waits on the iPhone without a limit:
/// `code_request` until the code is shown, then `code_entry` until it ends.
async fn within_limits<T>(
    conversation: impl Future<Output = T>,
    code_shown: oneshot::Receiver<()>,
    limits: Limits,
) -> Result<T> {
    tokio::pin!(conversation);
    tokio::select! {
        biased;
        done = &mut conversation => return Ok(done),
        // An error means the PIN callback was dropped uncalled, which only
        // happens as the conversation ends, so it disables this branch.
        Ok(()) = code_shown => {}
        () = tokio::time::sleep(limits.code_request) => {
            return Err(Fail::new(
                "The iPhone connected but stopped before asking for a code. Tap the entry in \
                 Settings again, or run siboot again.",
                format!("no code request within {}", spoken(limits.code_request)),
            ));
        }
    }
    tokio::time::timeout(limits.code_entry, conversation)
        .await
        .map_err(|_| {
            Fail::new(
                format!(
                    "The code wasn't entered within {}. Run siboot again for a new one.",
                    spoken(limits.code_entry)
                ),
                "code entry timed out",
            )
        })
}

/// "30 seconds", "10 minutes".
fn spoken(d: Duration) -> String {
    let secs = d.as_secs();
    let (n, unit) = if secs >= 60 && secs.is_multiple_of(60) {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

fn parse_alt_irk(text: &str) -> Option<[u8; 16]> {
    let bytes = hex::decode(text).ok()?;
    bytes.try_into().ok()
}

/// Save immediately after pair-setup, before waiting for the UI or Apple.
/// Never truncate an existing pairing on an interrupted or failed write.
fn save(path: &Path, file: &[u8]) -> Result<()> {
    let failed = |e: std::io::Error| Fail::new(
        format!("Couldn't save the pairing file at {}.", path.display()), e.to_string(),
    );
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let temp = path.with_file_name(format!(".siboot-pair-{}.tmp", uuid::Uuid::new_v4()));
    write_private(path, &temp, file).map_err(failed)
}

fn write_private(path: &Path, temp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temp)?;
    let written = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = written.and_then(|_| std::fs::rename(temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn a_transport_outage_cannot_trigger_replacement_of_the_saved_pairing() {
        let failure = Fail { keep_pairing: true, ..Fail::new("Local service unavailable", "connection reset") };
        let result = verify_saved(async { Err(failure) }).await.unwrap_err();
        assert!(result.keep_pairing);
        assert_eq!(result.raw, "connection reset");
        let rejected = Fail::new("Pairing rejected", "pair-verify failed");
        assert!(verify_saved(async { Err(rejected) }).await.unwrap().is_some());
    }
    use crate::fake_iphone;

    const QUICK_LIMITS: Limits = Limits {
        device: Duration::from_secs(20),
        code_request: Duration::from_secs(20),
        code_entry: Duration::from_secs(20),
    };

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("siboot-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn unlock_requirement_preserves_saved_pairing_and_never_starts_repair() {
        let home = temp_home("recent-unlock");
        let path = home.join("rp_pairing_file.plist");
        let original = b"existing pairing must stay byte-identical";
        std::fs::write(&path, original).unwrap();
        let crate::Parsed::Run(args) = crate::parse_args(["--home".to_string(), home.to_string_lossy().into_owned()]).unwrap() else {
            panic!("expected run arguments");
        };
        let mut device = Device::new(args.device);
        let result = saved_plan(
            &path, &mut device, Some(args.device),
            |_| async { Err(Fail::recent_unlock()) }, |_| panic!("unlock is not a rejection"),
        ).await;
        assert!(matches!(result, Err(ref failure) if failure.needs_recent_unlock));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn an_accepted_saved_pairing_skips_pair_setup_and_keeps_its_file() {
        let home = temp_home("accepted-saved-pairing");
        let path = home.join("rp_pairing_file.plist");
        let original = b"existing verified pairing";
        std::fs::write(&path, original).unwrap();
        let crate::Parsed::Run(args) = crate::parse_args(["--home".to_string(), home.to_string_lossy().into_owned()]).unwrap() else {
            panic!("expected run arguments");
        };
        let mut device = Device::new(args.device);
        let plan = saved_plan(&path, &mut device, Some(args.device), |_| async { Ok(()) },
            |_| panic!("a verified pairing needs no prompt")).await.unwrap();
        assert!(matches!(plan, PairingPlan::Accepted(at) if at == args.device));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn missing_record_still_allows_first_pairing() {
        let home = temp_home("first-setup");
        let path = home.join("rp_pairing_file.plist");
        let mut device = Device::isolated("127.0.0.1:1".parse().unwrap());
        let plan = saved_plan(&path, &mut device, None, |_| async { panic!("no record") },
            |_| panic!("no recovery prompt")).await.unwrap();
        assert!(matches!(plan, PairingPlan::First));
        assert!(!path.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn restart_after_failed_sign_in_waits_for_the_saved_pairing() {
        let home = temp_home("retry-after-sign-in");
        let path = home.join("rp_pairing_file.plist");
        save(&path, b"saved before Apple sign-in").unwrap();
        crate::account::route_tests::fail_before_password(&home).await;
        assert_eq!(std::fs::read(&path).unwrap(), b"saved before Apple sign-in");
        let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = service.local_addr().unwrap();
        let mut device = Device::isolated(at);
        let worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(55)).await;
            crate::preflight::tests::serve_pairing(service);
        });
        let plan = saved_plan(&path, &mut device, None, |found| async move {
            assert_eq!(found, at);
            Ok(())
        }, |_| panic!("must not ask for another code")).await.unwrap();
        worker.await.unwrap();
        assert!(matches!(plan, PairingPlan::Accepted(found) if found == at));
        assert_eq!(device.answered(), Some(at));
        assert_eq!(std::fs::read(&path).unwrap(), b"saved before Apple sign-in");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn missed_listener_never_replaces_a_saved_record_without_a_choice() {
        let home = temp_home("saved-missing");
        let path = home.join("rp_pairing_file.plist");
        save(&path, b"original").unwrap();
        let held = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = held.local_addr().unwrap();
        for action in [PairingChoice::Stop, PairingChoice::Unattended, PairingChoice::Replace] {
            let mut device = crate::preflight::tests::incomplete_device(addr, addr.port());
            let result = saved_plan(&path, &mut device, None, |_| async { panic!("no service") },
                |f| { assert!(f.keep_pairing); action }).await;
            match action {
                PairingChoice::Stop => assert!(result.unwrap_err().by_user),
                PairingChoice::Unattended => assert!(result.unwrap_err().keep_pairing),
                PairingChoice::Replace => assert!(matches!(result, Ok(PairingPlan::Replace(_)))),
                PairingChoice::Retry => unreachable!(),
            }
            assert_eq!(std::fs::read(&path).unwrap(), b"original");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_disconnected_verify_rechecks_the_original_file_only_once() {
        let home = temp_home("saved-reset");
        let path = home.join("rp_pairing_file.plist");
        save(&path, b"original").unwrap();
        let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = service.local_addr().unwrap();
        crate::preflight::tests::serve_pairing(service);
        let mut device = Device::isolated(at);
        let calls = std::cell::Cell::new(0);
        let verify = |_| {
            calls.set(calls.get() + 1);
            let first = calls.get() == 1;
            async move {
                if first {
                    return Err(Fail { keep_pairing: true, ..Fail::new("reset", "reset") });
                }
                Ok(())
            }
        };
        let plan = saved_plan(&path, &mut device, Some(at), verify,
            |_| panic!("should have reconnected")).await.unwrap();
        assert!(matches!(plan, PairingPlan::Accepted(found) if found == at));
        assert_eq!(calls.get(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn explicit_reconnect_verifies_the_new_address_before_acceptance() {
        let home = temp_home("saved-moved");
        let path = home.join("rp_pairing_file.plist");
        save(&path, b"original").unwrap();
        let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = service.local_addr().unwrap();
        crate::preflight::tests::serve_pairing(service);
        let mut device = Device::isolated(at);
        let old = SocketAddr::new(at.ip(), 1);
        let choices = std::cell::Cell::new(0);
        let plan = saved_plan(&path, &mut device, Some(old), |addr| async move {
            if addr == old { return Err(Fail::new("rejected", "verify")); }
            assert_eq!(addr, at);
            Ok(())
        }, |_| {
            assert_eq!(choices.replace(1), 0);
            PairingChoice::Retry
        }).await.unwrap();
        assert!(matches!(plan, PairingPlan::Accepted(found) if found == at));
        assert_eq!(choices.get(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn failed_pairing_write_and_stale_temp_preserve_existing_records() {
        let home = temp_home("atomic-record");
        let path = home.join("rp_pairing_file.plist");
        let tmp = home.join("occupied.tmp");
        save(&path, b"first").unwrap();
        save(&tmp, b"unrelated").unwrap();
        assert!(write_private(&path, &tmp, b"interrupted").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(std::fs::read(&tmp).unwrap(), b"unrelated");
        let temp = home.join("ours.tmp");
        assert!(write_private(&home, &temp, b"fail on rename").is_err());
        assert!(!temp.exists());
        save(&path, b"replacement").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 2);
        std::fs::remove_dir_all(home).unwrap();
    }

    // ------------------------------------------------------------ pairing here

    fn test_setup(
        bridge: Bridge,
        advertise: bool,
        pin_hook: Option<mpsc::UnboundedSender<String>>,
    ) -> HostSetup {
        HostSetup {
            bridge,
            advertise,
            name: "siboot test".into(),
            keepalive_dir: None,
            notify: false,
            limits: QUICK_LIMITS,
            pin_hook,
            player_check: Duration::from_millis(200),
        }
    }

    /// A whole pairing, the fake iPhone dialling the listener straight away,
    /// as Settings dials the advertised port.
    async fn pair_once(home: &Path, bridge: Option<Bridge>) -> (Paired, fake_iphone::Outcome) {
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pin_tx, mut pin_rx) = mpsc::unbounded_channel();
        let advertise = bridge.is_some();
        let setup = test_setup(bridge.unwrap_or_default(), advertise, Some(pin_tx));
        let identity = Identity::load(&out, home).await;
        let host = run_host(listener, setup, identity, &out, home);
        let phone = fake_iphone::pair(addr, async move { pin_rx.recv().await.unwrap() });
        let (host, phone) = tokio::join!(host, phone);
        (host.expect("host paired"), phone.expect("phone paired"))
    }

    pub(crate) async fn pair_after_missing_service(home: &Path) {
        let (_, first) = pair_once(home, Some(Bridge::from_env())).await;
        let (_, again) = pair_once(home, Some(Bridge::from_env())).await;
        assert_eq!(first.host_identifier, again.host_identifier);
        assert_eq!(first.host_public_key, again.host_public_key);
        let saved = RpPairingFile::read_from_file(home.join("rp_pairing_file.plist")).await.unwrap();
        assert_eq!(saved.identifier, again.host_identifier);
        assert_eq!(saved.public_key_bytes(), again.host_public_key);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_iphone_pairs_and_the_file_holds_the_host_it_saw() {
        let home = temp_home("pair");
        let (paired, phone) = pair_once(&home, None).await;
        assert_eq!(paired.name, fake_iphone::NAME);
        assert_eq!(paired.model, fake_iphone::MODEL);

        let saved = RpPairingFile::read_from_file(home.join("rp_pairing_file.plist"))
            .await
            .unwrap();
        // The identity the iPhone was given in M6 is the one on disk…
        assert_eq!(saved.identifier, phone.host_identifier);
        assert_eq!(saved.public_key_bytes(), phone.host_public_key);
        // …the iPhone's altIRK came back in M5 and was kept…
        assert_eq!(saved.alt_irk.as_deref(), Some(&fake_iphone::ALT_IRK[..]));
        // …and the host's own altIRK was kept for the next run.
        assert_eq!(std::fs::read_to_string(home.join("host_alt_irk")).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(home.join("rp_pairing_file.plist"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pairing_again_keeps_the_host_identity() {
        let home = temp_home("again");
        let (_, first) = pair_once(&home, None).await;
        let alt_irk = std::fs::read_to_string(home.join("host_alt_irk")).unwrap();
        let (_, second) = pair_once(&home, None).await;
        assert_eq!(first.host_identifier, second.host_identifier);
        assert_eq!(first.host_public_key, second.host_public_key);
        assert_eq!(std::fs::read_to_string(home.join("host_alt_irk")).unwrap(), alt_irk);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn through_minis_the_advert_matches_and_is_withdrawn() {
        let home = temp_home("bridge");
        let stub = fake_iphone::minis_stub(&home);
        let (_, phone) = pair_once(&home, Some(Bridge::in_dir(&stub))).await;

        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        let advertise = lines
            .iter()
            .find(|l| l.starts_with("minis-bonjour advertise"))
            .expect("advertised");
        let words: Vec<&str> = advertise.split(' ').collect();
        // advertise <type> <name> <port> key=value…
        assert_eq!(words[2], PAIRABLE_HOST_TYPE);
        assert_eq!(words[3], phone.host_identifier, "instance name is the identifier");
        for key in ["name", "identifier", "authTag", "model", "flags", "ver", "minVer"] {
            assert!(
                words.iter().any(|w| w.starts_with(&format!("{key}="))),
                "TXT {key} missing: {advertise}"
            );
        }
        assert!(words.contains(&format!("identifier={}", phone.host_identifier).as_str()));
        assert!(
            lines.iter().any(|l| l.starts_with("minis-bonjour stop adv-1")),
            "the advertisement wasn't withdrawn: {calls}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pairing_host_left_from_before_is_withdrawn_first() {
        let home = temp_home("leftover");
        let stub = fake_iphone::minis_stub(&home);
        std::fs::write(home.join("minis-leftover"), b"").unwrap();
        pair_once(&home, Some(Bridge::in_dir(&stub))).await;
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        let withdrawn = calls.find("minis-bonjour stop adv-0").expect("the leftover was withdrawn");
        let advertised = calls.find("minis-bonjour advertise").unwrap();
        assert!(withdrawn < advertised, "{calls}");
    }

    /// The first `advertise` is refused as iOS refuses it while its Local
    /// Network question is unanswered: siboot says what to allow, asks again,
    /// and pairs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_network_refusal_asks_again_and_pairs() {
        let home = temp_home("denied");
        let stub = fake_iphone::minis_stub(&home);
        std::fs::write(home.join("minis-deny-once"), b"").unwrap();
        pair_once(&home, Some(Bridge::in_dir(&stub))).await;
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        assert_eq!(calls.matches("minis-bonjour advertise").count(), 2, "{calls}");
        assert!(!home.join("minis-deny-once").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_that_cant_be_fixed_in_settings_ends_the_run() {
        let home = temp_home("undeclared");
        let stub = fake_iphone::minis_stub(&home);
        std::fs::write(home.join("minis-undeclared"), b"").unwrap();
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let setup = test_setup(Bridge::in_dir(&stub), true, None);
        let identity = Identity::load(&out, &home).await;
        let failure = run_host(listener, setup, identity, &out, &home).await.err().unwrap();
        assert!(failure.advice.contains("can't advertise"), "{}", failure.advice);
        assert!(failure.advice.contains("1.16"), "{}", failure.advice);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_silence_plays_until_the_user_is_back_in_minis() {
        let home = temp_home("back");
        let stub = fake_iphone::minis_stub(&home);
        let marker = home.join("minis-background");
        std::fs::write(&marker, b"").unwrap();
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pin_tx, mut pin_rx) = mpsc::unbounded_channel();
        let mut setup = test_setup(Bridge::in_dir(&stub), true, Some(pin_tx));
        setup.keepalive_dir = Some(home.clone());
        setup.notify = true;
        let identity = Identity::load(&out, &home).await;
        let host = run_host(listener, setup, identity, &out, &home);
        let log = home.join("minis-calls.log");
        let phone = async {
            let paired = fake_iphone::pair(addr, async move { pin_rx.recv().await.unwrap() }).await;
            // Still in Settings for a moment after typing the code.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let calls = std::fs::read_to_string(&log).unwrap();
            assert!(
                !calls.contains("apple-player stop"),
                "the silence stopped with Minis in the background: {calls}"
            );
            std::fs::remove_file(&marker).unwrap();
            paired
        };
        let (host, phone) = tokio::join!(host, phone);
        host.expect("host paired");
        phone.expect("phone paired");
        let calls = std::fs::read_to_string(&log).unwrap();
        let played = calls.find("apple-player play").expect("the silence played");
        let code = calls.find("--title siboot 配对码").expect("the code was posted");
        let asked_back = calls.find("--title siboot 配对成功").expect("asked back to Minis");
        let stopped = calls.find("apple-player stop").expect("the silence was stopped");
        assert!(played < code && code < asked_back && asked_back < stopped, "{calls}");
        // The first notification went out while Minis was still in front.
        let ready = calls.find("--title 与 siboot test 配对已就绪").expect("said it's ready");
        assert!(ready < code, "{calls}");
    }

    /// The player's sheet swiped away while siboot waits for Settings: it's
    /// opened again, and the pairing goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_player_is_opened_again() {
        let home = temp_home("closed");
        let stub = fake_iphone::minis_stub(&home);
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pin_tx, mut pin_rx) = mpsc::unbounded_channel();
        let mut setup = test_setup(Bridge::in_dir(&stub), true, Some(pin_tx));
        setup.keepalive_dir = Some(home.clone());
        let identity = Identity::load(&out, &home).await;
        let host = run_host(listener, setup, identity, &out, &home);
        let log = home.join("minis-calls.log");
        let plays = |log: &Path| {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .matches("apple-player play")
                .count()
        };
        let phone = async {
            // The stub logs `play` before removing its old closed marker.
            // A status poll proves that first command has finished, so closing
            // the player now cannot race with that startup cleanup.
            while !std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("apple-player status")
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            std::fs::write(home.join("minis-player-closed"), b"").unwrap();
            for _ in 0..100 {
                if plays(&log) >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            fake_iphone::pair(addr, async move { pin_rx.recv().await.unwrap() }).await
        };
        let (host, phone) = tokio::join!(host, phone);
        host.expect("host paired");
        phone.expect("phone paired");
        assert_eq!(plays(&log), 2, "{}", std::fs::read_to_string(&log).unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wrong_code_gets_another_try() {
        let home = temp_home("wrongcode");
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pin_tx, mut pin_rx) = mpsc::unbounded_channel();
        let setup = test_setup(Bridge::default(), false, Some(pin_tx));
        let identity = Identity::load(&out, &home).await;
        let host = run_host(listener, setup, identity, &out, &home);
        // A typo, then the entry tapped again and the new code typed.
        let phones = async move {
            let first = fake_iphone::pair(addr, async { "000000".to_string() }).await;
            let _ignored = pin_rx.recv().await.unwrap();
            let second = fake_iphone::pair(addr, async move { pin_rx.recv().await.unwrap() }).await;
            (first, second)
        };
        let (host, (first, second)) = tokio::join!(host, phones);
        assert!(first.is_err(), "the first phone typed a wrong code");
        second.expect("the second try paired");
        assert_eq!(host.expect("host paired on the second try").name, fake_iphone::NAME);
        assert!(out.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_wrong_codes_end_the_run_and_say_why() {
        let home = temp_home("wrong3");
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let setup = test_setup(Bridge::default(), false, None);
        let identity = Identity::load(&out, &home).await;
        let host = run_host(listener, setup, identity, &out, &home);
        let phones = async move {
            for _ in 0..MAX_ATTEMPTS {
                let paired = fake_iphone::pair(addr, async { "000000".to_string() }).await;
                assert!(paired.is_err(), "a wrong code paired");
            }
        };
        let (host, ()) = tokio::join!(host, phones);
        let failure = host.err().expect("host should give up");
        assert!(failure.advice.contains("code didn't match"), "{}", failure.advice);
        assert!(!out.exists(), "no pairing file for a failed pairing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_that_drops_before_the_code_doesnt_end_pairing() {
        let home = temp_home("stray");
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Queued ahead of the phone, and gone before saying anything.
        drop(std::net::TcpStream::connect(addr).unwrap());
        let (pin_tx, mut pin_rx) = mpsc::unbounded_channel();
        let setup = test_setup(Bridge::default(), false, Some(pin_tx));
        let identity = Identity::load(&out, &home).await;
        let host = run_host(listener, setup, identity, &out, &home);
        let phone = fake_iphone::pair(addr, async move { pin_rx.recv().await.unwrap() });
        let (host, phone) = tokio::join!(host, phone);
        assert_eq!(host.expect("host paired after the stray connection").name, fake_iphone::NAME);
        phone.expect("phone paired");
        assert!(out.exists());
    }

    #[tokio::test]
    async fn nobody_connecting_ends_with_advice() {
        let home = temp_home("idle");
        let out = home.join("rp_pairing_file.plist");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut setup = test_setup(Bridge::default(), false, None);
        setup.limits.device = Duration::from_millis(200);
        let identity = Identity::load(&out, &home).await;
        let failure = run_host(listener, setup, identity, &out, &home).await.err().unwrap();
        assert!(failure.advice.contains("Nobody tapped"), "{}", failure.advice);
    }

    #[tokio::test]
    async fn minis_without_its_bonjour_bridge_says_to_update() {
        let home = temp_home("old-minis");
        let empty = home.join("no-commands");
        std::fs::create_dir_all(&empty).unwrap();
        let why = can_pair_here(&Bridge::in_dir(&empty)).await.err().unwrap();
        assert!(why.contains("1.16"), "{why}");

        let stub = fake_iphone::minis_stub(&home);
        assert_eq!(can_pair_here(&Bridge::in_dir(&stub)).await, Ok(true));
        std::fs::write(home.join("minis-undeclared"), b"").unwrap();
        let why = can_pair_here(&Bridge::in_dir(&stub)).await.err().unwrap();
        assert!(why.contains("can't advertise"), "{why}");
    }

    #[test]
    fn words_and_irks() {
        assert_eq!(spoken(LIMITS.device), "10 minutes");
        assert_eq!(spoken(LIMITS.code_request), "30 seconds");
        assert_eq!(spoken(Duration::from_secs(60)), "1 minute");
        assert_eq!(parse_alt_irk("00112233445566778899aabbccddeeff").unwrap()[15], 0xff);
        assert!(parse_alt_irk("0011").is_none());
        assert!(parse_alt_irk("zz112233445566778899aabbccddeeff").is_none());
    }

    #[test]
    fn the_saved_pairing_file_only_this_user_can_read() {
        let home = temp_home("save");
        let path = home.join("rp_pairing_file.plist");
        let file = RpPairingFile::generate("siboot test").to_bytes();
        save(&path, &file).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}