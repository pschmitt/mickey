//! The target: this PC driven by a source's keyboard and mouse.

pub(crate) mod data;
pub(crate) mod slots;

use data::serve_clipboard;
use slots::{SharedSlots, Slot};

use crate::input::event::InputEvent;
use crate::threads::LockAnyway;
use crate::{
    clipboard, input::emit, monitors, net::discovery, net::identity, net::protocol, net::secure,
    net::transport, net::trust, source, window,
};
use mickey_config as config;
use std::net::SocketAddr;

/// Serves every source that connects, each on its own thread (at most
/// `MAX_CONNECTIONS` at once), forever, injecting what they send.
/// `target_news` hears whether a source's keyboard and mouse control this PC;
/// `found`, when discovery runs, names a PC asking to pair; `keeper`, when
/// the clipboard is reachable, lets paired PCs read and write it.
pub fn target(
    listen: SocketAddr,
    trusted: trust::Shared,
    target_news: std::sync::mpsc::Sender<source::TargetNews>,
    found: Option<discovery::Table>,
    keeper: Option<clipboard::Keeper>,
    transfers: Option<std::sync::Arc<crate::transfer::trigger::Transfers>>,
) -> Result<(), String> {
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let data_dir = identity::data_dir()?;
    let identity = Arc::new(identity::Identity::load_or_create(&data_dir)?);
    let sources = Sources::default();
    let grants = clipboard::sync::Grants::default();
    // One virtual keyboard and mouse for every source that connects.
    let emitter = Arc::new(Mutex::new(emit::Emitter::new()?));
    let listener = TcpListener::bind(listen).map_err(|err| match err.kind() {
        ErrorKind::AddrInUse => format!("{listen} is already in use; is another Mickey running?"),
        ErrorKind::AddrNotAvailable => format!("{listen} is not an address of this machine"),
        _ => format!("cannot listen on {listen}: {err}"),
    })?;
    println!("mickey: listening on {listen}");
    if let Some(keeper) = keeper {
        serve_clipboard(
            listen,
            &identity,
            &trusted,
            data::Clip { keeper, transfers },
            &target_news,
            &sources,
            &grants,
        );
    }
    let input_slots = SharedSlots::default();
    let refused_said = std::sync::Mutex::new(None);
    // Every source learns when this PC's monitors move (#365).
    let monitors = monitors::keep_latest(std::time::Duration::from_secs(1));
    loop {
        let (stream, peer) = match listener.accept() {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("mickey: accept failed: {err}");
                continue;
            }
        };
        // Each source on its own thread: a PC asking to pair, its window
        // still open, must not hold up a paired PC that reconnects.
        let (identity, trusted, emitter) = (identity.clone(), trusted.clone(), emitter.clone());
        let around = Around {
            target_news: target_news.clone(),
            found: found.clone(),
            sources: sources.clone(),
            grants: grants.clone(),
            monitors: monitors.clone(),
        };
        let Some(slot) = Slot::take(&input_slots, peer.ip()) else {
            slots::say_refused(&refused_said, peer.ip(), slots::MAX_PER_ADDRESS);
            continue;
        };
        crate::threads::try_spawn("serve source", move || {
            let _slot = slot;
            serve_source(stream, peer, &identity, &trusted, &emitter, &around);
        });
    }
}

/// The sources driving this PC, by address: their input links, for what
/// goes back to them outside `serve` (a pick in the switcher shown here),
/// each with the number of the connection it came on, so an old connection
/// that ends late cannot remove a newer one's link (#452).
pub(super) type Sources = std::sync::Arc<
    std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, (u64, secure::Link)>>,
>;

/// Numbers each accepted source connection, for `Sources`.
static CONNECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What every source's thread on the target shares.
pub(super) struct Around {
    target_news: std::sync::mpsc::Sender<source::TargetNews>,
    found: Option<discovery::Table>,
    sources: Sources,
    /// When each source may read the clipboard (#185).
    grants: clipboard::sync::Grants,
    /// This PC's monitors as last read; `None` where they do not follow a
    /// change (GNOME and KDE).
    monitors: Option<monitors::Latest>,
}

/// The switcher window open on this PC for a source, if any, so a later
/// "close" from the source can close it.
pub(super) type Shown = window::Slot;

/// Runs `mickey-ui switcher` with the cards a source sent (PRD 0007), in
/// this PC's own corner: the first line is the focused card, then one card
/// per line. A `mirror` only shows; otherwise this is the PC in use, and
/// the card picked goes back to the source.
pub(super) fn show_switcher_here(
    text: &str,
    from: std::net::IpAddr,
    sources: &Sources,
    shown: &Shown,
    mirror: bool,
) {
    let mut lines = text.lines();
    let Some(focused) = lines.next() else {
        return;
    };
    let interface = config::Config::load()
        .ok()
        .flatten()
        .map_or_else(config::Interface::default, |config| config.interface);
    // This PC's own corner and direction; the order of the cards is the
    // source's.
    let cards: Vec<String> = std::iter::once(focused)
        .chain(lines)
        .map(str::to_string)
        .collect();
    let args = window::switcher_args(&cards, &interface, mirror);
    if mirror {
        // A copy only shows: nobody waits for an answer.
        let slot = shown.clone();
        crate::threads::spawn("switcher pick", move || window::run(&args, &slot));
        return;
    }
    // 255: closed without a pick.
    let card = match window::run(&args, shown) {
        window::Outcome::Answered(text) => text.parse::<u8>().unwrap_or(u8::MAX),
        window::Outcome::Closed | window::Outcome::Failed(_) => u8::MAX,
    };
    let mut sources = sources.lock_anyway();
    if let Some((_, link)) = sources.get_mut(&from) {
        let _ = link.send(&protocol::Message::Picked { card });
    }
}

/// Pairs with one source if needed, then plays what it sends until it
/// leaves.
pub(super) fn serve_source(
    stream: std::net::TcpStream,
    peer: SocketAddr,
    identity: &identity::Identity,
    trusted: &std::sync::Mutex<trust::TrustedPeers>,
    emitter: &std::sync::Mutex<emit::Emitter>,
    around: &Around,
) {
    let Around {
        target_news,
        found,
        sources,
        grants,
        monitors: latest,
    } = around;
    let found = found.as_ref();
    let mut link = match transport::accept(stream, identity) {
        Ok(link) => link,
        Err(err) => {
            eprintln!("mickey: {peer} failed the secure handshake: {err}");
            return;
        }
    };
    let peer_key = *link.peer_key();
    let lock = || trusted.lock_anyway();
    // The list is not held while the person decides.
    if !lock().is_trusted(&peer_key) {
        // The PC that asked is told why, so it never shows a code nobody
        // can compare (#420).
        let not_paired = |mut link: crate::net::secure::Link, why| {
            let _ = link.send(&protocol::Message::NotPaired { why });
        };
        if trust::pairing_with(&peer_key) {
            // This PC asked it to pair a moment ago and waits for its
            // answer: this connection comes back once that is done.
            println!("mickey: {peer} connected while this PC pairs with it; it waits");
            return not_paired(link, protocol::NotPairedWhy::Busy);
        }
        if !trust::pairing_open(trusted) {
            println!(
                "mickey: {peer} asked to pair while pairing is closed; refused (open it in the settings' PCs tab, or `mickey pairing`)"
            );
            return not_paired(link, protocol::NotPairedWhy::Closed);
        }
        let who = found
            .and_then(|table| table.name_of(&peer_key))
            .unwrap_or_else(|| peer.ip().to_string());
        let code = link.pairing_code();
        // The other PC's owner may say no, or wait too long: it closes the
        // link, and the window here closes too. Nobody here may pair with
        // a PC that has given up, its code gone from the other screen. Once
        // it has said yes, its close is not seen (its Hello is read first):
        // it waits `PAIR_WAIT` at most, so the question here ends then too.
        // Looked at, not watched by a thread: one left behind by a refused
        // asker would hold its connection for good (found in review).
        let asked = std::time::Instant::now();
        let gone = || link.peer_gone() || asked.elapsed() >= transport::PAIR_WAIT;
        match trust::ask_once(&peer_key, peer, &code, &who, &gone) {
            Ok(trust::Answer::Paired) => {
                if let Err(err) = lock().add(peer_key, &peer.to_string()) {
                    eprintln!("mickey: {err}");
                    return;
                }
                println!("mickey: paired with {who}");
            }
            Ok(trust::Answer::NotPaired(why)) => {
                println!("mickey: refused {peer}");
                return not_paired(link, why);
            }
            Ok(trust::Answer::Stopped) => {
                return println!("mickey: {peer} stopped asking to pair; not paired");
            }
            Err(err) => {
                eprintln!("mickey: {err}");
                return not_paired(link, protocol::NotPairedWhy::Declined);
            }
        }
    } else if !link
        .sends_within(transport::PAIRING_SILENCE)
        .unwrap_or(true)
    {
        // A paired PC that says nothing is showing its owner a code: it
        // forgot this PC and pairs again (#600).
        let who = found
            .and_then(|table| table.name_of(&peer_key))
            .unwrap_or_else(|| peer.ip().to_string());
        println!("mickey: {who} is pairing with this PC again; its code shows here too");
        // Nothing else reads the link meanwhile: a close is seen by a
        // look. Its owner pairing sends a Hello, read once this one has.
        match transport::show_code_too(&link, peer, &who, &|| link.peer_gone()) {
            transport::Echo::Paired => {}
            transport::Echo::Refused(why) => {
                println!("mickey: refused {peer}");
                let _ = link.send(&protocol::Message::NotPaired { why });
                return;
            }
            transport::Echo::Gone => {
                return println!("mickey: {peer} stopped asking to pair; not paired");
            }
        }
    }
    println!("mickey: source {peer} connected");
    // Kept so a switcher shown here can send the pick back to this source.
    let this = CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(clone) = link.try_clone() {
        sources.lock_anyway().insert(peer.ip(), (this, clone));
    }
    let mut reported = false;
    // Asked per connection: monitors may have changed since the last one.
    let monitors = monitors::this_pc().unwrap_or_else(|err| {
        eprintln!("mickey: {err}; the source will not see this PC's monitors");
        Vec::new()
    });
    // This source's touchpads passed through; they go with the connection.
    let mut pads = crate::input::touch::VirtualPads::new();
    let mut output = |effect| {
        let mut emitter = emitter.lock_anyway();
        match effect {
            transport::Effect::Input(event) => {
                if let InputEvent::Key { pressed: true, .. }
                | InputEvent::Button { pressed: true, .. } = event
                {
                    clipboard::sync::pressed(grants, peer.ip());
                }
                emitter.emit(event)
            }
            transport::Effect::Place { x, y } => emitter.enter(x, y),
            // Nobody listens when this PC only waits to be controlled.
            transport::Effect::Controlled(here) => {
                clipboard::sync::focus_changed(grants, peer.ip(), here);
                // The keyboard and mouse went elsewhere: the cursor too.
                if here {
                    emit::unpark();
                } else {
                    emit::park();
                }
                let _ = target_news.send(source::TargetNews::Controlled {
                    here,
                    from: peer.ip(),
                    key: peer_key,
                });
                Ok(())
            }
            transport::Effect::Arranged(position) => {
                let from = peer.ip();
                let _ = target_news.send(source::TargetNews::Arranged { from, position });
                Ok(())
            }
            transport::Effect::TouchpadOpen { pad, geometry } => match pads.open(pad, geometry) {
                Ok(()) => {
                    println!(
                        "mickey: {peer}'s touchpad {pad} ({}) is passed through, gestures and all",
                        geometry.name.as_str()
                    );
                    Ok(())
                }
                Err(err) => {
                    println!(
                        "mickey: {peer}'s touchpad {pad} sends what a mouse sends here: {err}"
                    );
                    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, err))
                }
            },
            transport::Effect::Touch(frame) => pads.emit(&frame),
            transport::Effect::TouchLift => pads.lift(),
            transport::Effect::TouchpadClose { pad } => {
                println!("mickey: {peer}'s touchpad {pad} went; its virtual touchpad too");
                pads.close(pad)
            }
        }
    };
    // Newer monitors than the last sent, for `serve` to pass on.
    let mut sent = monitors.clone();
    let moved = || {
        let now = latest.as_ref()?.lock_anyway().clone();
        if now.is_empty() || now == sent {
            return None;
        }
        sent = now.clone();
        Some(now)
    };
    let result = transport::serve(
        &mut link,
        &monitors,
        moved,
        |effect| match output(effect) {
            Ok(()) => true,
            // Said already, and not an injection failure.
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => false,
            Err(err) => {
                if !reported {
                    eprintln!("mickey: input injection failed: {err} (not reported again)");
                    reported = true;
                }
                false
            }
        },
        emit::cursor,
        || lock().is_trusted(&peer_key),
    );
    // Only its own: the source may have reconnected before this one
    // noticed it was gone, and the new connection's link stays.
    let mut sources_now = sources.lock_anyway();
    if sources_now
        .get(&peer.ip())
        .is_some_and(|(id, _)| *id == this)
    {
        sources_now.remove(&peer.ip());
    }
    drop(sources_now);
    match result {
        Ok(()) => println!("mickey: source {peer} disconnected"),
        Err(err) => eprintln!("mickey: source {peer} dropped: {err}"),
    }
}
