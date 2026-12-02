//! Trusted peers (PRD 0002): the public keys this machine has paired with.
//! A peer is trusted by its key, never by its address.
//!
//! The file `trusted_peers` sits next to the identity, one peer per line:
//!
//! ```text
//! <public key, 64 hex digits> <where it was paired from>
//! ```

use crate::net::identity::fingerprint;
use crate::net::protocol::NotPairedWhy;
use crate::threads::LockAnyway;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "trusted_peers";

/// The one list a running Mickey keeps: its source and its target both
/// read it, and what one learns (a pairing, a PC the group introduced) the
/// other sees at once.
pub type Shared = std::sync::Arc<std::sync::Mutex<TrustedPeers>>;

/// Where the list lives: the user's data folder, except on Windows when
/// this Mickey may run as administrator (installed where only
/// administrators can change it). Then it is `state` next to mickey.exe,
/// which only administrators can change: in %APPDATA% any program of the
/// user could add its own key, and the administrator Mickey would type
/// what it sends into administrator windows. That list starts empty: one
/// in %APPDATA% may already have been changed, so PCs pair again.
pub fn dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    if let Some(state) = admin_state_dir() {
        return Ok(state);
    }
    crate::net::identity::data_dir()
}

/// Whether this process may change the list itself; if not, the running
/// Mickey does (`forget` through the control channel).
pub fn can_change() -> bool {
    #[cfg(windows)]
    return admin_state_dir().is_none() || crate::platform::acl::elevated();
    #[cfg(not(windows))]
    true
}

/// `state` next to mickey.exe, made by Mickey running as administrator,
/// when only administrators can change this Mickey and that folder.
#[cfg(windows)]
fn admin_state_dir() -> Option<PathBuf> {
    if !crate::autostart::install_is_safe() {
        return None;
    }
    let state = std::env::current_exe().ok()?.with_file_name("state");
    if crate::platform::acl::elevated() {
        fs::create_dir_all(&state).ok()?;
    }
    let safe = crate::platform::acl::admin_only(&state).unwrap_or(false);
    (state.is_dir() && safe).then_some(state)
}

/// Loads the list once, to share.
pub fn shared(dir: &Path) -> Result<Shared, String> {
    Ok(std::sync::Arc::new(std::sync::Mutex::new(
        TrustedPeers::load(dir)?,
    )))
}

/// How often `follow` looks at the file.
const FOLLOW_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Keeps `shared` the same as the file in `dir`, read again whenever it
/// changes: `mickey forget` writes the file directly when no control
/// channel runs (a PC that is only controlled), and a PC forgotten that
/// way must stop being trusted without a restart. A file that cannot be
/// read leaves the list as it was.
pub fn follow(shared: &Shared, dir: &Path) {
    if std::env::var_os("MICKEY_TRUSTED_PEERS_FILE").is_some() {
        // systemd credentials are a snapshot, replaced on service restart.
        return;
    }
    let (shared, dir) = (shared.clone(), dir.to_path_buf());
    let modified = |dir: &Path| {
        fs::metadata(dir.join(FILE_NAME))
            .and_then(|file| file.modified())
            .ok()
    };
    let mut last = modified(&dir);
    crate::threads::spawn("trust follow", move || {
        loop {
            std::thread::sleep(FOLLOW_EVERY);
            let now = modified(&dir);
            if now == last {
                continue;
            }
            last = now;
            // Read under the lock: a pairing saved meanwhile is not lost.
            let mut list = shared.lock_anyway();
            match TrustedPeers::load(&dir) {
                Ok(read) => *list = read,
                Err(err) => eprintln!("mickey: {err}; the trusted PCs stay as they were"),
            }
        }
    });
}

pub struct TrustedPeers {
    path: PathBuf,
    managed: bool,
    peers: Vec<([u8; 32], String)>,
}

impl TrustedPeers {
    /// Reads the list; a missing file means nobody is trusted yet. A damaged
    /// line is an error rather than skipped, so a typo never goes unnoticed.
    pub fn load(dir: &Path) -> Result<TrustedPeers, String> {
        let supplied = std::env::var_os("MICKEY_TRUSTED_PEERS_FILE");
        let managed = supplied.is_some();
        let path = supplied.map_or_else(|| dir.join(FILE_NAME), PathBuf::from);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if !managed && err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        let mut peers = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (key, note) = line.split_once(' ').unwrap_or((line, ""));
            let key = crate::hex::decode_key(key)
                .ok_or_else(|| format!("{} line {} is damaged", path.display(), number + 1))?;
            peers.push((key, note.to_string()));
        }
        Ok(TrustedPeers {
            path,
            managed,
            peers,
        })
    }

    /// Whether no PC is trusted yet.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn is_trusted(&self, key: &[u8; 32]) -> bool {
        self.peers.iter().any(|(trusted, _)| trusted == key)
    }

    /// A stale binding can use a replacement only after the old key lost
    /// trust and the replacement was paired directly at this address.
    pub fn can_replace_key(
        &self,
        old: &[u8; 32],
        replacement: &[u8; 32],
        address: std::net::IpAddr,
    ) -> bool {
        !self.is_trusted(old)
            && self.peers.iter().any(|(key, note)| {
                key == replacement
                    && note
                        .parse::<std::net::SocketAddr>()
                        .is_ok_and(|paired_at| paired_at.ip() == address)
            })
    }

    /// Adds `key` and saves the list. `note` is informational, e.g. the
    /// address the peer was paired from.
    pub fn add(&mut self, key: [u8; 32], note: &str) -> Result<(), String> {
        self.require_writable()?;
        if !self.is_trusted(&key) {
            self.peers.push((key, note.to_string()));
        }
        self.save()
    }

    /// Removes the peer with this fingerprint (dashes and case ignored),
    /// and every PC it introduced through the group (noted `via <its
    /// fingerprint>`, #184). Returns whether one was found.
    pub fn forget(&mut self, wanted: &str) -> Result<bool, String> {
        self.require_writable()?;
        let normalize = |text: &str| text.replace('-', "").to_ascii_uppercase();
        // A public key (64 hex digits, as config.toml and the settings keep
        // it) stands for its fingerprint.
        let wanted = match crate::hex::decode_key(wanted) {
            Some(key) => normalize(&fingerprint(&key)),
            None => normalize(wanted),
        };
        let before = self.peers.len();
        let introduced = |note: &str| {
            note.split_once(" via ")
                .is_some_and(|(_, by)| normalize(by.trim()) == wanted)
        };
        self.peers
            .retain(|(key, note)| normalize(&fingerprint(key)) != wanted && !introduced(note));
        let found = self.peers.len() != before;
        if found {
            self.save()?;
        }
        Ok(found)
    }

    fn require_writable(&self) -> Result<(), String> {
        if self.managed {
            Err("Mickey trust is managed externally and read-only".into())
        } else {
            Ok(())
        }
    }

    fn save(&self) -> Result<(), String> {
        let error = |err: std::io::Error| format!("cannot save {}: {err}", self.path.display());
        let mut text = String::new();
        for (key, note) in &self.peers {
            text.push_str(&crate::hex::encode(key));
            text.push(' ');
            text.push_str(note);
            text.push('\n');
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&self.path).map_err(error)?;
        // A list made before with wider rights keeps them unless narrowed:
        // `mode` above only applies to a new file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(error)?;
        }
        (&file).write_all(text.as_bytes()).map_err(error)
    }
}

/// What became of a pairing question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The person at this PC paired.
    Paired,
    /// Not paired here, and why: sent to the other PC (`NotPaired`).
    NotPaired(NotPairedWhy),
    /// The other PC ended it first (`stopped` said so): the window closed.
    Stopped,
}

/// Whether to talk to the peer whose key is `peer_key`. A trusted key is
/// accepted at once; an unknown one only after the person at this machine
/// sees the same pairing `code` on both PCs and pairs, in a window or else
/// on the terminal. `who` names the other PC. While the window is up,
/// `stopped` is asked whether the other PC ended it (#420).
///
/// It does not remember a newly paired peer: the other PC may still refuse
/// (its pairing closed, or its owner said no), so the caller does, with
/// `remember`, once that PC has accepted too (#420).
pub fn trust_or_ask(
    trusted: &Shared,
    peer_key: &[u8; 32],
    address: SocketAddr,
    code: &str,
    who: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Answer, String> {
    let lock = || trusted.lock_anyway();
    if lock().is_trusted(peer_key) {
        return Ok(Answer::Paired);
    }
    // The list is not held while the person decides.
    ask_once(peer_key, address, code, who, stopped)
}

/// Adds a peer both sides agreed to pair with: from now on it connects
/// without asking.
pub fn remember(
    trusted: &Shared,
    peer_key: &[u8; 32],
    address: SocketAddr,
    who: &str,
) -> Result<(), String> {
    trusted.lock_anyway().add(*peer_key, &address.to_string())?;
    println!("mickey: paired with {who}; it will connect without asking from now on");
    Ok(())
}

/// How long pairing stays open after the owner opens it (#181).
pub const PAIRING_OPEN: std::time::Duration = std::time::Duration::from_secs(120);

/// Until when a PC that was never paired may ask to pair.
static OPEN_UNTIL: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Lets a new PC ask to pair for `PAIRING_OPEN`: from the settings, the
/// command line, or a Connect the owner just clicked.
pub fn open_pairing() {
    *OPEN_UNTIL.lock_anyway() = Some(std::time::Instant::now() + PAIRING_OPEN);
}

/// Whether a PC never paired may ask to pair now: while this PC trusts
/// nobody yet (a fresh install pairs with no extra step), or while the
/// owner has opened pairing. Anything else is refused without a window.
pub fn pairing_open(trusted: &std::sync::Mutex<TrustedPeers>) -> bool {
    let trusted = trusted.lock_anyway();
    if trusted.managed {
        return false;
    }
    let fresh = trusted.is_empty();
    drop(trusted);
    let until = *OPEN_UNTIL.lock_anyway();
    fresh || until.is_some_and(|until| std::time::Instant::now() < until)
}

/// How long a PC whose request was refused must wait to ask again.
const REFUSED_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The keys this PC is pairing with as the one that asked, from the code
/// shown until the other PC answers. A connection that PC opens meanwhile
/// (it still trusts this one and reconnects on its own) must not show a
/// second code here (#600).
static PAIRING_WITH: std::sync::Mutex<Vec<[u8; 32]>> = std::sync::Mutex::new(Vec::new());

/// Marks `key` as being paired with from here until dropped.
pub struct PairingWithKey([u8; 32]);

impl PairingWithKey {
    pub fn start(key: [u8; 32]) -> PairingWithKey {
        PAIRING_WITH.lock_anyway().push(key);
        PairingWithKey(key)
    }
}

impl Drop for PairingWithKey {
    fn drop(&mut self) {
        let mut keys = PAIRING_WITH.lock_anyway();
        if let Some(at) = keys.iter().position(|key| *key == self.0) {
            keys.remove(at);
        }
    }
}

/// Whether this PC is pairing with `key` right now (`PairingWithKey`).
pub fn pairing_with(key: &[u8; 32]) -> bool {
    PAIRING_WITH.lock_anyway().contains(key)
}

/// Whether a pairing question is on screen now: one at a time.
static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// When each address was last refused.
static REFUSED: std::sync::Mutex<Vec<(std::net::IpAddr, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// How long until `ip`, refused a moment ago, may ask to pair again; `None`
/// when it may now. `mickey connect` says so instead of a code that would
/// never show.
pub fn refused_for(ip: std::net::IpAddr) -> Option<std::time::Duration> {
    let now = std::time::Instant::now();
    REFUSED
        .lock_anyway()
        .iter()
        .filter(|(known, _)| *known == ip)
        .map(|(_, at)| REFUSED_WAIT.saturating_sub(now.duration_since(*at)))
        .max()
        .filter(|left| !left.is_zero())
}

/// Whether `ip` was refused less than `REFUSED_WAIT` before `now`; older
/// refusals are forgotten on the way.
fn refused_recently(
    refused: &mut Vec<(std::net::IpAddr, std::time::Instant)>,
    ip: std::net::IpAddr,
    now: std::time::Instant,
) -> bool {
    refused.retain(|(_, at)| now.duration_since(*at) < REFUSED_WAIT);
    refused.iter().any(|(known, _)| *known == ip)
}

/// `ask`, guarded against a PC on the network that is not paired opening
/// window after window (#181): one question at a time, the others refused
/// at once; an address refused waits `REFUSED_WAIT`; the address shows
/// beside the name, which anyone can announce.
pub fn ask_once(
    peer_key: &[u8; 32],
    address: SocketAddr,
    code: &str,
    who: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Answer, String> {
    use std::sync::atomic::Ordering;
    let ip = address.ip();
    {
        let mut refused = REFUSED.lock_anyway();
        if refused_recently(&mut refused, ip, std::time::Instant::now()) {
            return Ok(Answer::NotPaired(NotPairedWhy::Busy));
        }
    }
    if ASKING.swap(true, Ordering::SeqCst) {
        println!("mickey: {address} asked to pair while another PC was asking; refused");
        return Ok(Answer::NotPaired(NotPairedWhy::Busy));
    }
    let shown = if who == ip.to_string() {
        who.to_string()
    } else {
        format!("{who} ({ip})")
    };
    let answer = ask(peer_key, address, code, &shown, stopped);
    ASKING.store(false, Ordering::SeqCst);
    if answer != Ok(Answer::Paired) {
        REFUSED.lock_anyway().push((ip, std::time::Instant::now()));
    }
    answer
}

/// Asks the person at this PC whether to pair with the PC whose key is
/// `peer_key`: in a window, or on the terminal when there is no window.
fn ask(
    peer_key: &[u8; 32],
    address: SocketAddr,
    code: &str,
    who: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Answer, String> {
    println!("mickey: new PC at {address} ({})", fingerprint(peer_key));
    println!("mickey: pairing code: {code}");
    let declined = Answer::NotPaired(NotPairedWhy::Declined);
    match ask_in_window(who, code, stopped) {
        Some(answer) => Ok(answer),
        None => ask_in_terminal().map(|yes| if yes { Answer::Paired } else { declined }),
    }
}

/// Asks in a `mickey-ui pair` window (PRD 0010), closed if `stopped` says
/// the other PC ended it; `None` with no display to open one on, so the
/// terminal is asked instead.
fn ask_in_window(who: &str, code: &str, stopped: &dyn Fn() -> bool) -> Option<Answer> {
    let mut window = crate::window::ui_command(&["pair", who, code])
        .and_then(|mut ui| ui.spawn())
        .ok()?;
    let status = loop {
        if let Ok(Some(status)) = window.try_wait() {
            break status;
        }
        if stopped() {
            let _ = window.kill();
            let _ = window.wait();
            return Some(Answer::Stopped);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    match status.code() {
        Some(0) => Some(Answer::Paired),
        Some(1) => Some(Answer::NotPaired(NotPairedWhy::Declined)),
        // 2: no display to open a window on.
        _ => None,
    }
}

fn ask_in_terminal() -> Result<bool, String> {
    println!("mickey: pair only if the other PC shows the same code.");
    print!("mickey: type y to pair, anything else to refuse: ");
    std::io::Write::flush(&mut std::io::stdout()).map_err(|err| err.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|err| format!("cannot read the answer: {err}"))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

#[cfg(test)]
mod tests {
    /// Run by hand on Windows, from a copy inside Program Files and from
    /// one outside it, elevated and not: prints where the list lives.
    #[cfg(windows)]
    #[test]
    #[ignore = "depends on where the test runs from; run by hand on Windows"]
    fn where_the_list_lives() {
        println!(
            "elevated {} | safe {} | dir {} | can change {}",
            crate::platform::acl::elevated(),
            crate::autostart::install_is_safe(),
            super::dir().unwrap().display(),
            super::can_change()
        );
    }

    use super::*;

    #[test]
    fn a_key_is_marked_as_paired_with_until_its_pairing_ends() {
        let key = [42; 32];
        assert!(!pairing_with(&key));
        let pairing = PairingWithKey::start(key);
        assert!(pairing_with(&key));
        assert!(!pairing_with(&[43; 32]));
        drop(pairing);
        assert!(!pairing_with(&key));
    }

    #[test]
    fn a_pc_forgotten_in_the_file_is_forgotten_in_memory() {
        let dir = std::env::temp_dir().join(format!("mickey-follow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let shared = shared(&dir).unwrap();
        shared.lock_anyway().add([7; 32], "laptop").unwrap();
        follow(&shared, &dir);
        // What `mickey forget` does with no Mickey to ask: the file only.
        let mut on_disk = TrustedPeers::load(&dir).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(on_disk.forget(&crate::hex::encode(&[7; 32])).unwrap());
        let gone = (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            !shared.lock_anyway().is_trusted(&[7; 32])
        });
        let _ = fs::remove_dir_all(&dir);
        assert!(gone, "still trusted 4 s after the file changed");
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mickey-trust-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_stale_binding_requires_a_direct_pairing_at_the_same_ip() {
        let old = [1; 32];
        let replacement = [2; 32];
        let address = "192.0.2.10".parse().unwrap();
        let mut trusted = TrustedPeers {
            path: PathBuf::new(),
            managed: false,
            peers: vec![(replacement, "192.0.2.10:59511".into())],
        };
        assert!(trusted.can_replace_key(&old, &replacement, address));
        assert!(!trusted.can_replace_key(&old, &[3; 32], address));
        assert!(!trusted.can_replace_key(&old, &replacement, "192.0.2.11".parse().unwrap()));

        trusted.peers.push((old, "192.0.2.10:4242".into()));
        assert!(!trusted.can_replace_key(&old, &replacement, address));

        trusted.peers.pop();
        trusted.peers[0].1 = "192.0.2.10:4242 via another-peer".into();
        assert!(!trusted.can_replace_key(&old, &replacement, address));
    }

    #[test]
    fn nobody_is_trusted_at_first_and_added_peers_persist() {
        let dir = temp_dir("persist");
        let mut trusted = TrustedPeers::load(&dir).unwrap();
        assert!(!trusted.is_trusted(&[1; 32]));
        trusted.add([1; 32], "192.0.2.10").unwrap();
        let reloaded = TrustedPeers::load(&dir).unwrap();
        assert!(reloaded.is_trusted(&[1; 32]));
        assert!(!reloaded.is_trusted(&[2; 32]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saving_narrows_a_list_others_could_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("narrow");
        let path = dir.join(FILE_NAME);
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let mut trusted = TrustedPeers::load(&dir).unwrap();
        trusted.add([7; 32], "test").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn forget_takes_a_public_key_too() {
        let dir = temp_dir("forget-key");
        let mut trusted = TrustedPeers::load(&dir).unwrap();
        trusted.add([3; 32], "").unwrap();
        trusted.add([4; 32], "").unwrap();
        // As config.toml and the settings keep it (the settings' Remove).
        assert!(trusted.forget(&crate::hex::encode(&[3; 32])).unwrap());
        assert!(!trusted.is_trusted(&[3; 32]));
        assert!(trusted.is_trusted(&[4; 32]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forget_takes_a_fingerprint_with_or_without_dashes() {
        let dir = temp_dir("forget");
        let mut trusted = TrustedPeers::load(&dir).unwrap();
        trusted.add([1; 32], "").unwrap();
        trusted.add([2; 32], "").unwrap();
        let plain = fingerprint(&[1; 32]).replace('-', "").to_lowercase();
        assert!(trusted.forget(&plain).unwrap());
        assert!(!trusted.forget(&plain).unwrap());
        let reloaded = TrustedPeers::load(&dir).unwrap();
        assert!(!reloaded.is_trusted(&[1; 32]));
        assert!(reloaded.is_trusted(&[2; 32]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forgetting_a_pc_forgets_the_pcs_it_introduced() {
        let dir = temp_dir("cascade");
        let mut trusted = TrustedPeers::load(&dir).unwrap();
        trusted.add([1; 32], "192.0.2.1:4242").unwrap();
        let by_one = format!("192.0.2.2:4242 via {}", fingerprint(&[1; 32]));
        trusted.add([2; 32], &by_one).unwrap();
        trusted.add([3; 32], "192.0.2.3:4242").unwrap();
        assert!(trusted.forget(&fingerprint(&[1; 32])).unwrap());
        let reloaded = TrustedPeers::load(&dir).unwrap();
        assert!(!reloaded.is_trusted(&[1; 32]));
        assert!(
            !reloaded.is_trusted(&[2; 32]),
            "introduced by the forgotten PC"
        );
        assert!(reloaded.is_trusted(&[3; 32]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_line_is_an_error() {
        let dir = temp_dir("damaged");
        fs::write(dir.join(FILE_NAME), "not-a-key somewhere\n").unwrap();
        let err = TrustedPeers::load(&dir).err().unwrap();
        assert!(err.contains("line 1 is damaged"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_address_waits_then_may_ask_again() {
        let ip: std::net::IpAddr = "192.0.2.9".parse().unwrap();
        let other: std::net::IpAddr = "192.0.2.10".parse().unwrap();
        let then = std::time::Instant::now();
        let mut refused = vec![(ip, then)];
        assert!(refused_recently(
            &mut refused,
            ip,
            then + std::time::Duration::from_secs(5)
        ));
        assert!(!refused_recently(&mut refused, other, then));
        assert!(!refused_recently(&mut refused, ip, then + REFUSED_WAIT));
        assert!(refused.is_empty(), "old refusals are forgotten");
    }

    #[test]
    fn pairing_is_open_on_a_fresh_install_and_when_opened() {
        let dir = temp_dir("open");
        let trusted = std::sync::Mutex::new(TrustedPeers::load(&dir).unwrap());
        assert!(
            pairing_open(&trusted),
            "a fresh install pairs with no extra step"
        );
        trusted.lock().unwrap().add([1; 32], "").unwrap();
        *OPEN_UNTIL.lock().unwrap() = None;
        assert!(!pairing_open(&trusted), "closed once a PC is trusted");
        open_pairing();
        assert!(pairing_open(&trusted));
        *OPEN_UNTIL.lock().unwrap() = Some(std::time::Instant::now());
        assert!(!pairing_open(&trusted), "closed again when the time is up");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hex_round_trips() {
        let key = [0xab; 32];
        assert_eq!(crate::hex::decode_key(&crate::hex::encode(&key)), Some(key));
        assert_eq!(crate::hex::decode_key("zz"), None);
    }
}
