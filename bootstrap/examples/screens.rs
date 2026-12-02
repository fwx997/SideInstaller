//! siboot's live screen through a made-up run, for working on the UI without
//! an iPhone. Nothing here talks to a device or to Apple:
//!
//! ```sh
//! cargo run --example screens                  # an install, pairing in Minis
//! cargo run --example screens -- stop          # one that stops at Connect
//! cargo run --example screens -- old-minis     # in an Open Minis before 1.16
//! cargo run --example screens -- teams         # an Apple Account on two teams
//! cargo run --example screens -- saved         # two saved Apple Accounts
//! cargo run --example screens -- saved run-out # whose saved sign-in has run out
//! cargo run --example screens -- moved         # the pairing service on 55021
//! cargo run --example screens -- nowhere       # and on no port at all
//! cargo run --example screens -- mobile        # on mobile data: Mobile Data Mode (beta)
//! cargo run --example screens -- vpn           # another VPN on, then LocalDevVPN
//! cargo run --example screens -- blocked       # GitHub blocked, SideInstaller kept
//! cargo run --example screens -- developer-mode
//! cargo run --example screens -- --plain       # the same, as plain lines
//! cargo run --example screens -- --web         # the same, as the page
//! ```
//!
//! A run that stops at Connect then asks whether to copy the log, as siboot
//! does; on a Mac, yes puts it on the clipboard with `pbcopy`.
//!
//! With `--web` the run is served as siboot serves it, on the loopback, and
//! its address printed; it starts once a browser has the page open, and the
//! questions are answered there. `--open` opens it with macOS's `open`.
//!
//! The code it asks for is 123456 (Apple's). The
//! pairing code it shows is 975 088.

#![allow(dead_code)]

#[path = "../src/saved.rs"]
mod saved;
#[path = "../src/team.rs"]
mod team;
#[path = "../src/ui.rs"]
mod ui;
#[path = "../src/web.rs"]
mod web;
#[path = "../src/zh.rs"]
mod zh;

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

fn wait(ms: u64) {
    sleep(Duration::from_millis(ms));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let page = if has("--web") {
        Some(web::start().expect("a loopback port for the page"))
    } else {
        None
    };
    ui::init(false, has("--plain") || page.is_some());
    if let Some(url) = &page {
        web::on_stop(|| ui::stop_now("Stopped from the page."));
        println!("The page: {url}");
        if has("--open") {
            let _ = std::process::Command::new("open").arg(url).status();
        }
        web::wait_for_page(Duration::from_secs(600));
    }
    let devmode = has("developer-mode");
    let stop = has("stop");
    let port = if has("moved") {
        Port::Moved
    } else if has("nowhere") {
        Port::Nowhere
    } else if has("mobile") {
        Port::Mobile
    } else {
        Port::Usual
    };
    let github = if has("vpn") {
        Github::OtherVpn
    } else if has("blocked") {
        Github::Blocked
    } else {
        Github::Answers
    };
    let remembered = match (has("saved"), has("run-out")) {
        (true, false) => Some(Remembered::Lasting),
        (true, true) => Some(Remembered::RunOut),
        _ => None,
    };
    let code = if has("old-minis") {
        old_minis();
        1
    } else if run(devmode, stop, has("teams"), port, github, remembered) {
        0
    } else {
        1
    };
    if (stop || port == Port::Nowhere) && ui::confirm("copy the log to the clipboard?", true) {
        let log = ui::recorded().join("\n");
        let copied = std::process::Command::new("pbcopy")
            .env("LANG", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                child.stdin.take().map(|mut i| i.write_all(log.as_bytes()));
                child.wait()
            });
        match copied {
            Ok(status) if status.success() => ui::ok(&format!(
                "Copied the log ({} lines). Paste it where you ask for help.",
                log.lines().count()
            )),
            _ => ui::warn("Couldn't copy the log: there's no pbcopy here."),
        }
        ui::note("It's also in ~/.siboot/siboot.log.");
    }
    ui::close();
    std::process::exit(code);
}

/// The stop in an Open Minis older than 1.16 (preflight.rs), with no log to
/// offer after it.
fn old_minis() {
    ui::header("0.18.1", "Installs SideInstaller on this iPhone.");
    ui::plan(
        &["Check", "Pairing", "Connect", "Apple ID", "Sign", "Install", "Handover"],
        7,
    );
    ui::step(1, "Checking LocalDevVPN, this iPhone and the internet");
    ui::activity("checking this Open Minis");
    wait(400);
    ui::link("Update Open Minis", "itms-apps://apps.apple.com/app/id6759188481");
    ui::failure(
        "This Open Minis is older than 1.16, and siboot needs Open Minis 1.16 or later: it's the \
         first that can pair this iPhone. Update Open Minis in the App Store, open it again and \
         run siboot.",
        "",
    );
}

/// Where step 1 finds the iPhone's pairing service (preflight.rs).
#[derive(Clone, Copy, PartialEq)]
enum Port {
    /// On 49152, as nearly always.
    Usual,
    /// 49152 refuses, and the look through the other ports finds it.
    Moved,
    /// Nothing answers as it on any port.
    Nowhere,
    /// Every port refuses, as on mobile data without Wi-Fi: siboot offers
    /// Mobile Data Mode (mobile.rs).
    Mobile,
}

/// Mobile Data Mode is on for the rest of the run.
static MOBILE: AtomicBool = AtomicBool::new(false);

fn mobile() -> bool {
    MOBILE.load(Ordering::Relaxed)
}

const CONTROL_CENTER: &str = "Open Control Center: swipe down from the top-right corner of the screen.";
const COME_BACK: &str = "Come back to Minis. siboot carries on by itself.";

/// The offer after every port refused with the internet up, then Airplane
/// Mode, as mobile.rs asks for them.
fn mobile_mode_on() -> bool {
    ui::status("this iPhone refuses siboot: try Mobile Data Mode?");
    if !ui::get_ready(
        "Try Mobile Data Mode (beta)?",
        &[],
        &[
            "This iPhone refused siboot at 10.7.0.1 and on every other port. If it's on mobile \
             data, not Wi-Fi, that's why: iOS doesn't accept new connections from LocalDevVPN \
             then.",
            "Mobile Data Mode works around that with Airplane Mode: you turn it on while siboot \
             connects to this iPhone, and off again when siboot needs the internet. siboot tells \
             you when.",
            "Wi-Fi is the stable way, and the safer one. To use it, turn on Wi-Fi and run siboot \
             again.",
        ],
        "Try Mobile Data Mode",
    ) {
        ui::failure(
            "Stopped, to use Wi-Fi instead: turn it on, then run siboot again. If this iPhone is \
             on Wi-Fi already, turn on Developer Mode (Settings › Privacy & Security › Developer \
             Mode), and if it's on, restart the iPhone, connect LocalDevVPN again and run siboot \
             again.",
            "",
        );
        return false;
    }
    MOBILE.store(true, Ordering::Relaxed);
    ui::note("Mobile Data Mode (beta) is on for this run.");
    ui::show_guide(
        "Turn on Airplane Mode",
        &[
            CONTROL_CENTER,
            "Tap Airplane Mode to turn it on. Leave Wi-Fi off and LocalDevVPN connected.",
            COME_BACK,
        ],
        &[],
    );
    ui::status("waiting for Airplane Mode");
    wait(4000);
    ui::guide_gone();
    ui::ok("Airplane Mode is on, and this iPhone takes the connection");
    ui::activity("reaching this iPhone at 10.7.0.1:49152");
    wait(400);
    ui::ok("this iPhone answers on 10.7.0.1:49152 (RPPairing, wire protocol 26)");
    true
}

/// Before what needs the internet, in Mobile Data Mode.
fn airplane_off(sentence: &str) {
    ui::show_guide(
        "Turn off Airplane Mode",
        &[
            CONTROL_CENTER,
            "Tap Airplane Mode to turn it off, so mobile data comes back. Leave LocalDevVPN \
             connected.",
            COME_BACK,
        ],
        &[sentence],
    );
    ui::status("waiting for the internet");
    wait(4000);
    ui::guide_gone();
    ui::ok("Airplane Mode is off, and Apple's sign-in server answers");
}

/// How GitHub answers step 1 (download.rs, preflight.rs).
#[derive(Clone, Copy, PartialEq)]
enum Github {
    /// Through LocalDevVPN, as it does where GitHub isn't blocked.
    Answers,
    /// Through another VPN, on to reach it where it's blocked: SideInstaller
    /// downloads, nothing answers at 10.7.0.1, and siboot asks for LocalDevVPN.
    OtherVpn,
    /// Not at all, so siboot installs the SideInstaller an earlier run kept.
    Blocked,
}

/// Step 1's download of SideInstaller, before the iPhone is dialed.
fn get_sideinstaller(github: Github) {
    ui::activity("asking GitHub for SideInstaller's latest release");
    wait(600);
    if github == Github::Blocked {
        ui::warn(
            "Couldn't reach GitHub, so siboot installs SideInstaller 2.1.1, downloaded on an \
             earlier run.",
        );
        return;
    }
    ui::status("downloading SideInstaller 2.1.1");
    let total: u64 = 10_958_767;
    for i in 0..=50u64 {
        ui::progress("downloaded", total * i / 50, total);
        wait(45);
    }
    ui::progress_end();
    ui::ok("downloaded SideInstaller 2.1.1 (10.5 MB)");
}

/// Step 1's dial of the pairing service, and the look through the iPhone's
/// other ports that follows a refusal.
fn reach(port: Port, github: Github) -> bool {
    ui::activity("reaching this iPhone at 10.7.0.1:49152");
    wait(500);
    if github == Github::OtherVpn {
        wait(1500);
        ui::detail("nothing answers at 10.7.0.1:49152: connect timed out after 8 s");
        ui::status("connect LocalDevVPN when you're ready");
        if !ui::get_ready(
            "Connect LocalDevVPN",
            &[
                "Open LocalDevVPN and connect it. iOS runs one VPN at a time, so it takes the \
                 place of any other: siboot has SideInstaller already, and doesn't need GitHub \
                 again.",
                "Come back to Minis once LocalDevVPN shows Connected.",
            ],
            &[],
            "Continue",
        ) {
            ui::failure("Stopped before LocalDevVPN was connected.", "");
            return false;
        }
        ui::activity("reaching this iPhone at 10.7.0.1:49152");
        wait(500);
    }
    if port == Port::Usual {
        ui::ok("this iPhone answers on 10.7.0.1:49152 (RPPairing, wire protocol 26)");
        return true;
    }
    ui::detail(
        "no pairing service at 10.7.0.1:49152: Connection refused (os error 111) \
         (ConnectionRefused)",
    );
    ui::status("looking for this iPhone's pairing service on its other ports");
    // 55021 is 5869 of the 16382 ports in; nowhere knocks on all of them.
    let last = if port == Port::Moved { 35 } else { 100 };
    for percent in 0..=last {
        ui::percent("ports checked", percent);
        wait(40);
    }
    ui::progress_end();
    if port == Port::Mobile {
        ui::detail("no other port answered as it (16382 knocked on in 4.1 s; took the connection: 54666, 58772)");
        return mobile_mode_on();
    }
    if port == Port::Nowhere {
        ui::failure(
            "The iPhone refused the connection at 10.7.0.1:49152, and no other port on it answers \
             as its pairing service. Turn on Developer Mode (Settings › Privacy & Security › \
             Developer Mode), and check Wi-Fi is on. If both are on, restart the iPhone, connect \
             LocalDevVPN again and run siboot again.",
            "Connection refused (os error 111) (ConnectionRefused); no other port answered as it \
             (16382 knocked on in 4.1 s; took the connection: 54666)",
        );
        return false;
    }
    ui::detail("found it on port 55021 after 5869 of 16382 ports, in 1.4 s");
    ui::ok("this iPhone answers on 10.7.0.1:55021 (RPPairing, wire protocol 26)");
    true
}

fn run(
    devmode: bool,
    stop: bool,
    teams: bool,
    port: Port,
    github: Github,
    remembered: Option<Remembered>,
) -> bool {
    let steps = [
        "Check", "Pairing", "Connect", "Apple ID", "Sign", "Install", "Handover",
    ];
    if devmode {
        ui::header("0.18.0", "Shows Developer Mode, or turns it on.");
        ui::plan(&["Check", "Pairing", "Connect", "Dev Mode"], 4);
    } else {
        ui::header("0.18.0", "Installs SideInstaller on this iPhone.");
        ui::plan(&steps, 7);
    }

    if devmode {
        ui::step(1, "Checking LocalDevVPN and this iPhone");
    } else {
        ui::step(1, "Checking the internet, LocalDevVPN and this iPhone");
        ui::activity("reaching Apple's sign-in server");
        wait(600);
        ui::ok("Apple's sign-in server answers");
        get_sideinstaller(github);
    }
    if !reach(port, if devmode { Github::Answers } else { github }) {
        return false;
    }
    ui::done(if devmode { "the iPhone answers" } else { "SideInstaller 2.1.1 · the iPhone answers" });

    ui::step(2, "Pairing this iPhone with siboot");
    ui::activity("checking that Open Minis can pair this iPhone");
    wait(500);
    if !pair_here() {
        return false;
    }
    ui::step(3, "Connecting to this iPhone through LocalDevVPN");
    for (what, took) in [
        ("greeting the iPhone", 300),
        ("checking the pairing with it", 500),
        ("asking the iPhone for a tunnel listener", 600),
        ("starting the encrypted tunnel", 1400),
        ("reading the iPhone's services", 900),
        ("asking lockdownd about this iPhone", 500),
    ] {
        ui::activity(what);
        wait(took);
        if stop && what == "starting the encrypted tunnel" {
            ui::failure(
                "Timed out while starting the encrypted tunnel.",
                "no answer within 20 s",
            );
            return false;
        }
    }
    ui::ok("Frizzle's iPhone — iPhone18,1 on iOS 27.1");
    ui::done("Frizzle's iPhone · iOS 27.1");

    if devmode {
        ui::step(4, "Asking this iPhone for Developer Mode");
        ui::activity("asking whether Developer Mode is on");
        wait(700);
        ui::status("Developer Mode is off");
        ui::warn(
            "Without a passcode, this iPhone restarts right away to turn Developer Mode on, and \
             Minis stops with it. Once you unlock it, tap Turn On in the alert iOS shows.",
        );
        ui::note("With a passcode, iOS refuses, and siboot shows the switch in Settings instead.");
        if !ui::confirm("turn it on now?", false) {
            ui::failure(
                "Nothing was sent, so Developer Mode stays off. `siboot developer-mode` without \
                 --turn-on only shows it in Settings, and restarts nothing.",
                "",
            );
            return false;
        }
        ui::activity("connecting to AMFI on the iPhone");
        wait(800);
        ui::done("set to turn on");
        ui::finish(
            "Developer Mode is turning on",
            &[
                "This iPhone restarts now, and Minis stops with it.",
                "Once you unlock it, tap Turn On.",
            ],
        );
        return true;
    }

    ui::step(4, "Signing in to your Apple Account");
    if mobile() {
        airplane_off(
            "siboot signs in to your Apple Account next, which needs the internet. Its \
             connection to this iPhone stays open meanwhile.",
        );
    }
    let picked = match remembered {
        Some(_) => saved_account(),
        None => ask_email().map(|_| Picked::Typed),
    };
    let Some(picked) = picked else {
        ui::failure("No Apple Account given.", "");
        return false;
    };
    let with_password = match picked {
        Picked::Saved if remembered == Some(Remembered::Lasting) => false,
        Picked::Saved => {
            ui::note(saved::RUN_OUT);
            true
        }
        Picked::Typed => true,
    };
    if with_password {
        if !password_and_code() {
            return false;
        }
    } else {
        ui::status("signing in through new.ani.sidestore.io");
        wait(1400);
        ui::detail("used the saved sign-in: Apple's sign-in lasts 341d 7h more");
    }
    let (name, id, kind, first) = if teams {
        // In Apple's order, which account.rs keeps: here the free team first.
        let listed = [
            ("Frizzle", "ABCDE12345", team::Kind::Free),
            ("Frizzle", "FGHIJ67890", team::Kind::Paid),
        ];
        ui::status("reading your teams");
        wait(700);
        let labels: Vec<String> = listed
            .iter()
            .map(|(name, id, kind)| team::label(Some(name), id, *kind))
            .collect();
        ui::status(&team::found(listed.len()));
        ui::note(team::NOTE);
        let Some(i) = ui::choose(team::QUESTION, &labels) else {
            ui::failure("No developer team picked.", "");
            return false;
        };
        let (name, id, kind) = listed[i];
        (name, id, kind, i == 0)
    } else {
        ("Frizzle", "ABCDE12345", team::Kind::Unknown, true)
    };
    let summary = team::summary(Some(name), id, kind);
    ui::ok(&if with_password {
        format!("signed in — {summary}")
    } else {
        format!("signed in without the password — {summary}")
    });
    if picked == Picked::Typed {
        ui::note(saved::SAVED);
    }
    ui::done(&summary);
    sign_and_install(id, kind, first)
}

fn ask_email() -> Option<String> {
    ui::ask_text(
        "sign in to your Apple Account",
        "Email",
        "your Apple Account",
        "Apple Account email: ",
    )
}

/// What the sign-in has saved, in `-- saved`.
#[derive(Clone, Copy, PartialEq)]
enum Remembered {
    /// Two Apple Accounts, and the first one's sign-in still works.
    Lasting,
    /// The same, but Apple wants the password again.
    RunOut,
}

#[derive(Clone, Copy, PartialEq)]
enum Picked {
    Saved,
    Typed,
}

/// The menu of saved Apple Accounts, as account.rs's `which_account` asks it:
/// one picked, another typed, or one forgotten and the menu again.
fn saved_account() -> Option<Picked> {
    let mut accounts = vec![
        "frizzle@icloud.com".to_string(),
        "frizzle.work@example.com".to_string(),
    ];
    loop {
        if accounts.is_empty() {
            return ask_email().map(|_| Picked::Typed);
        }
        let index = ui::choose(saved::QUESTION, &saved::options(&accounts))?;
        match saved::picked(index, accounts.len()) {
            saved::Pick::Account(_) => return Some(Picked::Saved),
            saved::Pick::Another => {
                if ask_email().is_some() {
                    return Some(Picked::Typed);
                }
            }
            saved::Pick::Forget => {
                let index = match accounts.as_slice() {
                    [_] => Some(0),
                    _ => ui::choose(saved::FORGET_WHICH, &accounts),
                };
                if let Some(i) = index {
                    if ui::confirm(&format!("forget {}?", accounts[i]), false) {
                        let email = accounts.remove(i);
                        ui::ok(&format!("forgot {email} and its saved sign-in"));
                    }
                }
            }
        }
    }
}

/// The password, a server that doesn't answer, and Apple's code. False once
/// the run has stopped.
fn password_and_code() -> bool {
    let password = ui::ask_secret(
        "sign in to your Apple Account",
        "Password",
        "it goes only to Apple",
        "Password (not shown; it goes only to Apple): ",
    );
    if !matches!(password, Ok(Some(ref p)) if !p.is_empty()) {
        ui::failure("No password given.", "");
        return false;
    }
    ui::status("signing in through new.ani.sidestore.io");
    wait(1500);
    ui::warn("new.ani.sidestore.io didn't work: anisette server answered 503 Service Unavailable");
    ui::status("signing in through mac-ani.jkcoxson.com");
    wait(1200);
    let mut hints = vec![ui::Hint::Plain("sent to your Apple devices".into())];
    loop {
        match ui::ask_code_or_more("enter the code Apple sent", "Code", &hints) {
            Some(ui::CodeAnswer::Code(code)) if code == "123456" => break,
            Some(ui::CodeAnswer::Code(_)) => {
                hints.retain(|hint| !matches!(hint, ui::Hint::Warning(_)));
                hints.insert(
                    0,
                    ui::Hint::Warning("Apple: Incorrect verification code.".into()),
                );
            }
            Some(ui::CodeAnswer::More) => {
                let ways = [
                    "Text +1 (•••) •••-••42".to_string(),
                    "Call +1 (•••) •••-••42".to_string(),
                    "Send it to your Apple devices".to_string(),
                    "Send the same again".to_string(),
                    "Cancel the sign-in".to_string(),
                ];
                match ui::choose("how should Apple send the code?", &ways) {
                    Some(4) => {
                        ui::failure("Sign-in cancelled.", "");
                        return false;
                    }
                    Some(i) => {
                        hints = vec![ui::Hint::Plain(match i {
                            0 => "texted to +1 (•••) •••-••42".into(),
                            1 => "Apple is calling +1 (•••) •••-••42".into(),
                            _ => "sent to your Apple devices".into(),
                        })];
                        ui::status("asking Apple for a new code");
                        wait(900);
                    }
                    None => {}
                }
            }
            Some(ui::CodeAnswer::Cancel) => {
                ui::failure("Sign-in cancelled.", "");
                return false;
            }
            None => match ui::ask("Code: ") {
                Some(code) if code == "123456" => break,
                Some(_) => {}
                None => {
                    ui::failure("Sign-in cancelled.", "");
                    return false;
                }
            },
        }
        ui::status("checking the code with Apple");
        wait(800);
    }
    ui::status("checking the code with Apple");
    wait(900);
    true
}

/// Steps 5 to 7, signed by team `id`.
fn sign_and_install(id: &str, kind: team::Kind, first: bool) -> bool {
    ui::step(5, "Signing SideInstaller for this iPhone");
    ui::status("signing; this takes a while here");
    wait(4200);
    ui::ok(&format!(
        "signed SideInstaller as com.frizzlem.sideinstaller.{id}"
    ));
    ui::done("SideInstaller 2.1.1 signed");

    ui::step(6, "Installing it");
    if mobile() {
        ui::activity("checking that the tunnel kept from step 3 still answers");
        wait(600);
        ui::ok("the tunnel opened in Airplane Mode still answers, so siboot installs through it");
    }
    let total: u64 = 51 * 1_048_576;
    ui::status("uploading 412 files (51.0 MB)");
    for i in 0..=80u64 {
        ui::progress("uploaded", total * i / 80, total);
        wait(50);
    }
    ui::progress_end();
    ui::status("checking every file arrived whole");
    wait(700);
    ui::status("installing");
    for percent in (0..=100).step_by(4) {
        ui::percent("installed", percent);
        wait(70);
    }
    ui::progress_end();
    ui::ok(&format!(
        "SideInstaller installed (com.frizzlem.sideinstaller.{id})"
    ));
    ui::done("installed · 51.0 MB, 412 files");

    ui::step(7, "Handing SideInstaller the pairing");
    ui::activity("writing the pairing file into it");
    wait(900);
    ui::done("SideInstaller has the pairing");

    ui::link("Open SideInstaller", "sideinstaller://");
    ui::finish(
        "SideInstaller is installed",
        &[
            "Open it from your Home Screen. The first time, iOS asks you to trust your Apple \
             Account: Settings › General › VPN & Device Management.",
            team::lasts(kind, first),
        ],
    );
    true
}

/// Step 2 as Minis 1.16 does it: siboot pairs this iPhone with itself.
fn pair_here() -> bool {
    ui::ok("Open Minis can pair this iPhone");
    ui::status("start pairing when you're ready");
    if !ui::get_ready(
        "Pair this iPhone with siboot",
        &[
            "Open Settings › Privacy & Security › Developer Mode, and scroll to the bottom.",
            "Tap Pair with siboot. It can take a few seconds to show.",
            "Enter your iPhone passcode, then the 6-digit code siboot shows. It comes as a \
             notification too.",
            "Come back to Minis once Settings says it's paired.",
        ],
        &[
            "When you start, a player opens over Minis. It plays silence, which keeps Minis \
             running while you're in Settings: leave it open. siboot closes it once you're back.",
            if mobile() {
                "Mobile Data Mode: leave Airplane Mode on while you pair. siboot says when to turn \
                 it off."
            } else {
                ""
            },
        ]
        .into_iter()
        .filter(|note| !note.is_empty())
        .collect::<Vec<_>>(),
        "Start pairing",
    ) {
        ui::failure("Stopped before pairing.", "");
        return false;
    }
    ui::ok("Pair with siboot is up in Settings");
    ui::status("waiting for Pair with siboot in Settings (up to 10 minutes)");
    wait(2500);
    ui::status("Settings connected: waiting for it to ask for a code");
    wait(600);
    ui::status("waiting for the code to be typed into Settings");
    ui::show_code("975088", "Type it into Settings. It came as a notification too.");
    wait(5000);
    ui::code_gone();
    ui::status("paired: go back to Minis to carry on");
    wait(1500);
    ui::ok("paired with Frizzle's iPhone (iPhone18,1)");
    ui::activity("checking the new pairing with this iPhone");
    wait(700);
    ui::ok("this iPhone accepts the new pairing");
    ui::done("paired here in Minis");
    true
}
