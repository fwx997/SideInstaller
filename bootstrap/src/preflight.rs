//! Step 1: is everything the later steps need actually here?
//!
//! Each check names what to change when it fails: Open Minis, which has to be
//! 1.16 or later, the internet, for sign-in and the download, and LocalDevVPN,
//! which carries everything to this iPhone. `siboot check` also says whether
//! this Open Minis can pair the iPhone.
//!
//! SideInstaller is downloaded here, before the iPhone is dialed
//! (download.rs): where GitHub is blocked, the VPN that reaches it is on until
//! then, and LocalDevVPN only from then on. When nothing answers at the
//! iPhone's address after that, siboot asks for LocalDevVPN and dials again.
//!
//! The iPhone's pairing service is nearly always on port 49152, but not
//! always, and an iPhone that has never been paired doesn't seem to run it at
//! all ([`Device`]). So this step finds it when it's there ([`reach`]), and
//! step 2 looks again once the iPhone is paired. The later steps dial
//! wherever it answered.

use std::collections::VecDeque;
use std::future::Future;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use idevice::remote_pairing::{RemotePairingClient, RpPairingSocket};
use idevice::IdeviceError;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::{timeout, Instant};

use crate::bridge::{Bridge, BridgeError, InternetPath};
use crate::download::{self, Ipa};
use crate::fail::{chain, Fail, Result};
use crate::{mobile, ui, Args, Command};

/// Open Minis in the App Store app, for the page's button. The page hands
/// links that aren't http to iOS, so this opens the App Store itself.
pub const MINIS_APP_STORE: &str = "itms-apps://apps.apple.com/app/id6759188481";

/// What an Open Minis older than 1.16 is told.
pub const OLD_MINIS: &str = "This Open Minis is older than 1.16, and siboot needs Open Minis 1.16 \
     or later: it's the first that can pair this iPhone. Update Open Minis in the App Store, open \
     it again and run siboot.";

/// What step 1 found.
pub struct Checked {
    /// The internet was checked too.
    pub online: bool,
    /// The iPhone's pairing service: where it answered, or that nothing has
    /// answered as it yet.
    pub device: Device,
    /// With the internet checked: the IPA. A full run has it here for step 5;
    /// `siboot check` only looked.
    pub ipa: Option<Ipa>,
}

/// Asked for when nothing answers at the iPhone's address once SideInstaller
/// is here: no VPN carries it, or one that isn't LocalDevVPN, like one that
/// reaches GitHub where it's blocked.
const SWITCH_TITLE: &str = "Connect LocalDevVPN";
const SWITCH_STEPS: [&str; 2] = [
    "Open LocalDevVPN and connect it. iOS runs one VPN at a time, so it takes the place of any \
     other: siboot has SideInstaller already, and doesn't need GitHub again.",
    "Come back to Minis once LocalDevVPN shows Connected.",
];

/// Step 1's note when nothing answers as the pairing service, and siboot
/// hasn't paired this iPhone before.
pub const NOT_YET: &str = "Nothing on this iPhone answers as its pairing service yet, as on any \
     iPhone that has never been paired. siboot pairs it first, then looks again.";
/// A missed listener cannot establish that the pairing was removed.
pub const RETRY_SAVED: &str = "Reconnecting with the saved pairing";

pub const SERVICE_UNAVAILABLE: &str = "The pairing service is still unavailable after retrying. \
     Check LocalDevVPN and Developer Mode. The pairing file is kept.";

pub async fn run(args: &Args) -> Result<Checked> {
    let in_minis = crate::web::available() || std::env::var_os("SIBOOT_MINIS_BIN").is_some();
    let bridge = Bridge::from_env();
    if in_minis {
        ui::activity("checking this Open Minis");
        check_minis(&bridge).await?;
        ui::ok("this Open Minis is 1.16 or later");
    }
    // The tunnel stays on this iPhone; sign-in and the download don't.
    let online = args.command == Command::All || args.command == Command::Check;
    let installs = args.command == Command::All;
    let ipa = if online {
        check_apple().await?;
        let mode = if installs { download::Mode::Get } else { download::Mode::Look };
        Some(download::get(args, mode).await?)
    } else {
        None
    };
    let kept = |f: Fail| match &ipa {
        Some(ipa) if installs && ipa.github => with_kept_note(f, ipa),
        _ => f,
    };
    let mut device = Device::with_cache(args.device, &args.home);
    let paired = args.pairing_path().exists();
    let prepared = device.prepare_pairing(
        args.command,
        paired,
        (in_minis && args.device.ip() == crate::DEFAULT_DEVICE_IP).then_some(&bridge),
    ).await;
    // Even after cellular recovery, an interactive install can retry the
    // saved pairing in step 2. Never swallow cancellation or a VPN error.
    continue_after_discovery(prepared, args.command, paired, ui::interactive()).map_err(kept)?;
    if args.command == Command::Check {
        ui::activity("checking that Open Minis can pair this iPhone");
        match crate::pairing::can_pair_here(&crate::bridge::Bridge::from_env()).await {
            Ok(true) => ui::ok("Open Minis can pair this iPhone, and post the code as a notification"),
            Ok(false) => {
                ui::ok("Open Minis can pair this iPhone");
                ui::warn("Minis's notifications are off, so the pairing code will show only in Minis.");
            }
            Err(why) => ui::warn(&format!(
                "{why} The pairing then has to come from a file saved before: {}",
                crate::pairing::UPDATE_MINIS
            )),
        }
    }
    Ok(Checked { online, device, ipa })
}

pub(crate) fn continue_after_discovery(
    result: Result<()>, command: Command, paired: bool, interactive: bool,
) -> Result<()> {
    match result {
        Err(f) if command == Command::All && paired && interactive
            && f.keep_pairing && !f.by_user && !f.needs_recent_unlock
            && f.advice == SERVICE_UNAVAILABLE => Ok(()),
        other => other,
    }
}

/// A run that reached GitHub and stopped at the iPhone: SideInstaller is kept
/// now, so the next one, with LocalDevVPN, needn't reach GitHub.
fn with_kept_note(f: Fail, ipa: &Ipa) -> Fail {
    Fail {
        advice: format!(
            "{} {} is downloaded and kept, so the next run doesn't need GitHub.",
            f.advice,
            ipa.name()
        ),
        ..f
    }
}

/// The iPhone's pairing service, remotepairingd's RPPairing listener, and
/// where it answered once it has.
///
/// It isn't always on 49152 ([`reach`]), and an iPhone that has never been
/// paired doesn't seem to run it at all. Reports of step 1 stopping with
/// LocalDevVPN connected came in from iPhones and iPads on iOS and iPadOS
/// 27.0.1 to 27.2.1 (siboot#1, #3 and #6, SideInstaller#136, #138 and #139,
/// 2026-11-12 to 11-19): 49152 took the connection and reset or closed it at
/// the first message, and with 0.19.1 no other port answered either. Each
/// report that said how the iPhone had been set up said it had never been
/// paired with a computer, or that Developer Mode had never shown in
/// Settings. The iPhones that answered had all been paired. Pairing doesn't
/// need the service, since the iPhone dials siboot to pair, so siboot pairs
/// first and looks for it again then ([`Device::look`] with `further`).
pub struct Device {
    /// The address siboot was given: 10.7.0.1:49152 unless `--device-ip` or
    /// `--port` say otherwise.
    asked: SocketAddr,
    /// The ports knocked on when it isn't at `asked`.
    ports: Vec<u16>,
    knocks: &'static Knocks,
    /// Where it answered.
    at: Option<SocketAddr>,
    /// What answered instead, the last time nothing answered as it, for the
    /// log.
    missed: String,
    /// The reachable port range was searched without a pairing handshake.
    searched: bool,
    /// A bounded search ended before completing; recovery is still available.
    search_incomplete: bool,
    /// The interactive path already made its short check before calling the helper.
    briefly_checked: bool,
    /// A successful port is a hint for the next run, never proof of readiness.
    cache: Option<PathBuf>,
    hinted: Vec<u16>,
    native_discovery: bool,
}

impl Device {
    #[cfg(test)]
    pub(crate) fn isolated(asked: SocketAddr) -> Self {
        Self::with(asked, Vec::new(), &KNOCKS)
    }

    pub fn new(asked: SocketAddr) -> Self {
        let mut device = Self::with(asked, DYNAMIC_PORTS.collect(), &KNOCKS);
        device.native_discovery = true;
        device
    }

    fn with_cache(asked: SocketAddr, home: &Path) -> Self {
        let mut device = Self::new(asked);
        let path = home.join("pairing-service-address");
        let cached = std::fs::read_to_string(&path).ok()
            .and_then(|value| value.trim().parse::<SocketAddr>().ok());
        if let Some(at) = cached.filter(|at| at.ip() == asked.ip() && at.port() != asked.port()) {
            device.hinted.push(at.port());
        }
        device.cache = Some(path);
        device
    }

    fn with(asked: SocketAddr, ports: Vec<u16>, knocks: &'static Knocks) -> Self {
        Self {
            asked,
            ports,
            knocks,
            at: None,
            missed: String::new(),
            searched: false,
            search_incomplete: false,
            briefly_checked: false,
            cache: None,
            hinted: Vec::new(),
            native_discovery: false,
        }
    }

    /// Where the service answered, once it has.
    pub fn answered(&self) -> Option<SocketAddr> {
        self.at
    }

    /// What each port did instead, when nothing answered as the service.
    pub fn missed(&self) -> &str {
        &self.missed
    }

    /// Common route preparation, followed by separate ordinary and cellular
    /// policies. A saved file alone does not prove the iPhone still runs its
    /// pairing service: ordinary networks must be able to reach step 2.
    pub(crate) async fn prepare_pairing(
        &mut self,
        command: Command,
        paired: bool,
        bridge: Option<&Bridge>,
    ) -> Result<()> {
        ui::activity(&format!("reaching this iPhone at {}", self.asked));
        let interactive = command == Command::All && ui::interactive();
        let first = self.probe_with_vpn(bridge, interactive).await;
        let network = mobile::refresh_network().await;
        let further = command == Command::Check || paired;
        if network == InternetPath::Cellular && paired && interactive {
            self.look_before_recovery(first, further).await?;
        } else {
            self.look_after(first, further).await?;
        }
        let Some(failure) = self.missing_service() else { return Ok(()); };
        if command == Command::Check { return Err(failure); }
        // An ordinary path moves to saved verification or first pairing
        // without entering the cellular recovery flow.
        if network != InternetPath::Cellular { return Ok(()); }
        self.recover_mobile_data(paired).await?;
        // Only an active cellular recovery may stop before pairing. Wi-Fi,
        // wired and unknown paths retain the original pair-first flow. A
        // network switch during recovery clears mobile::is_on() as well.
        if (mobile::network_is_cellular() || mobile::needs_network_reminder()) && paired && self.at.is_none() {
            return Err(Fail { keep_pairing: true, ..Fail::new(SERVICE_UNAVAILABLE, self.missed()) });
        }
        Ok(())
    }

    /// Look for the service at the address siboot was given and, when
    /// `further` or when that address drops the connection, on the iPhone's
    /// other ports. `Ok(None)`: LocalDevVPN carries the connections, but
    /// nothing answers as the service. An `Err` says nothing gets through.
    pub async fn look(&mut self, further: bool) -> Result<Option<SocketAddr>> {
        if let Some(at) = self.at {
            return Ok(Some(at));
        }
        ui::activity(&format!("reaching this iPhone at {}", self.asked));
        let first = probe(self.asked).await;
        self.look_after(first, further).await
    }

    /// Only confirmed cellular paths use a short search before the helper.
    /// Ordinary paths retain complete discovery after pairing and on reconnect.
    pub async fn look_for_recovery(&mut self, further: bool) -> Result<Option<SocketAddr>> {
        if self.at.is_some() { return Ok(self.at); }
        ui::activity(&format!("reaching this iPhone at {}", self.asked));
        // A trip to Settings for pairing can outlive the loopback connection.
        let minis = crate::web::available() || std::env::var_os("SIBOOT_MINIS_BIN").is_some();
        let bridge = (minis && self.asked.ip() == crate::DEFAULT_DEVICE_IP).then(Bridge::from_env);
        let first = self.probe_with_vpn(bridge.as_ref(), false).await;
        if !ui::interactive() || mobile::refresh_network().await != InternetPath::Cellular {
            return self.look_after(first, further).await;
        }
        self.look_before_recovery(first, further).await
    }

    async fn look_before_recovery(
        &mut self,
        first: std::result::Result<Found, Miss>,
        further: bool,
    ) -> Result<Option<SocketAddr>> {
        let limit = self.knocks.longest.min(Duration::from_secs(3));
        let result = timeout(limit, self.look_after(first, further)).await;
        self.briefly_checked = true;
        match result {
            Ok(result) => result,
            Err(_) => {
                ui::progress_end();
                self.missed = format!("brief pairing discovery at {} reached its {} s limit", self.asked, limit.as_secs_f32());
                ui::detail(&self.missed);
                self.search_incomplete = true;
                self.searched = false;
                Ok(None)
            }
        }
    }

    /// `look`, with the address siboot was given dialed already: step 1 may
    /// have asked for LocalDevVPN and dialed again in between.
    async fn look_after(
        &mut self,
        first: std::result::Result<Found, Miss>,
        further: bool,
    ) -> Result<Option<SocketAddr>> {
        if let Some(at) = self.at {
            return Ok(Some(at));
        }
        self.briefly_checked = false;
        let result = self.reach_with_hints(first, further).await?;
        match result {
            Reached::At(at, found) => {
                self.remember(at, &found);
                Ok(Some(at))
            }
            Reached::Nowhere { missed, searched } => {
                self.missed = missed;
                self.searched = searched;
                self.search_incomplete = false;
                Ok(None)
            }
            Reached::Incomplete(missed) => {
                self.missed = missed;
                self.searched = false;
                self.search_incomplete = true;
                Ok(None)
            }
        }
    }

    fn remember(&mut self, at: SocketAddr, found: &Found) {
        ui::ok(&format!(
            "this iPhone answers on {at} (RPPairing, wire protocol {})",
            found.wire_version
        ));
        if let Some(name) = &found.name {
            ui::detail(&format!("it calls itself \"{name}\""));
        }
        self.at = Some(at);
        if let Some(path) = &self.cache {
            // A failure to cache cannot invalidate a working handshake.
            let _ = std::fs::write(path, at.to_string());
        }
    }

    async fn reach_with_hints(
        &mut self,
        first: std::result::Result<Found, Miss>,
        further: bool,
    ) -> Result<Reached> {
        if first.is_ok() || matches!(&first, Err(Miss::Unreachable(_))) {
            return reach_from(self.asked, first, [], self.knocks, further).await;
        }
        if let Some(found) = self.find_hint().await { return Ok(found); }
        reach_from(self.asked, first, self.ports.iter().copied(), self.knocks, further).await
    }

    async fn find_hint(&mut self) -> Option<Reached> {
        if let Some(found) = self.check_hints().await { return Some(found); }
        if !self.native_discovery { return None; }
        let discovered = Bridge::from_env().pairing_ports().await;
        let new_ports: Vec<_> = discovered.into_iter().filter(|p| !self.hinted.contains(p)).collect();
        self.hinted.extend_from_slice(&new_ports);
        self.check_ports(&new_ports).await
    }

    async fn check_hints(&self) -> Option<Reached> {
        self.check_ports(&self.hinted).await
    }

    async fn check_ports(&self, ports: &[u16]) -> Option<Reached> {
        for port in ports.iter().copied().filter(|p| *p != self.asked.port() && *p != LOCKDOWN_PORT) {
            let addr = SocketAddr::new(self.asked.ip(), port);
            let (_, result) = knock(addr, self.knocks.connect, self.knocks.answer).await;
            if let Knock::Answered(found) = result {
                ui::detail(&format!("pairing service hint verified at {addr}; full sweep skipped"));
                return Some(Reached::At(addr, found));
            }
        }
        None
    }

    /// An unrelated listener can remain open on cellular. A search deadline
    /// leaves readiness unknown, but must not prevent connection recovery.
    pub fn missing_service(&self) -> Option<Fail> {
        if self.at.is_some() || (!self.searched && !self.search_incomplete) {
            return None;
        }
        if self.search_incomplete {
            return Some(Fail::new(
                "The pairing service has not answered yet. The search reached its time limit; connection recovery can continue. The pairing file is kept.",
                self.missed.clone(),
            ));
        }
        Some(Fail::new(
            format!(
                "No port at {} answers as this iPhone's pairing service. Check Developer Mode and LocalDevVPN.",
                self.asked.ip()
            ),
            self.missed.clone(),
        ))
    }

    /// Used before re-pairing and after a new pairing, while the saved file
    /// is still available for verification once the listener comes back.
    pub async fn recover_mobile_data(&mut self, paired: bool) -> Result<Option<SocketAddr>> {
        if self.missing_service().is_none() { return Ok(self.at); }
        if mobile::refresh_network().await != InternetPath::Cellular {
            return if self.briefly_checked || self.search_incomplete { self.look(true).await } else { Ok(self.at) };
        }
        mobile::check_recovery_transport()?;
        mobile::enable();
        let addr = self.asked;
        self.recover_mobile_data_with(paired, ui::interactive(), async move {
            mobile::retry_connection(addr).await;
            Ok(())
        }, crate::shortcuts::prepare()).await
    }

    async fn recover_mobile_data_with(
        &mut self,
        paired: bool,
        interactive: bool,
        retry: impl Future<Output = Result<()>>,
        prepare: impl Future<Output = Result<bool>>,
    ) -> Result<Option<SocketAddr>> {
        let at = if self.briefly_checked { self.at } else { self.recover_mobile_with(retry).await? };
        if at.is_some() || !paired || !interactive {
            return Ok(at);
        }
        if prepare.await? {
            // A successful shortcut confirms its radio changes, not that the
            // pairing listener is ready. Give the actual protocol time to start.
            return self.recover_guided_with(&mobile::WAITS, mobile::online).await;
        }
        if !mobile::network_is_cellular() { return self.look(true).await; }
        let _guide = mobile::connection_help();
        self.recover_guided_with(&mobile::WAITS, mobile::online).await
    }

    /// A small set of protocol-checked hints keeps the guided wait cool.
    /// The full scan runs only once more, after this wait, if still needed.
    async fn quick_probe(&self) -> Option<SocketAddr> {
        self.quick_answer().await.map(|(at, _)| at)
    }

    async fn quick_answer(&self) -> Option<(SocketAddr, Found)> {
        let mut ports = vec![self.asked.port()];
        ports.extend(self.hinted.iter().copied());
        if let Some(at) = self.probe_ports(&ports).await { return Some(at); }
        if self.native_discovery {
            return self.probe_ports(&Bridge::from_env().pairing_ports().await).await;
        }
        None
    }

    async fn probe_ports(&self, ports: &[u16]) -> Option<(SocketAddr, Found)> {
        for port in ports.iter().copied().filter(|port| *port != LOCKDOWN_PORT) {
            let at = SocketAddr::new(self.asked.ip(), port);
            let (_, result) = knock(at, self.knocks.connect, self.knocks.answer).await;
            if let Knock::Answered(found) = result { return Some((at, found)); }
        }
        None
    }

    fn reset_answer(&mut self) {
        if let Some(at) = self.at.take() {
            self.hinted.retain(|port| *port != at.port());
            if at.port() != self.asked.port() {
                self.hinted.insert(0, at.port());
            }
        }
    }

    // Only the known endpoint, cached port and native service hints. A
    // sleeping listener gets a short grace period, not another full search.
    pub(crate) async fn wait_for_saved(&mut self) -> Option<SocketAddr> {
        self.reset_answer();
        let limit = Duration::from_secs(8).min(self.knocks.longest);
        let answer = timeout(limit, self.wait_for_answer()).await.ok()?;
        self.remember(answer.0, &answer.1);
        Some(answer.0)
    }

    async fn wait_for_answer(&self) -> (SocketAddr, Found) {
        loop {
            if let Some(found) = self.quick_answer().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    }

    pub(crate) async fn reconnect_saved(&mut self) -> Result<Option<SocketAddr>> {
        self.reset_answer();
        self.look_for_recovery(true).await
    }

    async fn recover_guided_with<O, OF>(
        &mut self,
        waits: &mobile::Waits,
        online: O,
    ) -> Result<Option<SocketAddr>>
    where
        O: Fn() -> OF,
        OF: Future<Output = bool>,
    {
        if let Some(at) = mobile::wait_for_connection(waits, || self.quick_probe(), online).await {
            self.hinted.insert(0, at.port());
        }
        // Recheck even a verified hint: a transient network transition may
        // have closed it again. Never discard the saved pairing on a miss.
        self.look(true).await.map_err(mobile::not_mobile_data)
    }

    async fn recover_mobile_with(
        &mut self,
        enable: impl Future<Output = Result<()>>,
    ) -> Result<Option<SocketAddr>> {
        if self.missing_service().is_none() {
            return Ok(self.at);
        }
        enable.await?;
        // A second full sweep used to abort on its deadline before the helper
        // or manual guide ran. Keep this retry short and let recovery proceed.
        let limit = self.knocks.longest.min(Duration::from_secs(3));
        match timeout(limit, self.look(true)).await {
            Ok(result) => result.map_err(mobile::not_mobile_data),
            Err(_) => {
                ui::progress_end();
                ui::detail("the brief service retry reached its limit; continuing to network recovery");
                self.search_incomplete = true;
                self.searched = false;
                Ok(None)
            }
        }
    }
}

/// Stop in an Open Minis older than 1.16. Minis doesn't tell the shell its
/// version, but pairing needs `minis-bonjour`, which came with 1.16 (App
/// Store, 2026-11-14): a Minis without it is older. Any other answer, a
/// refusal included, comes from 1.16 or later, and is step 2's to explain.
/// Only run inside Minis (`minis-open` on the PATH): elsewhere there's no
/// `minis-bonjour` either.
pub async fn check_minis(bridge: &Bridge) -> Result<()> {
    match bridge.bonjour_types().await {
        Err(BridgeError::Missing(_)) => {
            ui::link("Update Open Minis", MINIS_APP_STORE);
            Err(Fail::known(OLD_MINIS))
        }
        _ => Ok(()),
    }
}

/// Apple's sign-in server answers over TLS. Its `gsa.apple.com` chains to
/// Apple Root CA, which Alpine's bundle lacks, so it's trusted here as
/// isideload's GrandSlam client trusts it. GitHub's turn is download.rs's.
async fn check_apple() -> Result<()> {
    let apple_root = reqwest::Certificate::from_der(isideload::sideload::cert_identity::APPLE_ROOT)
        .map_err(|e| Fail::new("Couldn't load Apple's root certificate.", e.to_string()))?;
    let client = reqwest::Client::builder()
        .user_agent(format!("siboot/{}", crate::VERSION))
        .timeout(Duration::from_secs(20))
        .add_root_certificate(apple_root)
        .build()
        .map_err(|e| Fail::new("Couldn't start an HTTPS client.", e.to_string()))?;

    // Any HTTP answer proves DNS, the route and the certificate chain.
    ui::activity("reaching Apple's sign-in server");
    match client
        .get("https://gsa.apple.com/grandslam/GsService2/lookup")
        .send()
        .await
    {
        Ok(_) => ui::ok("Apple's sign-in server answers"),
        Err(e) => {
            return Err(Fail::new(
                "Couldn't reach Apple's sign-in server (gsa.apple.com). Check the internet \
                 connection.",
                crate::error_text::error_text(&e),
            ))
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct Found {
    pub wire_version: i64,
    pub name: Option<String>,
}

impl Found {
    fn from_handshake(reply: &plist::Value) -> Self {
        let wire_version = reply
            .as_dictionary()
            .and_then(|d| d.get("wireProtocolVersion"))
            .and_then(|v| v.as_signed_integer())
            .unwrap_or(0);
        let name = reply
            .as_dictionary()
            .and_then(|d| d.get("peerDeviceInfo"))
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("name"))
            .and_then(|v| v.as_string())
            .map(str::to_string);
        Self { wire_version, name }
    }
}

/// The ports iOS hands a listener that asks for any free one
/// (`net.inet.ip.portrange.first` to `.last`).
const DYNAMIC_PORTS: RangeInclusive<u16> = 49152..=65535;
/// lockdownd's: the one fixed port in that range, and not the pairing service.
const LOCKDOWN_PORT: u16 = 62078;

/// What a look for the pairing service found.
enum Reached {
    /// Where it answered, and what it said.
    At(SocketAddr, Found),
    /// LocalDevVPN carried the connections, but nothing answered as the
    /// service: what did instead, and whether all other ports were searched.
    Nowhere { missed: String, searched: bool },
    /// The deadline cancelled remaining probes; no readiness claim is made.
    Incomplete(String),
}

/// Dial the pairing service at `addr`. When nothing there answers as the
/// service, and `further`, look for it on the iPhone's other `ports`; also
/// when `addr` neither took the connection nor refused it, since the other
/// ports then tell whether LocalDevVPN carries anything at all.
///
/// The service, remotepairingd's listener, takes whatever port iOS hands it
/// when it starts, and iOS hands TCP ports out in order from 49152, not at
/// random (`net.inet.tcp.randomize_ports` is 0, as on a Mac). Started first
/// after a restart, it gets 49152, which is why SideInstaller and StikDebug
/// dial that one blind. Started after something else, it gets a later one: on
/// 2026-11-18 one iPhone on a Wi-Fi advertised it (`_remotepairing._tcp`) on
/// 55021, while siboot users with Developer Mode on were refused at
/// 10.7.0.1:49152. Minis's shell can't browse Bonjour for that advert, so
/// siboot knocks on each port through LocalDevVPN instead. A closed port
/// refuses at once, so it takes seconds; from a Mac over Wi-Fi, 9 s.
///
/// `first` is how the dial of `addr` went: step 1 may have asked for
/// LocalDevVPN and dialed again in between.
async fn reach_from(
    addr: SocketAddr,
    first: std::result::Result<Found, Miss>,
    ports: impl IntoIterator<Item = u16>,
    knocks: &Knocks,
    further: bool,
) -> Result<Reached> {
    let (missed, refused, silent) = match first {
        Ok(found) => return Ok(Reached::At(addr, found)),
        Err(Miss::Unreachable(f)) => return Err(f),
        Err(Miss::Refused(raw)) => (raw, true, None),
        Err(Miss::Elsewhere(raw)) => (raw, false, None),
        // LocalDevVPN carries nothing, or only this port drops connections, as
        // 49152 did on an iPhone 17 Pro whose service was on 54833 (StikJIT's
        // probe through LocalDevVPN, and a Mac on its Wi-Fi: playport#55,
        // 2026-10-22). The other ports tell which.
        Err(Miss::Silent(f)) => (f.raw.clone(), false, Some(f)),
    };
    ui::detail(&format!("no pairing service at {addr}: {missed}"));
    // A refusal is looked past too: the iPhones that had never been paired
    // reset the connection, while one on mobile data refuses every port,
    // which only the other ports tell (mobile.rs).
    if !further && !refused && silent.is_none() {
        return Ok(Reached::Nowhere {
            missed: format!("{addr}: {missed}"),
            searched: false,
        });
    }
    ui::status("looking for this iPhone's pairing service on its other ports");
    let ports = others(addr.port(), ports);
    let count = ports.len();
    let started = Instant::now();
    let search = search(addr.ip(), ports, knocks).await;
    ui::progress_end();
    let took = started.elapsed().as_secs_f32();
    match search {
        Search::Found(moved, found, knocked) => {
            ui::detail(&format!(
                "found it on port {} after {knocked} of {count} ports, in {took:.1} s",
                moved.port()
            ));
            Ok(Reached::At(moved, found))
        }
        Search::NotFound { open } => {
            let others = format!(
                "no other port answered as it ({count} knocked on in {took:.1} s; took the \
                 connection: {})",
                listed(&open)
            );
            ui::detail(&others);
            Ok(Reached::Nowhere {
                missed: format!("{addr}: {missed}; {others}"),
                searched: true,
            })
        }
        Search::TimedOut => {
            let detail = format!("service search reached its {} s limit; pending connections cancelled; continuing to network recovery", knocks.longest.as_secs_f32());
            ui::detail(&detail);
            Ok(Reached::Incomplete(format!("{addr}: {missed}; {detail}")))
        }
        // Nothing got through anywhere. When the port asked for dropped the
        // connection too, its own advice says so best.
        Search::Silent(raw) => Err(match silent {
            Some(f) => Fail {
                raw: format!("{}; {raw}", f.raw),
                ..f
            },
            None => Fail::new(VPN_WENT, raw),
        }),
        Search::Stopped(f) => Err(f),
    }
}

/// `reach_from`, dialing `addr` first.
#[cfg(test)]
async fn reach(
    addr: SocketAddr,
    ports: impl IntoIterator<Item = u16>,
    knocks: &Knocks,
    further: bool,
    bridge: Option<&Bridge>,
) -> Result<Reached> {
    let first = Device::isolated(addr).probe_with_vpn(bridge, false).await;
    reach_from(addr, first, ports, knocks, further).await
}

/// When the connections stop getting through partway.
const VPN_WENT: &str = "LocalDevVPN stopped carrying the connections while siboot looked for this \
     iPhone's pairing service. Connect LocalDevVPN again (it shows Connected) and run siboot again.";

/// `ports` without the one already tried and lockdownd's, in order.
fn others(tried: u16, ports: impl IntoIterator<Item = u16>) -> Vec<u16> {
    ports
        .into_iter()
        .filter(|&p| p != tried && p != LOCKDOWN_PORT)
        .collect()
}

fn listed(ports: &[u16]) -> String {
    if ports.is_empty() {
        return "none".into();
    }
    let mut sorted = ports.to_vec();
    sorted.sort_unstable();
    sorted.iter().map(u16::to_string).collect::<Vec<_>>().join(", ")
}

/// Why the pairing service didn't answer at an address.
#[derive(Debug)]
enum Miss {
    /// A refusal can come from the ordinary network with no VPN at all.
    Refused(String),
    /// Something that isn't the service took the connection.
    Elsewhere(String),
    /// The connection neither went through nor was refused in time.
    Silent(Fail),
    /// Nothing gets through to the iPhone.
    Unreachable(Fail),
}

// Open Minis registers `minis`. LocalDevVPN adds :// to this callback scheme.
const ENABLE_VPN_URL: &str = "localdevvpn://enable?scheme=minis";
const VPN_WAIT: Duration = Duration::from_secs(120);
const VPN_POLL: Duration = Duration::from_secs(2);

// As in SideInstaller, ask the kernel which local address the route actually
// selects. No UDP packet is sent. Cellular iOS can refuse new TCP connections
// even with LocalDevVPN on, so a known tunnel must still reach mobile recovery.
fn tunnel_source(addr: SocketAddr) -> bool {
    let Ok(socket) = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)) else { return false; };
    if socket.connect(addr).is_err() { return false; }
    let Ok(SocketAddr::V4(local)) = socket.local_addr() else { return false; };
    matches!(local.ip().octets(), [10, 7, 0, 0] | [10, 7, 1, 1] | [10, 7, 0, 10])
}

async fn loopback_ready(addr: SocketAddr) -> bool {
    if mobile::wireguard_active() || tunnel_source(addr) { return true; }
    let IpAddr::V4(ip) = addr.ip() else { return false; };
    // An unknown source (e.g. an emulated interface) needs a real round trip.
    let checked = tokio::task::spawn_blocking(move || {
        crate::wireguard::check(ip, Duration::from_millis(1200))
    }).await;
    matches!(checked, Ok(crate::wireguard::CHECK_LOOPS_BACK)) || mobile::wireguard_active()
}

impl Device {
    // The caller supplies a native bridge only for the default Minis endpoint.
    async fn probe_with_vpn(&mut self, bridge: Option<&Bridge>, allow_manual: bool)
        -> std::result::Result<Found, Miss>
    {
        let addr = self.asked;
        let first = probe(addr).await;
        let Err(missed) = first else { return first; };
        let Some(bridge) = bridge else { return manual_vpn(addr, missed, allow_manual).await; };
        if loopback_ready(addr).await {
            return match missed {
                Miss::Unreachable(_) | Miss::Silent(_) => probe(addr).await,
                _ => Err(missed),
            };
        }
        // A paired device may already answer on a cached or Bonjour port.
        let cached = self.hinted.clone();
        if let Some(Reached::At(at, found)) = self.find_hint().await {
            self.remember(at, &found);
            return Ok(found);
        }
        // A cached service may become reachable only after enabling the VPN.
        self.hinted = cached;
        if mobile::wireguard_active() || tunnel_source(addr) { return probe(addr).await; }
        let raw = match &missed {
            Miss::Refused(raw) | Miss::Elsewhere(raw) => raw,
            Miss::Unreachable(why) | Miss::Silent(why) => &why.raw,
        };
        ui::detail(&format!("no verified loopback at {addr}: {raw}"));
        recover_vpn(addr, bridge, raw, VPN_WAIT, VPN_POLL).await
    }
}

async fn manual_vpn(addr: SocketAddr, missed: Miss, allow_manual: bool) -> std::result::Result<Found, Miss> {
    let raw = match &missed {
        Miss::Unreachable(why) | Miss::Silent(why) => &why.raw,
        _ => return Err(missed),
    };
    if !allow_manual {
        return Err(missed);
    }
    ui::detail(&format!("nothing answers at {addr}: {raw}"));
    ui::status("connect LocalDevVPN when you're ready");
    if !ui::get_ready(SWITCH_TITLE, &SWITCH_STEPS, &[], "Continue") {
        return Err(Miss::Unreachable(Fail::by_user(
            "Stopped before LocalDevVPN was connected.",
        )));
    }
    ui::activity(&format!("reaching this iPhone at {addr}"));
    probe(addr).await
}

/// Only a missing local route reaches here. Opening an app isn't proof that
/// its VPN connected, so resume after Minis is back and the device answers.
async fn recover_vpn(
    addr: SocketAddr,
    bridge: &Bridge,
    first_error: &str,
    wait: Duration,
    poll: Duration,
) -> std::result::Result<Found, Miss> {
    ui::status("opening LocalDevVPN to connect this iPhone");
    let failure = match bridge.open_url(ENABLE_VPN_URL).await {
        Ok(true) => None,
        Ok(false) => Some("iOS did not open LocalDevVPN".to_string()),
        Err(error) => Some(error.to_string()),
    };
    if let Some(detail) = failure {
        ui::link("Open LocalDevVPN", ENABLE_VPN_URL);
        return Err(Miss::Unreachable(Fail::new(
            "Couldn't open LocalDevVPN. Unlock this iPhone, open LocalDevVPN and connect it, \
             then return to Open Minis and run siboot again. Check that LocalDevVPN is installed.",
            format!("{first_error}; {detail}"),
        )));
    }
    ui::status("waiting for LocalDevVPN and your return to Open Minis");
    let mut last_error = first_error.to_string();
    match timeout(wait, wait_for_vpn(addr, bridge, poll, &mut last_error)).await {
        Ok(outcome) => outcome,
        Err(_) => Err(Miss::Unreachable(Fail::new(
            "The connection still isn't ready. Unlock this iPhone, check that LocalDevVPN \
             shows Connected, then return to Open Minis and run siboot again.",
            format!("VPN recovery timed out after {} s; {last_error}", wait.as_secs()),
        ))),
    }
}

async fn wait_for_vpn(
    addr: SocketAddr,
    bridge: &Bridge,
    poll: Duration,
    last_error: &mut String,
) -> std::result::Result<Found, Miss> {
    loop {
        match bridge.is_foreground().await {
            Ok(true) => {
                let result = probe(addr).await;
                if let Err(Miss::Unreachable(why)) = &result {
                    last_error.clone_from(&why.raw);
                } else if result.is_ok() || loopback_ready(addr).await {
                    return result;
                } else {
                    *last_error = format!("no verified loopback after VPN handoff at {addr}");
                }
            }
            Err(error) => *last_error = error.to_string(),
            Ok(false) => {}
        }
        tokio::time::sleep(poll).await;
    }
}

/// Ask the iPhone's RPPairing listener for its handshake, as the first message
/// of a connection does. A reply proves the VPN route and the service at
/// once; a refusal, or something else taking the connection, proves only the
/// route.
async fn probe(addr: SocketAddr) -> std::result::Result<Found, Miss> {
    let stream = match timeout(Duration::from_secs(8), TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {
            return Err(Miss::Refused(format!("{e} ({:?})", e.kind())))
        }
        Ok(Err(e)) => return Err(Miss::Unreachable(unreachable(addr, &e))),
        Err(_) => {
            return Err(Miss::Silent(Fail::new(
                format!("Nothing answered at {addr}. Connect LocalDevVPN (it shows Connected)."),
                "connect timed out after 8 s",
            )))
        }
    };
    match timeout(Duration::from_secs(10), handshake(stream)).await {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(e)) => Err(Miss::Elsewhere(chain(&e))),
        Err(_) => Err(Miss::Elsewhere(
            "took the connection, but no handshake within 10 s".into(),
        )),
    }
}

/// The handshake the pairing service answers first.
pub(crate) async fn handshake(stream: TcpStream) -> std::result::Result<Found, IdeviceError> {
    let mut client = RemotePairingClient::new(RpPairingSocket::new(stream), "siboot");
    let reply = client.attempt_pair_verify().await?;
    Ok(Found::from_handshake(&reply))
}

/// How to knock: kept apart so tests can wait less.
struct Knocks {
    /// Connections open at once. Minis's shell shares the app's file
    /// descriptors, so not many.
    width: usize,
    /// Through LocalDevVPN a closed port refuses and an open one accepts at
    /// once; this also covers one lost SYN, which iOS sends again after 1 s.
    connect: Duration,
    /// The pairing service answers its handshake within milliseconds.
    answer: Duration,
    /// Give the emulated socket bridge time between launches, even when a
    /// closed port refuses immediately. A lower width alone cannot rate limit.
    launch_every: Duration,
    /// A whole sweep has one deadline, including silent handshakes and retries.
    longest: Duration,
}

const KNOCKS: Knocks = Knocks {
    width: 8,
    connect: Duration::from_secs(2),
    answer: Duration::from_secs(3),
    launch_every: Duration::from_millis(2),
    longest: Duration::from_secs(60),
};

/// This many connections in a row that neither refuse nor connect: the route
/// has gone, and knocking on would take minutes.
const SILENT_IN_A_ROW: usize = 64;
/// More ports than an iPhone has open in its dynamic range took the
/// connection, so something else answers for this address. The iPhone
/// checked had two there besides the pairing service and lockdownd.
const MOST_OPEN: usize = 48;
/// Times the shell ran out of descriptors or buffers before siboot gives up.
const MOST_BUSY: usize = 256;

enum Search {
    /// Where it is, what it said, and how many ports were knocked on.
    Found(SocketAddr, Found, usize),
    /// No port answered as the pairing service. `open` took the connection.
    NotFound { open: Vec<u16> },
    /// The connections stopped getting through: what the last ones did.
    Silent(String),
    /// The deadline cancels probes, but does not cancel connection recovery.
    TimedOut,
    /// Knocking had to stop, for the reason the advice says.
    Stopped(Fail),
}

/// Knock on each of `ports` at `ip`, `width` at a time, in order, until one
/// answers as the pairing service.
async fn search(ip: IpAddr, ports: Vec<u16>, knocks: &Knocks) -> Search {
    match timeout(knocks.longest, search_within(ip, ports, knocks)).await {
        Ok(result) => result,
        Err(_) => Search::TimedOut,
    }
}

async fn search_within(ip: IpAddr, ports: Vec<u16>, knocks: &Knocks) -> Search {
    let total = ports.len().max(1);
    let mut queue = VecDeque::from(ports);
    let mut running = JoinSet::new();
    let mut width = knocks.width.max(1);
    let (mut settled, mut shown) = (0usize, None);
    let mut open = Vec::new();
    let (mut silent, mut busy) = (0usize, 0usize);
    let mut next_launch = Instant::now();
    loop {
        while running.len() < width {
            let Some(port) = queue.pop_front() else { break };
            tokio::time::sleep_until(next_launch).await;
            running.spawn(knock(SocketAddr::new(ip, port), knocks.connect, knocks.answer));
            next_launch = Instant::now() + knocks.launch_every;
        }
        // Leaving early drops the set, which aborts the knocks still out.
        let Some(joined) = running.join_next().await else {
            return Search::NotFound { open };
        };
        let Ok((port, outcome)) = joined else {
            continue;
        };
        match outcome {
            Knock::Answered(found) => {
                return Search::Found(SocketAddr::new(ip, port), found, settled + 1)
            }
            Knock::Closed => silent = 0,
            Knock::Open => {
                silent = 0;
                open.push(port);
                if open.len() > MOST_OPEN {
                    return Search::Stopped(Fail::new(
                        format!(
                            "Too many ports at {ip} take the connection for them to be this \
                             iPhone's: something other than LocalDevVPN answers there, like \
                             another VPN or a proxy. Turn it off, connect LocalDevVPN and run \
                             siboot again."
                        ),
                        format!(
                            "{} ports took the connection, none answered RPPairing: {}",
                            open.len(),
                            listed(&open)
                        ),
                    ));
                }
            }
            Knock::Silent => {
                silent += 1;
                if silent >= SILENT_IN_A_ROW {
                    return Search::Silent(format!(
                        "{silent} connections in a row neither refused nor connected within {} \
                         s, the last to port {port}",
                        knocks.connect.as_secs_f32()
                    ));
                }
            }
            Knock::Busy(e) => {
                busy += 1;
                if busy > MOST_BUSY {
                    return Search::Stopped(Fail::new(
                        "Open Minis couldn't open enough connections to look for this iPhone's \
                         pairing service. Close Minis, open it again and run siboot again.",
                        format!("{e} ({:?}), {busy} times", e.kind()),
                    ));
                }
                // Fewer at once, and this port again later.
                width = (width / 2).max(4).min(knocks.width.max(1));
                queue.push_back(port);
                continue;
            }
            Knock::Failed(e) => return Search::Stopped(unreachable(SocketAddr::new(ip, port), &e)),
        }
        settled += 1;
        let percent = (settled * 100 / total) as u64;
        if shown != Some(percent) {
            shown = Some(percent);
            ui::percent("ports checked", percent);
        }
    }
}

enum Knock {
    /// The pairing service.
    Answered(Found),
    /// Nothing listens there.
    Closed,
    /// Something took the connection, but didn't answer as the service.
    Open,
    /// Neither refused nor connected in time.
    Silent,
    /// Out of descriptors, buffers or local ports for now.
    Busy(std::io::Error),
    /// The route itself refused.
    Failed(std::io::Error),
}

async fn knock(addr: SocketAddr, connect: Duration, answer: Duration) -> (u16, Knock) {
    let outcome = match timeout(connect, TcpStream::connect(addr)).await {
        Err(_) => Knock::Silent,
        Ok(Err(e)) => match e.kind() {
            ErrorKind::TimedOut => Knock::Silent,
            ErrorKind::PermissionDenied
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkDown => Knock::Failed(e),
            _ if is_busy(&e) => Knock::Busy(e),
            // Refused, reset, or anything else about this one port.
            _ => Knock::Closed,
        },
        Ok(Ok(stream)) => match timeout(answer, handshake(stream)).await {
            Ok(Ok(found)) => Knock::Answered(found),
            _ => Knock::Open,
        },
    };
    (addr.port(), outcome)
}

/// Worth trying again with fewer connections open.
fn is_busy(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::EADDRNOTAVAIL | libc::EAGAIN)
    )
}

fn unreachable(addr: SocketAddr, e: &std::io::Error) -> Fail {
    let advice = match e.raw_os_error() {
        // EPERM: iOS refused the route itself, which is what happens with no VPN
        // carrying it (or with the iPhone's own Wi-Fi address as the target).
        Some(1) => format!(
            "iOS won't let Minis reach {addr}. Connect LocalDevVPN (it shows Connected) and use \
             its address, 10.7.0.1."
        ),
        _ => format!("Couldn't reach {addr}. Connect LocalDevVPN (it shows Connected)."),
    };
    Fail::new(advice, format!("{e} ({:?})", e.kind()))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::fake_iphone;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn an_open_minis_before_1_16_is_told_to_update() {
        let home = std::env::temp_dir().join(format!("siboot-test-minis-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let empty = home.join("no-commands");
        std::fs::create_dir_all(&empty).unwrap();

        let old = check_minis(&Bridge::in_dir(&empty)).await.err().unwrap();
        assert_eq!(old.advice, OLD_MINIS);
        assert!(old.known && !old.by_user && old.raw.is_empty());

        let stub = fake_iphone::minis_stub(&home);
        assert!(check_minis(&Bridge::in_dir(&stub)).await.is_ok());
        // 1.16 without the type declared is still 1.16: step 2 says so.
        std::fs::write(home.join("minis-undeclared"), b"").unwrap();
        assert!(check_minis(&Bridge::in_dir(&stub)).await.is_ok());
    }

    #[test]
    fn only_an_interactive_saved_install_can_retry_unavailable_service_in_step_two() {
        let unavailable = || Err(Fail { keep_pairing: true, ..Fail::new(SERVICE_UNAVAILABLE, "missing") });
        assert!(continue_after_discovery(unavailable(), Command::All, true, true).is_ok());
        for command in [Command::Check, Command::Connect, Command::DeveloperMode] {
            assert!(continue_after_discovery(unavailable(), command, true, true).is_err());
        }
        assert!(continue_after_discovery(unavailable(), Command::All, false, true).is_err());
        assert!(continue_after_discovery(unavailable(), Command::All, true, false).is_err());
        let cancel = Fail { keep_pairing: true, ..Fail::by_user(SERVICE_UNAVAILABLE) };
        assert!(continue_after_discovery(Err(cancel), Command::All, true, true).unwrap_err().by_user);
        let unlock = Fail::recent_unlock();
        assert!(continue_after_discovery(Err(unlock), Command::All, true, true).unwrap_err().needs_recent_unlock);
    }

    #[tokio::test]
    async fn saved_pairing_can_follow_a_moved_service_and_cache_only_a_handshake() {
        let (socket, port) = listener().await;
        let addr = local(port);
        let moved = pairing_service().await;
        let home = std::env::temp_dir().join(format!("siboot-hint-{}", std::process::id()));
        let mut device = Device::with(addr, vec![], &QUICK);
        device.cache = Some(home.clone());
        device.hinted.push(moved);
        assert_eq!(device.wait_for_saved().await, Some(local(moved)));
        assert_eq!(std::fs::read_to_string(&home).unwrap(), local(moved).to_string());
        std::fs::remove_file(home).unwrap();
        drop(socket);
    }

    #[tokio::test]
    async fn reconnect_does_not_reuse_the_listener_from_before_pairing() {
        let old = local(1);
        let at = local(pairing_service().await);
        let mut device = Device::with(at, vec![], &QUICK);
        device.at = Some(old);
        assert_eq!(device.reconnect_saved().await.unwrap(), Some(at));
        assert_eq!(device.answered(), Some(at));
    }

    const QUICK: Knocks = Knocks {
        width: 32,
        connect: Duration::from_secs(2),
        answer: Duration::from_millis(300),
        launch_every: Duration::ZERO,
        longest: Duration::from_secs(5),
    };

    pub(crate) fn incomplete_device(addr: SocketAddr, port: u16) -> Device {
        const LIMITED: Knocks = Knocks {
            launch_every: Duration::from_secs(1),
            longest: Duration::from_millis(1),
            ..QUICK
        };
        Device::with(addr, vec![port; 2], &LIMITED)
    }

    pub(crate) fn paced_device(addr: SocketAddr, closed: u16, moved: u16) -> Device {
        const PACED: Knocks = Knocks {
            width: 1,
            launch_every: Duration::from_millis(1700),
            longest: Duration::from_secs(10),
            ..QUICK
        };
        Device::with(addr, vec![closed, closed, moved], &PACED)
    }

    async fn listener() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// The iPhone's pairing service: each connection's handshake answered as
    /// the iPhone answers it.
    async fn pairing_service() -> u16 {
        let (listener, port) = listener().await;
        serve_pairing(listener);
        port
    }

    pub(crate) fn serve_pairing(listener: TcpListener) {
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = [0u8; 11];
                    if s.read_exact(&mut head).await.is_err() || &head[..9] != b"RPPairing" {
                        return;
                    }
                    let mut body = vec![0; u16::from_be_bytes([head[9], head[10]]) as usize];
                    if s.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let reply = serde_json::json!({
                        "message": {"plain": {"_0": {"response": {"_1": {"handshake": {"_0": {
                            "deviceOptions": {"allowsPairSetup": true},
                            "peerDeviceInfo": {"name": "Test iPhone"},
                            "wireProtocolVersion": 26
                        }}}}}}},
                        "originatedBy": "device",
                        "sequenceNumber": 0
                    })
                    .to_string();
                    let mut frame = b"RPPairing".to_vec();
                    frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                    frame.extend_from_slice(reply.as_bytes());
                    let _ = s.write_all(&frame).await;
                    let _ = s.read(&mut [0u8; 64]).await;
                });
            }
        });
    }

    /// Takes the connection and resets it, as 49152 did on the iPhones that
    /// had never been paired.
    async fn resetting_service() -> u16 {
        let (listener, port) = listener().await;
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                // Deprecated for blocking on drop, which a zero linger doesn't:
                // it resets at once.
                #[allow(deprecated)]
                let _ = s.set_linger(Some(Duration::ZERO));
                drop(s);
            }
        });
        port
    }

    /// Takes the connection and says nothing, as the iPhone's other
    /// listeners do.
    async fn silent_service() -> u16 {
        let (listener, port) = listener().await;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        port
    }

    /// Answers, but not as the pairing service.
    async fn other_service() -> u16 {
        let (listener, port) = listener().await;
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        port
    }

    /// A port nothing listens on any more.
    async fn closed_port() -> u16 {
        listener().await.1
    }

    fn local(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn vpn_stub() -> (std::path::PathBuf, Bridge) {
        let home = std::env::temp_dir().join(format!("siboot-vpn-{}", uuid::Uuid::new_v4()));
        let bridge = Bridge::in_dir(fake_iphone::minis_stub(&home));
        (home, bridge)
    }

    async fn wait_for_background_check(home: &std::path::Path) {
        for _ in 0..500 {
            let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap_or_default();
            if calls.contains("minis-bonjour list --compact") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("recovery never checked Minis's foreground state");
    }

    #[tokio::test]
    async fn opening_vpn_requires_the_native_opened_result() {
        let (home, bridge) = vpn_stub();
        std::fs::write(home.join("minis-open-denied"), b"").unwrap();
        let result = recover_vpn(local(1), &bridge, "no route", VPN_WAIT, VPN_POLL).await;
        let Err(Miss::Unreachable(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.advice.contains("Couldn't open LocalDevVPN"));
        assert!(why.raw.contains("iOS did not open LocalDevVPN"));
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        assert_eq!(calls, format!("apple-open {ENABLE_VPN_URL} --compact\n"));
    }

    // Linux picks 127.0.0.1 as the source when dialing this alias. A TCP
    // refusal is real, but an independent loopback check cannot see the
    // expected peer, just as on an ordinary network without LocalDevVPN.
    #[cfg(target_os = "linux")]
    async fn no_vpn_endpoint() -> SocketAddr {
        let socket = TcpListener::bind("127.0.0.2:0").await.unwrap();
        socket.local_addr().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn refused_without_loopback_opens_vpn_once_and_reuses_the_paired_device() {
        let (home, bridge) = vpn_stub();
        let addr = no_vpn_endpoint().await;
        let worker = tokio::spawn(async move {
            let mut device = Device::isolated(addr);
            device.prepare_pairing(Command::All, true, Some(&bridge)).await.unwrap();
            device.answered()
        });
        wait_for_background_check(&home).await;
        serve_pairing(TcpListener::bind(addr).await.unwrap());
        assert_eq!(timeout(Duration::from_secs(8), worker).await.unwrap().unwrap(), Some(addr));
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        assert_eq!(calls.matches(ENABLE_VPN_URL).count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_and_another_refusal_do_not_prove_the_vpn_is_on() {
        let (home, bridge) = vpn_stub();
        let addr = no_vpn_endpoint().await;
        let result = recover_vpn(addr, &bridge, "refused", Duration::from_secs(3), VPN_POLL).await;
        let Err(Miss::Unreachable(why)) = result else { panic!("{result:?}"); };
        assert!(why.raw.contains("no verified loopback after VPN handoff"), "{}", why.raw);
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        assert_eq!(calls.matches(ENABLE_VPN_URL).count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn verified_moved_service_precedes_vpn_handoff() {
        let (home, bridge) = vpn_stub();
        let mut device = Device::isolated(no_vpn_endpoint().await);
        let listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
        let moved = listener.local_addr().unwrap();
        serve_pairing(listener);
        device.hinted.push(moved.port());
        device.prepare_pairing(Command::All, true, Some(&bridge)).await.unwrap();
        assert_eq!(device.answered(), Some(moved));
        assert!(!home.join("minis-calls.log").exists());
    }

    #[tokio::test]
    async fn missing_or_unreadable_open_bridge_has_manual_recovery() {
        let (home, bridge) = vpn_stub();
        std::fs::write(home.join("minis-open-malformed"), b"").unwrap();
        let result = recover_vpn(local(1), &bridge, "no route", VPN_WAIT, VPN_POLL).await;
        let Err(Miss::Unreachable(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.raw.contains("omitted opened"));
        std::fs::remove_file(home.join("stub-bin/apple-open")).unwrap();
        let result = recover_vpn(local(1), &bridge, "no route", VPN_WAIT, VPN_POLL).await;
        let Err(Miss::Unreachable(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.advice.contains("Unlock this iPhone"));
        assert!(why.advice.contains("run siboot again"));
    }

    #[tokio::test]
    async fn vpn_recovery_waits_for_minis_and_a_real_pairing_answer() {
        let (home, bridge) = vpn_stub();
        let background = home.join("minis-background");
        std::fs::write(&background, b"").unwrap();
        let addr = local(pairing_service().await);
        let work = tokio::spawn(async move {
            recover_vpn(
                addr,
                &bridge,
                "no route",
                Duration::from_secs(5),
                Duration::from_millis(10),
            )
            .await
        });
        wait_for_background_check(&home).await;
        assert!(
            !work.is_finished(),
            "a live tunnel alone cannot resume while Minis is behind VPN"
        );
        std::fs::remove_file(background).unwrap();
        let found = work.await.unwrap().unwrap();
        assert_eq!(found.name.as_deref(), Some("Test iPhone"));
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        let opened = calls.lines().filter(|line| line.starts_with("apple-open ")).count();
        assert_eq!(opened, 1);
    }

    #[tokio::test]
    async fn recovered_route_still_requires_the_pairing_service() {
        let (_home, bridge) = vpn_stub();
        let result = recover_vpn(
            local(closed_port().await), &bridge, "no route", VPN_WAIT, VPN_POLL,
        )
        .await;
        assert!(matches!(result, Err(Miss::Refused(_))), "{result:?}");
    }

    #[tokio::test]
    async fn a_successful_open_can_still_time_out() {
        let (home, bridge) = vpn_stub();
        std::fs::write(home.join("minis-background"), b"").unwrap();
        let result = recover_vpn(
            local(1),
            &bridge,
            "no route",
            Duration::from_millis(60),
            Duration::from_millis(10),
        )
        .await;
        let Err(Miss::Unreachable(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.advice.contains("still isn't ready"));
        assert!(why.raw.contains("timed out"));
    }

    #[tokio::test]
    async fn an_unknown_foreground_state_cannot_resume_the_install() {
        let (home, bridge) = vpn_stub();
        std::fs::write(
            home.join("stub-bin/minis-bonjour"),
            b"#!/bin/sh\necho '{\"ok\":true,\"data\":{}}'\n",
        )
        .unwrap();
        let result = recover_vpn(
            local(pairing_service().await),
            &bridge,
            "no route",
            Duration::from_millis(100),
            Duration::from_millis(10),
        )
        .await;
        let Err(Miss::Unreachable(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.raw.contains("omitted app_in_background"));
    }

    #[tokio::test]
    async fn cancelling_vpn_recovery_stops_its_bridge_calls() {
        let (home, bridge) = vpn_stub();
        std::fs::write(home.join("minis-background"), b"").unwrap();
        let work = tokio::spawn(async move {
            recover_vpn(
                local(1), &bridge, "no route", VPN_WAIT, Duration::from_secs(60),
            )
            .await
        });
        wait_for_background_check(&home).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        work.abort();
        assert!(work.await.unwrap_err().is_cancelled());
        let log = home.join("minis-calls.log");
        let calls = std::fs::read_to_string(&log).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(std::fs::read_to_string(log).unwrap(), calls);
    }

    #[tokio::test]
    async fn a_working_route_does_not_open_the_vpn_app() {
        let (home, bridge) = vpn_stub();
        let service = pairing_service().await;
        let (at, _) = found_at(reach(local(service), [], &QUICK, false, Some(&bridge)).await);
        assert_eq!(at, local(service));
        let failed = reach(local(closed_port().await), [], &QUICK, true, Some(&bridge)).await;
        assert!(matches!(failed, Ok(Reached::Nowhere { searched: true, .. })));
        assert!(!home.join("minis-calls.log").exists());
    }

    #[tokio::test]
    async fn a_complete_search_can_start_automatic_connection_recovery() {
        let first = local(closed_port().await);
        let result = reach(first, [closed_port().await], &QUICK, true, None).await;
        assert!(matches!(result, Ok(Reached::Nowhere { searched: true, .. })));
    }

    fn found_at(reached: Result<Reached>) -> (SocketAddr, Found) {
        match reached {
            Ok(Reached::At(at, found)) => (at, found),
            Ok(Reached::Nowhere { missed, .. }) => panic!("found nowhere: {missed}"),
            Ok(Reached::Incomplete(missed)) => panic!("search did not finish: {missed}"),
            Err(f) => panic!("stopped: {} ({})", f.advice, f.raw),
        }
    }

    fn nowhere(reached: Result<Reached>) -> String {
        match reached {
            Ok(Reached::Nowhere { missed, .. }) => missed,
            Ok(Reached::At(at, _)) => panic!("found at {at}"),
            Ok(Reached::Incomplete(missed)) => panic!("search did not finish: {missed}"),
            Err(f) => panic!("stopped: {} ({})", f.advice, f.raw),
        }
    }

    #[tokio::test]
    async fn a_refused_port_sends_siboot_looking_for_the_service() {
        let first = closed_port().await;
        // A bound but unlistened socket silently drops SYNs on Darwin. Close a
        // real listener so this fixture exercises a refusal on both platforms.
        let closed = closed_port().await;
        let (silent, other, service) =
            (silent_service().await, other_service().await, pairing_service().await);
        let mut ports = vec![closed; QUICK.width + 2];
        ports.extend([silent, other, closed, service]);

        let (at, found) = found_at(reach(local(first), ports, &QUICK, true, None).await);
        assert_eq!(at, local(service));
        assert_eq!(found.wire_version, 26);
        assert_eq!(found.name.as_deref(), Some("Test iPhone"));
    }

    #[tokio::test]
    async fn so_does_something_else_on_that_port() {
        let (other, service) = (other_service().await, pairing_service().await);
        let reached = reach(local(other), [other, service], &QUICK, true, None).await;
        assert_eq!(found_at(reached).0, local(service));
    }

    #[tokio::test]
    async fn the_service_where_it_should_be_is_taken_without_looking() {
        let service = pairing_service().await;
        // Nothing to look through: the first answer is the one used.
        let reached = reach(local(service), std::iter::empty(), &QUICK, false, None).await;
        let (at, found) = found_at(reached);
        assert_eq!((at, found.wire_version), (local(service), 26));
    }

    #[tokio::test]
    async fn unasked_siboot_looks_no_further_than_the_port_given() {
        // Reset, as by the iPhones that had never been paired.
        let (first, service) = (resetting_service().await, pairing_service().await);
        let missed = nowhere(reach(local(first), [service], &QUICK, false, None).await);
        assert!(missed.starts_with(&format!("127.0.0.1:{first}: ")), "{missed}");
        assert!(!missed.contains("knocked on"), "{missed}");
    }

    /// A refusal is looked past even unasked. Missing services do not identify
    /// the network; unrelated listeners must not hide the actual failure.
    #[tokio::test]
    async fn unrelated_listeners_do_not_hide_the_missing_pairing_service() {
        let (first, closed) = (closed_port().await, closed_port().await);
        let mut device = Device::with(local(first), vec![closed, closed], &QUICK);
        assert_eq!(device.look(false).await.unwrap(), None);
        let f = device.missing_service().expect("no pairing service");
        assert!(f.advice.contains("LocalDevVPN") && !f.advice.contains("cellular"), "{}", f.advice);
        assert!(f.raw.contains("2 knocked on"), "{}", f.raw);

        // The user's cellular log had an unrelated listener on 55154.
        let other = other_service().await;
        let mut device = Device::with(local(first), vec![closed, other], &QUICK);
        assert_eq!(device.look(false).await.unwrap(), None);
        assert!(device.missing_service().is_some());

        // Found after a refusal at the port asked for, unasked too.
        let service = pairing_service().await;
        let mut device = Device::with(local(first), vec![closed, service], &QUICK);
        assert_eq!(device.look(false).await.unwrap(), Some(local(service)));
        assert!(device.missing_service().is_none());
    }

    #[tokio::test]
    async fn missing_service_can_recover_after_the_network_changes() {
        let addr = local(closed_port().await);
        let other = other_service().await;
        let mut device = Device::with(addr, vec![other], &QUICK);
        let timed_out = Err(Miss::Silent(Fail::new("default port timed out", "8 s timeout")));
        assert_eq!(device.look_after(timed_out, true).await.unwrap(), None);
        assert!(device.missing_service().is_some());
        // The log then refused the default port after pairing, with the same
        // unrelated listener still accepting TCP connections.
        assert_eq!(device.look(true).await.unwrap(), None);
        let answered = device
            .recover_mobile_with(async {
                serve_pairing(TcpListener::bind(addr).await.unwrap());
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(answered, Some(addr));
        assert!(device.missing_service().is_none());
    }

    #[tokio::test]
    async fn vpn_return_rediscovers_a_moved_service_without_waiting_for_internet_loss() {
        let (home, bridge) = vpn_stub();
        let addr = local(closed_port().await);
        let moved_addr = local(closed_port().await);
        let pairing = home.join("existing-pairing");
        std::fs::write(&pairing, "keep this saved pairing").unwrap();
        // Native open succeeds and Minis is back. The independent loopback
        // check works even though the pairing service has not started yet.
        let first = recover_vpn(addr, &bridge, "VPN was off", VPN_WAIT, VPN_POLL).await;
        assert!(matches!(first, Err(Miss::Refused(_))));
        let mut device = Device::with(addr, vec![moved_addr.port(), other_service().await], &QUICK);
        assert_eq!(device.look_after(first, true).await.unwrap(), None);
        let opens = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            serve_pairing(TcpListener::bind(moved_addr).await.unwrap());
        });
        // Production retry: the original port stays closed and no internet
        // outage or user input is supplied. The old 10-minute gate times out
        // this regression; the new path must use the moved port.
        let result = timeout(Duration::from_secs(12), device.recover_mobile_with(async {
            mobile::retry_connection(addr).await;
            Ok(())
        })).await.expect("VPN return cannot wait for internet loss").unwrap();
        assert_eq!(result, Some(moved_addr));
        assert_eq!(device.answered(), Some(moved_addr));
        assert_eq!(std::fs::read_to_string(pairing).unwrap(), "keep this saved pairing");
        let calls = std::fs::read_to_string(home.join("minis-calls.log")).unwrap();
        assert_eq!(calls.lines().filter(|l| l.starts_with("apple-open ")).count(), 1);
        opens.await.unwrap();
    }

    #[tokio::test]
    async fn verified_cached_port_skips_the_full_sweep_and_rejects_a_stale_hint() {
        let asked = local(closed_port().await);
        let service = pairing_service().await;
        let mut device = Device::with(asked, vec![other_service().await; MOST_OPEN + 1], &QUICK);
        device.hinted = vec![other_service().await, service];
        assert_eq!(device.look(true).await.unwrap(), Some(local(service)));
        // If any full sweep ran, too many unrelated listeners would stop it.
        assert_eq!(device.answered(), Some(local(service)));
    }

    #[tokio::test]
    async fn a_fast_refusal_cannot_turn_the_search_into_an_unpaced_socket_loop() {
        let port = closed_port().await;
        let knocks = Knocks { launch_every: Duration::from_millis(10), ..QUICK };
        let started = Instant::now();
        let result = search(local(port).ip(), vec![port; 20], &knocks).await;
        assert!(matches!(result, Search::NotFound { .. }));
        assert!(started.elapsed() >= Duration::from_millis(190));
    }

    #[tokio::test]
    async fn a_search_deadline_cancels_every_open_handshake() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let (listener, port) = listener().await;
        let accepted = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let (a, c) = (Arc::clone(&accepted), Arc::clone(&closed));
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                a.fetch_add(1, Ordering::Relaxed);
                let c = Arc::clone(&c);
                tokio::spawn(async move {
                    let mut bytes = [0; 2048];
                    while stream.read(&mut bytes).await.unwrap_or(0) != 0 {}
                    c.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        let knocks = Knocks { width: 4, answer: Duration::from_secs(10), longest: Duration::from_millis(100), ..QUICK };
        assert!(matches!(search(local(port).ip(), vec![port; 100], &knocks).await, Search::TimedOut));
        timeout(Duration::from_secs(1), async {
            while closed.load(Ordering::Relaxed) < 4 { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.expect("cancelled scans must close their sockets");
        assert_eq!(accepted.load(Ordering::Relaxed), 4);
        assert_eq!(closed.load(Ordering::Relaxed), 4);
        server.abort();
    }

    const DEADLINE: Knocks = Knocks {
        width: 4, answer: Duration::from_secs(2), longest: Duration::from_millis(150), ..QUICK
    };

    #[tokio::test]
    async fn brief_initial_check_calls_the_helper_without_another_retry() {
        let addr = local(closed_port().await);
        let mut device = Device::with(addr, vec![silent_service().await], &DEADLINE);
        let started = Instant::now();
        assert_eq!(device.look_before_recovery(probe(addr).await, true).await.unwrap(), None);
        assert!(device.briefly_checked && device.missing_service().is_some());
        let called = std::cell::Cell::new(0);
        let result = device.recover_mobile_data_with(true, true,
            async { panic!("the initial check must not be followed by another retry or sweep") },
            async {
                called.set(called.get() + 1);
                serve_pairing(TcpListener::bind(addr).await.unwrap());
                Ok(true)
            }).await.unwrap();
        assert_eq!(called.get(), 1);
        assert_eq!(result, Some(addr));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn brief_initial_check_accepts_a_verified_hint_without_changing_networks() {
        let addr = local(closed_port().await);
        let service = pairing_service().await;
        let mut device = Device::with(addr, vec![silent_service().await], &DEADLINE);
        device.hinted = vec![service];
        assert_eq!(device.look_before_recovery(probe(addr).await, true).await.unwrap(), Some(local(service)));
        let result = device.recover_mobile_data_with(true, true,
            async { panic!("a verified hint needs no retry") },
            async { panic!("a verified hint must not change network settings") }).await.unwrap();
        assert_eq!(result, Some(local(service)));
    }

    #[tokio::test]
    async fn first_search_deadline_still_calls_the_helper_and_verifies_pairing() {
        let addr = local(closed_port().await);
        let mut device = Device::with(addr, vec![silent_service().await], &DEADLINE);
        assert_eq!(device.look(true).await.unwrap(), None);
        assert!(!device.searched && device.search_incomplete);
        assert!(device.missing_service().unwrap().advice.contains("time limit"));
        let called = std::cell::Cell::new(0);
        let result = device.recover_mobile_data_with(true, true, async { Ok(()) }, async {
            called.set(called.get() + 1);
            serve_pairing(TcpListener::bind(addr).await.unwrap());
            Ok(true)
        }).await.unwrap();
        assert_eq!(called.get(), 1);
        assert_eq!(result, Some(addr));
        assert!(device.missing_service().is_none());
    }

    #[tokio::test]
    async fn second_search_deadline_cannot_skip_the_network_helper() {
        let addr = local(closed_port().await);
        let stalls = local(closed_port().await);
        let other = other_service().await;
        let mut device = Device::with(addr, vec![stalls.port(), other], &DEADLINE);
        // The reported first sweep completed with only an unrelated TCP listener.
        assert_eq!(device.look(true).await.unwrap(), None);
        assert!(device.searched && !device.search_incomplete);
        assert!(device.missed().contains(&other.to_string()));
        let listener = TcpListener::bind(stalls).await.unwrap();
        let stalled = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await { held.push(stream); }
        });
        let called = std::cell::Cell::new(0);
        let started = Instant::now();
        let result = device.recover_mobile_data_with(true, true, async { Ok(()) }, async {
            called.set(called.get() + 1);
            serve_pairing(TcpListener::bind(addr).await.unwrap());
            Ok(true)
        }).await.unwrap();
        assert_eq!(called.get(), 1);
        assert_eq!(result, Some(addr));
        assert!(started.elapsed() < Duration::from_secs(1));
        stalled.abort();
        let _ = stalled.await;
    }

    #[tokio::test]
    async fn cancelling_the_helper_after_a_search_deadline_stays_cancelled() {
        let addr = local(closed_port().await);
        let mut device = Device::with(addr, vec![silent_service().await], &DEADLINE);
        assert_eq!(device.look(true).await.unwrap(), None);
        let error = device.recover_mobile_data_with(true, true, async { Ok(()) }, async {
            Err(Fail::by_user("helper check cancelled"))
        }).await.unwrap_err();
        assert!(error.by_user);
        assert_eq!(error.advice, "helper check cancelled");
        assert!(device.answered().is_none());
    }

    #[tokio::test]
    async fn recovery_keeps_pairing_available_when_no_service_has_started() {
        let addr = local(closed_port().await);
        let other = other_service().await;
        let mut device = Device::with(addr, vec![other], &QUICK);
        assert_eq!(device.look(true).await.unwrap(), None);
        assert_eq!(device.recover_mobile_with(async { Ok(()) }).await.unwrap(), None);
        assert!(device.missing_service().unwrap().raw.contains(&other.to_string()));
        assert!(device.answered().is_none());
    }

    #[tokio::test]
    async fn guided_recovery_finds_a_new_port_after_automatic_retries_failed() {
        let asked = local(closed_port().await);
        let at = local(closed_port().await);
        let unrelated = other_service().await;
        let mut device = Device::with(asked, vec![at.port(), unrelated], &QUICK);
        device.hinted = vec![unrelated];
        assert_eq!(device.look(true).await.unwrap(), None);
        assert_eq!(device.recover_mobile_with(async { Ok(()) }).await.unwrap(), None);
        let opens = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            serve_pairing(TcpListener::bind(at).await.unwrap());
        });
        let waits = mobile::Waits {
            guided: Duration::from_millis(120), online_every: Duration::from_millis(20),
            ..mobile::WAITS
        };
        // Internet stays online, as when switching to Wi-Fi. No internet-loss
        // gate may prevent the final scan from finding the moved service.
        let result = device.recover_guided_with(&waits, || async { true }).await.unwrap();
        assert_eq!(result, Some(at));
        opens.await.unwrap();
    }

    #[tokio::test]
    async fn guided_offline_with_only_an_unrelated_listener_is_not_a_pairing() {
        let asked = local(closed_port().await);
        let unrelated = other_service().await;
        let mut device = Device::with(asked, vec![unrelated], &QUICK);
        device.hinted = vec![unrelated];
        assert_eq!(device.look(true).await.unwrap(), None);
        let waits = mobile::Waits {
            guided: Duration::from_millis(150), rediscover: Duration::from_millis(40),
            online_every: Duration::from_millis(20), ..mobile::WAITS
        };
        assert_eq!(device.recover_guided_with(&waits, || async { false }).await.unwrap(), None);
        assert!(device.missing_service().is_some());
        assert!(device.missed().contains(&unrelated.to_string()));
    }

    #[tokio::test]
    async fn cancelled_mobile_recovery_keeps_the_original_failure() {
        let addr = local(closed_port().await);
        let mut device = Device::with(addr, vec![other_service().await], &QUICK);
        assert_eq!(device.look(true).await.unwrap(), None);
        let failure = device.missing_service().unwrap();
        let error = device
            .recover_mobile_with(async { Err(Fail { by_user: true, ..failure }) })
            .await
            .unwrap_err();
        assert!(error.by_user);
        assert_eq!(error.raw, device.missed());
    }

    #[tokio::test]
    async fn a_working_pairing_service_skips_mobile_recovery() {
        let addr = local(pairing_service().await);
        let mut device = Device::with(addr, vec![], &QUICK);
        assert_eq!(device.look(false).await.unwrap(), Some(addr));
        let answered = device
            .recover_mobile_data_with(true, true,
                async { panic!("Wi-Fi must stay on its working path") },
                async { panic!("a working service must not change network settings") })
            .await
            .unwrap();
        assert_eq!(answered, Some(addr));
    }

    #[tokio::test]
    async fn an_incomplete_search_leaves_first_pairing_available() {
        let addr = local(resetting_service().await);
        let mut device = Device::with(addr, vec![other_service().await], &QUICK);
        assert_eq!(device.look(false).await.unwrap(), None);
        assert!(device.missing_service().is_none());
        let answered = device
            .recover_mobile_with(async { panic!("Pair first when the search was deferred") })
            .await
            .unwrap();
        assert_eq!(answered, None);
    }

    #[tokio::test]
    async fn nowhere_is_said_with_what_took_the_connection() {
        let first = closed_port().await;
        let (silent, other, closed) =
            (silent_service().await, other_service().await, closed_port().await);
        let missed = nowhere(reach(local(first), [closed, other, silent], &QUICK, true, None).await);
        assert!(
            missed.starts_with(&format!("127.0.0.1:{first}: Connection refused")),
            "{missed}"
        );
        let (low, high) = (other.min(silent), other.max(silent));
        assert!(missed.contains("3 knocked on"), "{missed}");
        assert!(missed.ends_with(&format!("took the connection: {low}, {high})")), "{missed}");
    }

    #[tokio::test]
    async fn ports_that_all_take_the_connection_are_not_this_iphones() {
        let (first, other) = (closed_port().await, other_service().await);
        let f = match reach(local(first), vec![other; MOST_OPEN + 5], &QUICK, true, None).await {
            Err(f) => f,
            Ok(_) => panic!("not stopped"),
        };
        assert!(f.advice.contains("another VPN or a proxy"), "{}", f.advice);
        assert!(f.raw.starts_with(&format!("{} ports took the connection", MOST_OPEN + 1)));
    }

    /// The reports from iPhones that had never been paired: 49152 resets, no
    /// port answers, and siboot goes on to pair. Once paired, the iPhone runs
    /// its pairing service on whichever port iOS hands it.
    #[tokio::test]
    async fn an_iphone_that_resets_is_paired_first_and_found_after() {
        let first = resetting_service().await;
        let (reserved, later) = listener().await;
        drop(reserved);
        let (closed, silent) = (closed_port().await, silent_service().await);
        let ports = vec![closed, silent, later];
        let mut device = Device::with(local(first), ports, &QUICK);

        // Step 1, siboot never having paired it: 49152 only.
        assert_eq!(device.look(false).await.unwrap(), None);
        assert_eq!(device.answered(), None);
        let missed = device.missed().to_string();
        assert!(missed.starts_with(&format!("127.0.0.1:{first}: ")), "{missed}");
        assert!(!missed.contains("knocked on"), "{missed}");

        // Still nowhere when every port is looked at before pairing.
        assert_eq!(device.look(true).await.unwrap(), None);
        assert!(device.missed().contains("3 knocked on"), "{}", device.missed());

        // Paired: the service starts on a port of its own.
        serve_pairing(TcpListener::bind(local(later)).await.unwrap());
        assert_eq!(device.look(true).await.unwrap(), Some(local(later)));
        assert_eq!(device.answered(), Some(local(later)));
        // Found once, not looked for again.
        assert_eq!(device.look(false).await.unwrap(), Some(local(later)));
    }

    #[tokio::test]
    async fn a_silent_default_port_does_not_hide_a_live_pairing_service() {
        let first = local(closed_port().await);
        let service = pairing_service().await;
        let initial = Err(Miss::Silent(Fail::new("default port is silent", "timed out")));
        let reached = reach_from(first, initial, [service], &QUICK, false).await;
        assert_eq!(found_at(reached).0, local(service));
    }

    #[test]
    fn lockdownd_and_the_port_tried_are_not_knocked_on_again() {
        let ports = others(49152, DYNAMIC_PORTS);
        assert_eq!(ports.len(), 65535 - 49152 + 1 - 2);
        assert_eq!((ports[0], *ports.last().unwrap()), (49153, 65535));
        assert!(!ports.contains(&LOCKDOWN_PORT) && !ports.contains(&49152));
        // Another port given with --port: 49152 is looked at first.
        assert_eq!(others(50000, DYNAMIC_PORTS)[0], 49152);
        assert_eq!(listed(&[54666, 49999]), "49999, 54666");
        assert_eq!(listed(&[]), "none");
    }
}